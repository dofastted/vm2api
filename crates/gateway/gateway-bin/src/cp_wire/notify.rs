//! The notify backend of vm2-panel's `NotifyService` (`NotifyBackend`) and the pool notify monitor
//! ports, ported from vm2d `wire/notify.rs` onto the single shared `vm2_store::Store`.
//!
//! All five Node channels (notify.mjs `NOTIFY_CHANNELS`) deliver:
//!
//! - WeCom: notify.mjs `sendWecomNotify` (text message, 2048-byte UTF-8 cut with `\n…`,
//!   `mentioned_list: ['@all']`, `wecom_<errcode> <errmsg>` / `wecom_http_<status>` errors with the
//!   webhook and key redacted, 180 chars).
//! - Telegram: telegram-client.mjs `sendTelegramMessage` in full ([`crate::cp_wire::telegram`]).
//! - Email: notify.mjs `sendEmailNotify` ([`crate::cp_wire::smtp`]).
//! - Feishu / Lark: notify.mjs `sendFeishuNotify` (interactive card schema 2.0, optional
//!   `timestamp` + `sign = base64(HMAC-SHA256(key = "<ts>\n<secret>", ""))` in the body).
//! - DingTalk: notify.mjs `sendDingtalkNotify` (markdown, optional
//!   `&timestamp=<ms>&sign=<encodeURIComponent(base64(HMAC-SHA256(secret, "<ms>\n<secret>")))>`).
//!
//! `VM2D_NOTIFY_TEST_ENDPOINT` (tests only, never set in production) sends every channel request
//! to `<endpoint>/<channel>` (keeping the real query string) instead of the real service.

use async_trait::async_trait;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use regex::Regex;
use serde_json::{Value, json};
use sha2::Sha256;
use std::sync::{Arc, LazyLock, OnceLock};
use vm2_notify::monitor::{Monitor, OpsInputs, Ports, RAW_VMS};
use vm2_panel::notify::{NotifyBackend, NotifyMessage, wecom_webhook_url};

const WECOM_TEXT_MAX_BYTES: usize = 2048;
const FEISHU_TEXT_MAX_BYTES: usize = 3000;
const DINGTALK_TEXT_MAX_BYTES: usize = 4096;
const FEISHU_WEBHOOK_FORMAT_ERROR: &str = "请填写飞书或 Lark 群自定义机器人的 HTTPS Webhook 地址";
const DINGTALK_WEBHOOK_FORMAT_ERROR: &str = "请填写钉钉群自定义机器人的 HTTPS Webhook 地址";

static FEISHU_WEBHOOK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://(?:open\.feishu\.cn|open\.larksuite\.com)/open-apis/bot/v2/hook/[A-Za-z0-9_-]{8,128}$")
        .expect("static regex")
});
static DINGTALK_WEBHOOK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://oapi\.dingtalk\.com/robot/send\?access_token=[A-Za-z0-9_-]{8,128}$")
        .expect("static regex")
});
static HTTP_LINK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^https?://").expect("static regex"));

pub struct ProcessNotify {
    /// The monitor and its leader-job bookkeeping.
    pub slot: MonitorSlot,
    /// Tests: `VM2D_NOTIFY_TEST_SMTP` (`host:port`) for the email sender.
    test_smtp: Option<String>,
    http: reqwest::Client,
    test_endpoint: Option<String>,
    /// telegram-client.mjs `lastSendByChat` / `groupWindowByChat` (process-wide).
    tg_rate: crate::cp_wire::telegram::RateLimiter,
}

impl ProcessNotify {
    pub fn new(env: &vm2_core::EnvMap) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        let opt = |k: &str| {
            env.get(k)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        Arc::new(Self {
            http,
            test_endpoint: opt("VM2D_NOTIFY_TEST_ENDPOINT"),
            tg_rate: Default::default(),
            slot: MonitorSlot::default(),
            test_smtp: opt("VM2D_NOTIFY_TEST_SMTP"),
        })
    }

    /// The real URL, or `<test endpoint>/<channel>[?<real query>]`.
    fn url(&self, channel: &str, real: &str) -> String {
        match &self.test_endpoint {
            Some(base) => {
                let mut out = format!("{}/{channel}", base.trim_end_matches('/'));
                if let Some((_, q)) = real.split_once('?') {
                    out.push('?');
                    out.push_str(q);
                }
                out
            }
            None => real.to_owned(),
        }
    }

    async fn wecom(&self, cfg: &Value, m: &NotifyMessage) -> Result<Value, String> {
        let wecom = cfg.get("wecom").cloned().unwrap_or(Value::Null);
        let hook = wecom
            .get("webhook")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let url = wecom_webhook_url(&hook);
        if url.is_empty() {
            return Err("wecom_not_configured".into());
        }
        let base = if m.text.is_empty() {
            if m.title.is_empty() { "KIN" } else { &m.title }
        } else {
            &m.text
        };
        let mut text = json!({ "content": truncate_utf8(base, WECOM_TEXT_MAX_BYTES) });
        if is_truthy(wecom.get("mention_all")) {
            text["mentioned_list"] = json!(["@all"]);
        }
        let redact = |s: String| redact_wecom(&s, &hook, &url);
        let res = self
            .http
            .post(self.url("wecom", &url))
            .header("content-type", "application/json")
            .body(json!({ "msgtype": "text", "text": text }).to_string())
            .send()
            .await
            .map_err(|e| redact(e.to_string()))?;
        let status = res.status();
        let raw = res.text().await.unwrap_or_default();
        let data: Value = if raw.is_empty() {
            json!({})
        } else {
            serde_json::from_str(&raw).unwrap_or_else(|_| json!({ "errmsg": raw }))
        };
        let errcode = data.get("errcode").filter(|v| !v.is_null());
        let bad_code = errcode.is_some_and(|c| c.as_f64() != Some(0.0));
        if !status.is_success() || bad_code {
            let reason = match errcode {
                Some(c) => format!(
                    "wecom_{} {}",
                    js_str(c),
                    data.get("errmsg").map(js_str).unwrap_or_default()
                )
                .trim()
                .to_owned(),
                None => format!("wecom_http_{}", status.as_u16()),
            };
            return Err(redact(reason));
        }
        Ok(json!({ "ok": true, "channel": "wecom" }))
    }

    /// One webhook POST with Node's fetch error mapping (`redirect: 'error'`, 10 s timeout): the
    /// body of a 2xx answer, or the channel's Chinese error text.
    async fn post_webhook(
        &self,
        channel: &str,
        label: &str,
        url: &str,
        body: String,
    ) -> Result<String, String> {
        let res = self
            .http
            .post(self.url(channel, url))
            .header("content-type", "application/json; charset=utf-8")
            .body(body)
            .send()
            .await
            .map_err(|e| net_error_text(label, &e))?;
        let status = res.status();
        if status.is_redirection() {
            // fetch `redirect: 'error'` rejects (a network error, not an HTTP status).
            return Err(format!("{label} 连接失败"));
        }
        if !status.is_success() {
            return Err(format!("{label} HTTP {}", status.as_u16()));
        }
        res.text().await.map_err(|e| net_error_text(label, &e))
    }

    /// notify.mjs `sendFeishuNotify(cfg, message)`.
    async fn feishu(&self, cfg: &Value, message: &Value) -> Result<Value, String> {
        let f = cfg.get("feishu").cloned().unwrap_or(Value::Null);
        if !is_truthy(f.get("webhook")) {
            return Err("飞书 Webhook 未配置".into());
        }
        let webhook = js_str(&f["webhook"]);
        if !FEISHU_WEBHOOK.is_match(&webhook) {
            return Err(FEISHU_WEBHOOK_FORMAT_ERROR.into());
        }
        let mut payload = json!({ "msg_type": "interactive", "card": feishu_card(message) });
        if is_truthy(f.get("secret")) {
            let ts = ((vm2_core::jscompat_local::time::now_millis() / 1000.0).floor() as i64)
                .to_string();
            payload["timestamp"] = json!(ts);
            payload["sign"] = json!(feishu_sign(&ts, &js_str(&f["secret"])));
        }
        let raw = self
            .post_webhook(
                "feishu",
                "飞书 / Lark Webhook",
                &webhook,
                payload.to_string(),
            )
            .await?;
        let data: Value =
            serde_json::from_str(&raw).map_err(|_| "飞书 Webhook 返回了无效响应".to_owned())?;
        let code = data
            .get("code")
            .filter(|v| !v.is_null())
            .or_else(|| data.get("StatusCode"));
        match code.and_then(js_integer) {
            Some(0) => Ok(json!({ "ok": true, "channel": "feishu" })),
            Some(19021) => Err("飞书签名校验失败，请检查机器人签名密钥".into()),
            Some(19022) => Err("飞书机器人拒绝请求，请检查 IP 白名单".into()),
            Some(19024) => Err("飞书机器人拒绝请求，请检查关键词设置".into()),
            Some(c) => Err(format!("飞书 Webhook 错误码 {c}")),
            None => Err("飞书 Webhook 返回了无效响应".into()),
        }
    }

    /// notify.mjs `sendDingtalkNotify(cfg, message)`.
    async fn dingtalk(&self, cfg: &Value, message: &Value) -> Result<Value, String> {
        let d = cfg.get("dingtalk").cloned().unwrap_or(Value::Null);
        if !is_truthy(d.get("webhook")) {
            return Err("钉钉 Webhook 未配置".into());
        }
        let webhook = js_str(&d["webhook"]);
        if !DINGTALK_WEBHOOK.is_match(&webhook) {
            return Err(DINGTALK_WEBHOOK_FORMAT_ERROR.into());
        }
        let mut target = webhook.clone();
        if is_truthy(d.get("secret")) {
            let ts = (vm2_core::jscompat_local::time::now_millis() as i64).to_string();
            let sign = dingtalk_sign(&ts, &js_str(&d["secret"]));
            target = format!(
                "{webhook}&timestamp={ts}&sign={}",
                vm2_panel::jscompat_local::encode_uri_component(&sign)
            );
        }
        let payload = json!({
            "msgtype": "markdown",
            "markdown": dingtalk_markdown(message),
            "at": { "isAtAll": is_truthy(d.get("mention_all")) },
        });
        let raw = self
            .post_webhook("dingtalk", "钉钉 Webhook", &target, payload.to_string())
            .await?;
        let data: Value =
            serde_json::from_str(&raw).map_err(|_| "钉钉 Webhook 返回了无效响应".to_owned())?;
        match data.get("errcode").and_then(js_integer) {
            Some(0) => Ok(json!({ "ok": true, "channel": "dingtalk" })),
            Some(310000) => {
                let msg = data
                    .get("errmsg")
                    .map(js_str)
                    .unwrap_or_default()
                    .to_lowercase();
                Err(if msg.contains("sign") || msg.contains("timestamp") {
                    "钉钉签名校验失败，请检查机器人加签密钥或系统时间"
                } else if msg.contains("ip") || msg.contains("whitelist") {
                    "钉钉机器人拒绝请求，请检查 IP 白名单"
                } else if msg.contains("keyword") {
                    "钉钉机器人拒绝请求，请检查自定义关键词设置"
                } else {
                    "钉钉机器人安全校验未通过，请检查加签密钥、关键词或 IP 白名单"
                }
                .into())
            }
            Some(300001) => Err("钉钉机器人不存在或凭证无效，请检查 Webhook 地址".into()),
            Some(130101) => Err("钉钉机器人发送频率超限，请稍后重试".into()),
            Some(c) => Err(format!("钉钉 Webhook 错误码 {c}")),
            None => Err("钉钉 Webhook 返回了无效响应".into()),
        }
    }
}

/// Feishu custom bot signing: HMAC-SHA256 keyed by `"<timestamp>\n<secret>"` over an empty
/// message, base64.
pub fn feishu_sign(timestamp: &str, secret: &str) -> String {
    let key = format!("{timestamp}\n{secret}");
    let mac = <Hmac<Sha256> as Mac>::new_from_slice(key.as_bytes()).expect("hmac accepts any key");
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// DingTalk custom bot signing: HMAC-SHA256 keyed by `secret` over `"<timestamp>\n<secret>"`,
/// base64 (URL-encoded by the caller).
pub fn dingtalk_sign(timestamp: &str, secret: &str) -> String {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("hmac accepts any key");
    mac.update(format!("{timestamp}\n{secret}").as_bytes());
    base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes())
}

/// Node's fetch failure classes for the webhook senders.
fn net_error_text(label: &str, e: &reqwest::Error) -> String {
    let mut chain = e.to_string().to_lowercase();
    let mut src: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    while let Some(s) = src {
        chain.push(' ');
        chain.push_str(&s.to_string().to_lowercase());
        if let Some(io) = s.downcast_ref::<std::io::Error>() {
            if io.kind() == std::io::ErrorKind::TimedOut {
                return format!("{label} 请求超时");
            }
        }
        src = s.source();
    }
    if e.is_timeout() {
        format!("{label} 请求超时")
    } else if chain.contains("dns error") || chain.contains("failed to lookup address") {
        format!("{label} DNS 解析失败")
    } else if chain.contains("certificate") || chain.contains("tls") || chain.contains("ssl") {
        format!("{label} TLS 校验失败")
    } else {
        format!("{label} 连接失败")
    }
}

/// `Number.isInteger(code) ? code : undefined` (a JSON number with no fraction).
fn js_integer(v: &Value) -> Option<i64> {
    let x = v.as_f64()?;
    (x.is_finite() && x.fract() == 0.0).then_some(x as i64)
}

/// `Number(x).toLocaleString('zh-CN')` for the request counter (grouped thousands, ≤ 3 decimals).
fn locale_zh(x: f64) -> String {
    if !x.is_finite() {
        return vm2_notify::js::number_to_string(x);
    }
    let r = (x * 1000.0).round() / 1000.0;
    let neg = r < 0.0;
    let s = vm2_notify::js::number_to_string(r.abs());
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) => (i.to_owned(), Some(f.to_owned())),
        None => (s, None),
    };
    let mut grouped = String::new();
    for (i, c) in int.chars().enumerate() {
        if i > 0 && (int.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    let mut out = if neg { format!("-{grouped}") } else { grouped };
    if let Some(f) = frac {
        out.push('.');
        out.push_str(&f);
    }
    out
}

fn str_or(v: Option<&Value>, d: &str) -> String {
    if is_truthy(v) {
        js_str(v.unwrap_or(&Value::Null))
    } else {
        d.to_owned()
    }
}

fn js_arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn join_js(items: &[Value], sep: &str) -> String {
    items
        .iter()
        .map(|v| vm2_notify::js::to_js_string_or_empty(Some(v)))
        .collect::<Vec<_>>()
        .join(sep)
}

/// `Number(x) || 0` as a JS number string.
fn count_str(v: Option<&Value>) -> String {
    let x = vm2_notify::js::to_number(v);
    vm2_notify::js::number_to_string(if x.is_nan() { 0.0 } else { x })
}

/// `x || 0` as text (`String(today.errors || 0)`).
fn or0(v: Option<&Value>) -> String {
    if is_truthy(v) {
        vm2_notify::js::to_js_string(v)
    } else {
        "0".into()
    }
}

fn sla_text(today: &Value) -> String {
    match today.get("sla") {
        None | Some(Value::Null) => "—".into(),
        Some(v) => format!(
            "{}%",
            vm2_notify::js::to_fixed(vm2_notify::js::to_number(Some(v)) * 100.0, 1)
        ),
    }
}

/// The non-zero pool flags (`['限额', pool.limited], ...].filter(([, count]) => Number(count) > 0)`).
fn pool_flags(pool: &Value) -> Vec<String> {
    [
        ("限额", "limited"),
        ("告警", "warned"),
        ("无凭证", "no_token"),
        ("封禁/吊销", "revoked"),
        ("今日封禁/吊销", "today_revoked"),
        ("失效", "invalid"),
        ("今日失效", "today_invalid"),
    ]
    .into_iter()
    .filter(|(_, k)| vm2_notify::js::to_number(pool.get(*k)) > 0.0)
    .map(|(label, k)| format!("{label} {}", vm2_notify::js::to_js_string(pool.get(k))))
    .collect()
}

/// notify.mjs `FEISHU_EVENT_COLORS[eventType] || 'blue'`.
fn feishu_color(event_type: &str) -> &'static str {
    match event_type {
        "pool_empty" | "pool_quota_5h" | "pool_quota_7d" | "vm_down" | "revoked" | "jev_paused" => {
            "red"
        }
        "invalid" | "pool_low" | "account_down" | "account_quota_5h" | "account_quota_7d"
        | "jev_http_400_burst" => "orange",
        "pool_recovered"
        | "pool_quota_5h_recovered"
        | "pool_quota_7d_recovered"
        | "account_up"
        | "account_quota_5h_recovered"
        | "account_quota_7d_recovered"
        | "jev_resumed" => "green",
        _ => "blue",
    }
}

fn feishu_table(cells: &[(&str, String)]) -> Value {
    let columns: Vec<Value> = cells
        .iter()
        .enumerate()
        .map(|(i, (label, _))| {
            json!({
                "name": format!("value_{i}"), "display_name": label, "data_type": "text",
                "width": if i == 0 { "34%" } else { "33%" }, "horizontal_align": "center",
            })
        })
        .collect();
    let mut row = serde_json::Map::new();
    for (i, (_, v)) in cells.iter().enumerate() {
        row.insert(format!("value_{i}"), json!(v));
    }
    json!({
        "tag": "table", "page_size": 1, "row_height": "low",
        "header_style": { "bold": true, "text_align": "center" },
        "columns": columns, "rows": [row],
    })
}

/// notify.mjs `feishuCard(message)`.
pub fn feishu_card(message: &Value) -> Value {
    let plain = |c: String| json!({ "tag": "plain_text", "content": c });
    let paragraph = |c: String| json!({ "tag": "div", "text": plain(c) });
    let text_block =
        |lines: &[Value]| paragraph(truncate_utf8(&join_js(lines, "\n"), FEISHU_TEXT_MAX_BYTES));
    let mut el: Vec<Value> = Vec::new();
    let section = |el: &mut Vec<Value>, title: &str, content: Vec<Value>| {
        if !el.is_empty() {
            el.push(json!({ "tag": "hr" }));
        }
        el.push(json!({ "tag": "markdown", "content": format!("**{title}**") }));
        el.extend(content);
    };
    let event_type = message.get("eventType").map(js_str).unwrap_or_default();
    if event_type == "test" {
        el.push(paragraph("飞书群机器人已收到 VM2API 的测试通知。".into()));
    } else {
        let details = js_arr(message.get("details"));
        if !details.is_empty() {
            section(&mut el, "事件详情", vec![text_block(details)]);
        }
        let metrics = js_arr(message.get("metrics"));
        if !metrics.is_empty() {
            if !el.is_empty() {
                el.push(json!({ "tag": "hr" }));
            }
            let columns: Vec<Value> = metrics
                .iter()
                .map(|m| {
                    let label = vm2_notify::js::to_js_string(m.get(0));
                    json!({
                        "tag": "column", "width": "weighted", "weight": 1,
                        "elements": [{ "tag": "markdown", "content": format!("**{}**\n{label}", count_str(m.get(1))) }],
                    })
                })
                .collect();
            el.push(json!({ "tag": "column_set", "flex_mode": "none", "columns": columns }));
        }
        if let Some(pool) = message.get("pool").filter(|p| is_truthy(Some(p))) {
            el.push(paragraph(format!(
                "已配置凭证 {} / {} 个槽位",
                vm2_notify::js::to_js_string(pool.get("with_token")),
                vm2_notify::js::to_js_string(pool.get("total"))
            )));
            let flags = pool_flags(pool);
            if !flags.is_empty() {
                el.push(paragraph(flags.join(" · ")));
            }
        }
        if let Some(today) = message.get("today").filter(|t| is_truthy(Some(t))) {
            let requests = locale_zh(vm2_notify::js::num0(today.get("requests")));
            section(
                &mut el,
                "今日用量",
                vec![feishu_table(&[
                    ("请求量", requests),
                    ("Token", vm2_notify::pool::fmt_tok(today.get("tokens"))),
                    ("费用", vm2_notify::pool::fmt_usd(today.get("cost"))),
                ])],
            );
            section(
                &mut el,
                "今日请求健康",
                vec![feishu_table(&[
                    ("SLA", sla_text(today)),
                    ("失败请求", or0(today.get("errors"))),
                    (
                        "429 / 529",
                        format!(
                            "{} / {}",
                            or0(today.get("status_429")),
                            or0(today.get("status_529"))
                        ),
                    ),
                ])],
            );
        }
        let issues = js_arr(message.get("issues"));
        if !issues.is_empty() {
            section(&mut el, "今日不可用 / 失效", vec![text_block(issues)]);
        }
    }
    if el.is_empty() {
        let fallback = str_or(message.get("text"), &str_or(message.get("title"), "VM2API"));
        el.push(text_block(&[json!(fallback)]));
    }
    let time = message.get("time").filter(|t| is_truthy(Some(t)));
    let link = str_or(message.get("consoleLink"), "");
    if event_type != "test" && (time.is_some() || !link.is_empty()) {
        el.push(json!({ "tag": "hr" }));
    }
    if let Some(t) = time {
        el.push(paragraph(format!("{} · 北京时间", js_str(t))));
    }
    if HTTP_LINK.is_match(&link) {
        el.push(json!({
            "tag": "button", "type": "default", "text": plain("打开集群控制台".into()),
            "behaviors": [{ "type": "open_url", "default_url": link }],
        }));
    }
    json!({
        "schema": "2.0",
        "header": {
            "template": feishu_color(&event_type),
            "title": plain(truncate_utf8(&str_or(message.get("title"), "VM2API 通知"), 180)),
            "subtitle": plain("VM2API · 通知".into()),
        },
        "body": { "direction": "vertical", "padding": "12px 16px 12px 16px", "elements": el },
    })
}

/// notify.mjs `dingtalkMarkdown(message)` → `{ title, text }`.
pub fn dingtalk_markdown(message: &Value) -> Value {
    let title = truncate_utf8(&str_or(message.get("title"), "VM2API 通知"), 180);
    let mut blocks = vec![format!("### {title}"), "> VM2API · 通知".to_owned()];
    if message.get("eventType").map(js_str).as_deref() == Some("test") {
        blocks.push("钉钉群机器人已收到 VM2API 的测试通知。".into());
    } else {
        let mut sections: Vec<String> = Vec::new();
        let details = js_arr(message.get("details"));
        if !details.is_empty() {
            let mut lines = vec!["**事件详情**".to_owned()];
            lines.extend(
                details
                    .iter()
                    .map(|d| format!("- {}", vm2_notify::js::to_js_string(Some(d)))),
            );
            sections.push(lines.join("\n"));
        }
        let metrics = js_arr(message.get("metrics"));
        if !metrics.is_empty() {
            let parts: Vec<String> = metrics
                .iter()
                .map(|m| {
                    format!(
                        "{} **{}**",
                        vm2_notify::js::to_js_string(m.get(0)),
                        count_str(m.get(1))
                    )
                })
                .collect();
            sections.push(format!("**账号池状态**：{}", parts.join(" · ")));
        }
        if let Some(pool) = message.get("pool").filter(|p| is_truthy(Some(p))) {
            let nz = |k: &str| match pool.get(k).filter(|v| !v.is_null()) {
                Some(v) => vm2_notify::js::to_js_string(Some(v)),
                None => "0".into(),
            };
            let mut pool_lines = vec![format!(
                "已配置凭证 {} / {} 个槽位",
                nz("with_token"),
                nz("total")
            )];
            let flags = pool_flags(pool);
            if !flags.is_empty() {
                pool_lines.push(flags.join(" · "));
            }
            sections.push(pool_lines.join("  \n"));
        }
        if let Some(today) = message.get("today").filter(|t| is_truthy(Some(t))) {
            sections.push(format!(
                "**今日用量**：请求量 {} · Token {} · 费用 {}",
                locale_zh(vm2_notify::js::num0(today.get("requests"))),
                vm2_notify::pool::fmt_tok(today.get("tokens")),
                vm2_notify::pool::fmt_usd(today.get("cost"))
            ));
            sections.push(format!(
                "**今日请求健康**：SLA {} · 失败请求 {} · 429 / 529 {} / {}",
                sla_text(today),
                or0(today.get("errors")),
                or0(today.get("status_429")),
                or0(today.get("status_529"))
            ));
        }
        let issues = js_arr(message.get("issues"));
        if !issues.is_empty() {
            let mut lines = vec!["**今日不可用 / 失效**".to_owned()];
            lines.extend(issues.iter().map(|i| vm2_notify::js::to_js_string(Some(i))));
            sections.push(lines.join("  \n"));
        }
        if sections.is_empty() {
            let fallback = str_or(message.get("text"), &str_or(message.get("title"), "VM2API"));
            sections.push(fallback.split('\n').collect::<Vec<_>>().join("  \n"));
        }
        blocks.extend(sections);
    }
    if let Some(t) = message.get("time").filter(|t| is_truthy(Some(t))) {
        blocks.push(format!("> {} · 北京时间", js_str(t)));
    }
    let link = str_or(message.get("consoleLink"), "");
    if HTTP_LINK.is_match(&link) {
        blocks.push(format!("[打开集群控制台]({})", link.replace(')', "%29")));
    }
    json!({ "title": title, "text": truncate_utf8(&blocks.join("\n\n"), DINGTALK_TEXT_MAX_BYTES) })
}

fn js_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        _ => true,
    }
}

/// notify.mjs `truncateUtf8(text, maxBytes)`.
pub fn truncate_utf8(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let suffix = "\n…";
    let mut cut = max - suffix.len();
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{suffix}", &text[..cut])
}

/// notify.mjs `redactWecomError`.
fn redact_wecom(text: &str, hook: &str, url: &str) -> String {
    let key = url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "key")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default();
    let mut out = if text.is_empty() {
        "wecom_failed".to_owned()
    } else {
        text.to_owned()
    };
    for secret in [hook, url, key.as_str()] {
        if !secret.is_empty() {
            out = out.split(secret).collect::<Vec<_>>().join("***");
        }
    }
    out.chars().take(180).collect()
}

#[async_trait]
impl NotifyBackend for ProcessNotify {
    async fn send(&self, cfg: &Value, channel: &str, message: &NotifyMessage) -> Value {
        self.send_value(
            cfg,
            channel,
            &json!({ "title": message.title, "text": message.text }),
        )
        .await
    }
    /// `sendNotifyTest(trial, channel, { baseUrl, snapshot: monitor.getSnapshot() || pool snapshot })`:
    /// the channel sender's row, or its error (Node throws → 400 `notify_test_failed`).
    async fn send_test(&self, cfg: &Value, channel: &str) -> Result<Value, String> {
        let m = self.monitor();
        let now = vm2_core::jscompat_local::time::now_millis();
        let snap = match &m {
            Some(m) => match m.snapshot() {
                Some(s) => Some(s),
                None => m.ports.snapshot().await,
            },
            None => None,
        };
        let base = m.as_ref().map(|m| m.base_url.clone()).unwrap_or_default();
        let msg = Monitor::test_message(cfg, channel, snap.as_ref(), &base, now);
        let r = self.send_value(cfg, channel, &msg).await;
        if r.get("ok") == Some(&Value::Bool(true)) {
            Ok(r)
        } else {
            Err(r
                .get("error")
                .map(js_str)
                .unwrap_or_else(|| "notify_test_failed".into()))
        }
    }
    async fn preview(&self, _cfg: &Value, kind: &str) -> Result<Value, String> {
        match self.monitor() {
            Some(m) => Ok(m.preview(kind).await),
            None => Err("notify_monitor_unavailable".into()),
        }
    }
    async fn send_report(&self, _cfg: &Value, kind: &str) -> Result<Value, String> {
        match self.monitor() {
            Some(m) => Ok(m.send_report(kind, true).await),
            None => Err("notify_monitor_unavailable".into()),
        }
    }
    async fn run_once(&self, _cfg: &Value, digest: bool) -> Value {
        match self.monitor() {
            Some(m) => m.run_once(true, false, digest).await,
            None => json!({ "events": [], "dispatched": [] }),
        }
    }
    fn monitor_state(&self) -> Option<Value> {
        let m = self.monitor()?;
        let next = vm2_notify::monitor::next_runs_view(&self.slot.next.lock());
        Some(m.state_view(next))
    }
    /// `setConfig(next)` → `start({ immediate: false })`: new config, report crons recomputed,
    /// the interval restarts from now.
    fn reconfigure(&self, cfg: &Value) {
        if let Some(m) = self.monitor() {
            let c = m.set_config(cfg);
            let now = vm2_core::jscompat_local::time::now_millis();
            *self.slot.next.lock() = vm2_notify::monitor::next_report_runs(&c, now);
            *self.slot.last_run.lock() = Some(now);
        }
    }
}

/// The monitor behind the backend (set once the panel exists).
#[derive(Default)]
pub struct MonitorSlot {
    pub monitor: OnceLock<Arc<Monitor>>,
    /// Next report fire times (ms) per type, recomputed on `setConfig` and after each fire.
    pub next: parking_lot::Mutex<Vec<(&'static str, Option<f64>)>>,
    /// Interval bookkeeping of the leader job: last check start (ms), `run_on_start` pending.
    pub last_run: parking_lot::Mutex<Option<f64>>,
    pub confirm_due: parking_lot::Mutex<Option<f64>>,
}

impl ProcessNotify {
    /// `dispatchNotify(cfg, message, { channels })` with the full message object.
    pub async fn dispatch_message(
        &self,
        cfg: &Value,
        message: &Value,
        channels: Option<&[String]>,
    ) -> Value {
        let ready = vm2_panel::notify::channels_ready(cfg);
        if !is_truthy(ready.get("any")) {
            return json!({ "ok": false, "error": "no_channel", "results": [] });
        }
        let mut results = Vec::new();
        for ch in vm2_panel::notify::CHANNELS {
            if !is_truthy(ready.get(ch)) || channels.is_some_and(|c| !c.iter().any(|x| x == ch)) {
                continue;
            }
            results.push(self.send_value(cfg, ch, message).await);
        }
        let ok = results
            .iter()
            .any(|r| r.get("ok") == Some(&Value::Bool(true)));
        json!({ "ok": ok, "results": results })
    }

    /// One channel with the full message object (`NOTIFY_CHANNELS[channel].send`).
    pub async fn send_value(&self, cfg: &Value, channel: &str, message: &Value) -> Value {
        let r = match channel {
            "telegram" => self.telegram_value(cfg, message).await,
            "wecom" => {
                let m = NotifyMessage {
                    kind: js_str(message.get("eventType").unwrap_or(&Value::Null)),
                    title: js_str(message.get("title").unwrap_or(&Value::Null)),
                    text: js_str(message.get("text").unwrap_or(&Value::Null)),
                };
                self.wecom(cfg, &m).await
            }
            "email" => self.email(cfg, message).await,
            "feishu" => self.feishu(cfg, message).await,
            "dingtalk" => self.dingtalk(cfg, message).await,
            other => Err(format!("unknown_notify_channel {other}")),
        };
        match r {
            Ok(v) => v,
            Err(e) => {
                json!({ "ok": false, "channel": channel, "error": e.chars().take(180).collect::<String>() })
            }
        }
    }

    async fn telegram_value(&self, cfg: &Value, message: &Value) -> Result<Value, String> {
        let tg = cfg.get("telegram").cloned().unwrap_or(Value::Null);
        let resolved = crate::cp_wire::telegram::resolve_route_target(Some(&tg), message);
        if resolved.bot_token.is_empty() || resolved.chat_id.is_empty() {
            return Err("telegram_not_configured".into());
        }
        let token = resolved.bot_token;
        let proxy = tg
            .get("proxy_url")
            .filter(|v| is_truthy(Some(v)))
            .map(js_str)
            .unwrap_or_default();
        let post = crate::cp_wire::telegram::ReqwestPost::new(&proxy, self.test_endpoint.clone())
            .map_err(|e| {
            crate::cp_wire::telegram::redact_error(&e, token.trim(), proxy.trim())
        })?;
        crate::cp_wire::telegram::send_message(
            cfg,
            message,
            &crate::cp_wire::telegram::Opts::default(),
            &post,
            &crate::cp_wire::telegram::SystemClock,
            &self.tg_rate,
        )
        .await
    }

    pub fn monitor(&self) -> Option<Arc<Monitor>> {
        self.slot.monitor.get().cloned()
    }

    /// Attach the monitor and compute the report schedule.
    pub fn attach(&self, m: Arc<Monitor>) {
        let cfg = m.config();
        let now = vm2_core::jscompat_local::time::now_millis();
        *self.slot.next.lock() = vm2_notify::monitor::next_report_runs(&cfg, now);
        let _ = self.slot.monitor.set(m);
    }

    /// notify.mjs `sendEmailNotify` ([`crate::cp_wire::smtp`]). `VM2D_NOTIFY_TEST_ENDPOINT` set: the
    /// SMTP connection goes to `VM2D_NOTIFY_TEST_SMTP` (`host:port`, plain TCP) or fails, never to
    /// the configured server.
    async fn email(&self, cfg: &Value, message: &Value) -> Result<Value, String> {
        let now = vm2_core::jscompat_local::time::now_millis();
        if self.test_endpoint.is_some() {
            let target = self
                .test_smtp
                .clone()
                .ok_or_else(|| "email_test_target_missing".to_owned())?;
            let t = TestSmtp(target);
            return crate::cp_wire::smtp::send_email(cfg, message, &t, now, 20_000.0).await;
        }
        crate::cp_wire::smtp::send_email(
            cfg,
            message,
            &crate::cp_wire::smtp::NetTransport::default(),
            now,
            20_000.0,
        )
        .await
    }
}

/// `snapshotVmConnectivity(listVms())` (vm-connectivity.mjs) over the slot views: status only;
/// `vmNodeReady` is true for local slots, the kernel fault table is not consulted.
pub fn vm_connectivity(vms: &[Value]) -> Vec<Value> {
    vms.iter()
        .map(|vm| {
            let status = js_str(vm.get("status").unwrap_or(&Value::Null)).to_lowercase();
            // The reaper stops a slot on purpose some time after its credential died; that death
            // was already reported, and the slot is not an outage.
            let reaped = status == "stopped"
                && matches!(
                    vm.pointer("/auto_stop/state").and_then(Value::as_str),
                    // The slot stops a moment before the record says "completed".
                    Some("pending" | "completed")
                )
                && is_truthy(vm.pointer("/unschedulable/reason"));
            let ignored = reaped
                || vm.get("schedule_off") == Some(&Value::Bool(true))
                || vm.pointer("/schedule_hold/reason").and_then(Value::as_str) == Some("maintenance")
                || status == "disabled";
            let reason = if !ignored && ["stopped", "dead", "error"].contains(&status.as_str()) {
                Some(format!("runtime_{status}"))
            } else {
                None
            };
            let online = if ignored {
                Value::Null
            } else if reason.is_some() {
                json!(false)
            } else if status == "running" || status == "ok" {
                json!(true)
            } else {
                Value::Null
            };
            json!({
                "id": vm.get("id"),
                "node_id": vm.get("node_id").filter(|v| is_truthy(Some(v))).cloned().unwrap_or(Value::Null),
                "monitored": !ignored, "online": online, "reason": reason, "detail": null,
            })
        })
        .collect()
}

#[test]
fn a_reaped_slot_is_not_an_outage_but_a_crashed_one_is() {
    let reaped = json!({
        "id": "vm-1", "status": "stopped", "auto_stop": { "state": "completed" },
        "unschedulable": { "reason": "oauth_revoked" },
    });
    let mut crashed = reaped.clone();
    crashed["status"] = json!("dead");
    let mut stopped = reaped.clone();
    stopped["unschedulable"] = Value::Null;
    let out = vm_connectivity(&[reaped, crashed, stopped]);
    assert_eq!(
        (&out[0]["monitored"], &out[0]["online"]),
        (&json!(false), &Value::Null)
    );
    assert_eq!(out[1]["reason"], "runtime_dead");
    assert_eq!(out[2]["reason"], "runtime_stopped");
}

// ------------------------------------------------------------------------------ host stats

fn read_proc(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// `{ total, available }` from /proc/meminfo (bytes).
fn meminfo() -> Option<(f64, f64)> {
    let t = read_proc("/proc/meminfo")?;
    let field = |k: &str| -> Option<f64> {
        t.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
            .map(|kb| kb * 1024.0)
    };
    Some((field("MemTotal:")?, field("MemAvailable:")?))
}

fn loadavg() -> [f64; 3] {
    let t = read_proc("/proc/loadavg").unwrap_or_default();
    let mut it = t
        .split_whitespace()
        .map(|v| v.parse::<f64>().unwrap_or(0.0));
    [
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
        it.next().unwrap_or(0.0),
    ]
}

fn rss_bytes() -> f64 {
    read_proc("/proc/self/statm")
        .and_then(|t| {
            t.split_whitespace()
                .nth(1)
                .and_then(|v| v.parse::<f64>().ok())
        })
        .map_or(0.0, |pages| pages * 4096.0)
}

fn host_uptime() -> f64 {
    read_proc("/proc/uptime")
        .and_then(|t| {
            t.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        })
        .unwrap_or(0.0)
}

fn round1(x: f64) -> f64 {
    vm2_store::jscompat_local::math_round(x * 10.0) / 10.0
}

/// `(busy, total)` CPU time since boot from the first line of `/proc/stat`.
fn cpu_times(stat: &str) -> Option<(f64, f64)> {
    let t: Vec<f64> = stat
        .lines()
        .next()?
        .strip_prefix("cpu ")?
        .split_whitespace()
        .take(8)
        .map(|v| v.parse().unwrap_or(0.0))
        .collect();
    let total: f64 = t.iter().sum();
    // idle + iowait
    Some((total - t.get(3)? - t.get(4)?, total))
}

fn cpu_pct_between(a: (f64, f64), b: (f64, f64)) -> f64 {
    let total = b.1 - a.1;
    if total <= 0.0 {
        return 0.0;
    }
    round1(((b.0 - a.0) / total * 100.0).clamp(0.0, 100.0))
}

/// `hostStats()` (panel-api.mjs) from the local `/proc`: measured CPU %, memory, process RSS and
/// uptimes. `heap_*` are the process RSS (no JS heap); `memory_pressure` is null.
pub fn host_stats(started: std::time::Instant, cpu_pct: f64) -> Value {
    let n = vm2_notify::js::num;
    let [l1, l5, l15] = loadavg();
    let (cpus, _) = super::p10live::host_cpu_stats(l1);
    let (total, avail) = meminfo().unwrap_or((0.0, 0.0));
    let used = (total - avail).max(0.0);
    let pct = if total > 0.0 {
        round1(used / total * 100.0)
    } else {
        0.0
    };
    let rss = rss_bytes();
    json!({
        "cpu_count": n(cpus),
        "load1": n(l1),
        "load5": n(l5),
        "load15": n(l15),
        "cpu_pct": n(cpu_pct),
        "mem_total": n(total),
        "mem_free": n(avail),
        "mem_used": n(used),
        "mem_pct": n(pct),
        "rss": n(rss),
        "heap_used": n(rss),
        "heap_total": n(rss),
        "uptime": n(host_uptime()),
        "proc_uptime": n(started.elapsed().as_secs_f64()),
        "memory_pressure": null,
    })
}

// ------------------------------------------------------------------------------ monitor ports

/// The production [`Ports`]: slot views + billing + today window (the panel's P10 deps, the same
/// path as `/dashboard`), scheduler pools and the operational SQL in PostgreSQL, host stats.
pub struct ProcessPorts {
    pub store: vm2_store::Store,
    pub p10: Option<Arc<vm2_panel::p10::P10Deps>>,
    /// CRAG license reads (`createCragLicenseScan` over P8 `SlotLicenses`, 300 s cache).
    pub p8: Option<Arc<vm2_panel::p8::P8Deps>>,
    pub crag_cache: parking_lot::Mutex<Option<(f64, Vec<Value>)>>,
    pub notify: Arc<ProcessNotify>,
    pub started: std::time::Instant,
    /// The mounted data directory: its filesystem is the host disk the report shows.
    pub data_dir: String,
    /// CPU times at the previous check.
    pub cpu: parking_lot::Mutex<Option<(f64, f64)>>,
}

fn qualify(pred: &str) -> String {
    static S: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bstatus\b").expect("static regex"));
    static E: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\berror_code\b").expect("static regex"));
    E.replace_all(&S.replace_all(pred, "u.status"), "u.error_code")
        .into_owned()
}

type SqlParam<'a> = &'a (dyn deadpool_postgres::tokio_postgres::types::ToSql + Sync);

impl ProcessPorts {
    /// CPU use since the previous check. Load average counts waiting tasks too, so it reads 100%
    /// on a host that is half idle.
    async fn cpu_pct(&self) -> f64 {
        let read = || read_proc("/proc/stat").and_then(|t| cpu_times(&t));
        let mut from = *self.cpu.lock();
        if from.is_none() {
            from = read();
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
        let to = read();
        *self.cpu.lock() = to;
        from.zip(to).map_or(0.0, |(a, b)| cpu_pct_between(a, b))
    }

    /// Rows as JSON objects (bigint / float8 / text columns); `Err` = pool or query failure.
    async fn query_rows(&self, sql: &str, params: &[SqlParam<'_>]) -> Result<Vec<Value>, String> {
        let c = self.store.db().heavy().await.map_err(|e| e.to_string())?;
        let rows = c.query(sql, params).await.map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|r| {
                let mut m = serde_json::Map::new();
                for (i, col) in r.columns().iter().enumerate() {
                    let v = r
                        .try_get::<_, Option<i64>>(i)
                        .ok()
                        .flatten()
                        .map(|x| json!(x))
                        .or_else(|| {
                            r.try_get::<_, Option<f64>>(i)
                                .ok()
                                .flatten()
                                .map(|x| json!(x))
                        })
                        .or_else(|| {
                            r.try_get::<_, Option<String>>(i)
                                .ok()
                                .flatten()
                                .map(|x| json!(x))
                        })
                        .unwrap_or(Value::Null);
                    m.insert(col.name().to_owned(), v);
                }
                Value::Object(m)
            })
            .collect())
    }

    async fn rows(&self, sql: &str, since: &str) -> Option<Vec<Value>> {
        self.query_rows(sql, &[&since]).await.ok()
    }

    /// #3846 snapshot.mjs `queryAccountOverloadBursts({ sinceIso, untilIso, threshold })` (only when
    /// the monitor and the event are on, else `None` = key absent); a failed read is `null`.
    async fn account_overload_bursts(&self, cfg: &Value, now: f64) -> Option<Value> {
        if cfg.get("enabled") != Some(&Value::Bool(true))
            || cfg.pointer("/events/account_upstream_error_burst") != Some(&Value::Bool(true))
        {
            return None;
        }
        let window = nn_f64(cfg.pointer("/thresholds/account_error_window_min")).unwrap_or(5.0);
        let threshold = nn_f64(cfg.pointer("/thresholds/account_error_threshold")).unwrap_or(5.0);
        let since = vm2_store::jscompat_local::iso_from_ms((now - window * 60_000.0) as i64);
        let until = vm2_store::jscompat_local::iso_from_ms(now as i64);
        let threshold = threshold as i64;
        match self
            .query_rows(
                vm2_notify::snapshot::ACCOUNT_OVERLOAD_BURSTS_SQL,
                &[&since, &until, &threshold],
            )
            .await
        {
            Ok(rows) => Some(Value::Array(
                vm2_notify::snapshot::reduce_account_overload_rows(&rows),
            )),
            Err(e) => {
                tracing::warn!(error = %e, "[notify] account overload window read failed");
                Some(Value::Null)
            }
        }
    }

    /// `queryPeriodStatsAsync({ sinceIso, label, includeAnthropic400 })` (PG, slot_identities and
    /// upstream_type present like the production schema).
    async fn period(&self, since: &str, label: &str, a400: bool) -> Value {
        let err = qualify(&vm2_store::usage_logs_view::error_pred());
        let sla = qualify(&vm2_store::usage_health::sla_error_pred());
        // Failures on our side or upstream; other 4xx are requests the caller got wrong.
        let fault =
            format!("({sla} AND (u.status < 400 OR u.status >= 500 OR u.status IN (401, 403)))");
        let pool = "COALESCE(u.error_code, '') IN ('pool_exhausted', 'quota_unavailable')";
        let sql = format!(
            "SELECT CASE WHEN si.provider = 'anthropic' THEN 'anthropic' WHEN si.provider = 'openai' THEN 'openai' \
             WHEN si.provider = 'gemini' THEN 'google' \
             WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('google', 'gemini', 'craggemini', 'agy') THEN 'google' \
             WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('openai', 'codex') THEN 'openai' \
             WHEN LOWER(COALESCE(u.upstream_type, '')) IN ('anthropic', 'claude') THEN 'anthropic' \
             WHEN COALESCE(u.vm_id, '') LIKE 'gemini:%' OR LOWER(COALESCE(u.model, '')) LIKE 'gemini%' THEN 'google' \
             WHEN LOWER(COALESCE(u.model, '')) LIKE 'gpt%' OR LOWER(COALESCE(u.model, '')) LIKE 'codex%' \
               OR LOWER(COALESCE(u.model, '')) LIKE 'o1%' OR LOWER(COALESCE(u.model, '')) LIKE 'o3%' \
               OR LOWER(COALESCE(u.model, '')) LIKE 'o4%' THEN 'openai' ELSE 'anthropic' END AS provider, \
             COUNT(*)::bigint AS requests, SUM(COALESCE(u.actual_cost, 0))::float8 AS total_cost, \
             SUM(CASE WHEN {err} THEN 1 ELSE 0 END)::bigint AS errors, \
             SUM(CASE WHEN {sla} THEN 1 ELSE 0 END)::bigint AS sla_errors, \
             COUNT(*) FILTER (WHERE {fault})::bigint AS fault_errors, \
             COUNT(*) FILTER (WHERE {fault} AND {pool})::bigint AS pool_errors, \
             MODE() WITHIN GROUP (ORDER BY u.error_code) FILTER (WHERE {fault} AND NOT {pool}) AS top_error, \
             SUM(CASE WHEN u.status = 429 THEN 1 ELSE 0 END)::bigint AS status_429, \
             SUM(CASE WHEN u.status = 529 THEN 1 ELSE 0 END)::bigint AS status_529, \
             SUM(CASE WHEN u.status >= 500 THEN 1 ELSE 0 END)::bigint AS status_5xx, \
             SUM(CASE WHEN u.upstream_status = 400 THEN 1 ELSE 0 END)::bigint AS audit_400, \
             SUM(CASE WHEN u.status = 400 THEN 1 ELSE 0 END)::bigint AS downstream_400 \
             FROM usage_logs u LEFT JOIN slot_identities si ON si.slot_id = u.vm_id WHERE u.created_at >= $1 GROUP BY 1"
        );
        let Some(usage) = self.rows(&sql, since).await else {
            return vm2_notify::snapshot::empty_period_stats(since, label);
        };
        let ra = if a400 {
            self.rows(
                "SELECT COUNT(*)::bigint AS cnt FROM request_attempts ra LEFT JOIN slot_identities si ON si.slot_id = ra.vm_id \
                 WHERE ra.started_at >= $1 AND ra.upstream_status = 400 AND (si.provider = 'anthropic' OR \
                 LOWER(COALESCE(ra.model, '')) LIKE 'claude%' OR LOWER(COALESCE(ra.model, '')) LIKE '%sonnet%' \
                 OR LOWER(COALESCE(ra.model, '')) LIKE '%opus%' OR LOWER(COALESCE(ra.model, '')) LIKE '%haiku%' \
                 OR LOWER(COALESCE(ra.model, '')) LIKE '%fable%')",
                since,
            )
            .await
            .and_then(|r| r.into_iter().next())
        } else {
            None
        };
        vm2_notify::snapshot::reduce_period_stats(since, label, &usage, ra.as_ref())
    }

    /// Join the host inventory to one scheduler snapshot for the whole report.
    fn gemini_envs(&self) -> Vec<vm2_notify::snapshot::GeminiEnv> {
        let Some(d) = self.p10.as_ref() else {
            return Vec::new();
        };
        let envs = d.pool_live.gemini_envs();
        if envs.is_empty() {
            return Vec::new();
        }
        let mut snapshot = d.pool_live.live_snapshot().unwrap_or(Value::Null);
        let mut nodes = std::collections::HashMap::new();
        for node in snapshot["nodes"].as_array_mut().into_iter().flatten() {
            if let Some(id) = node["node_key"]
                .as_str()
                .and_then(|k| k.strip_prefix("gemini_env:"))
            {
                nodes.insert(id.to_owned(), node.take());
            }
        }
        envs.into_iter()
            .map(|env| vm2_notify::snapshot::GeminiEnv {
                live_node: env["id"]
                    .as_str()
                    .and_then(|id| nodes.remove(id))
                    .unwrap_or(Value::Null),
                env,
            })
            .collect()
    }

    /// snapshot.mjs `createCragLicenseScan` (non-Codex slots, `getCragLicense(..., { initialize:
    /// false })`, rows with a positive finite `expires_at`; cached 300 s).
    fn crag_licenses(&self, now: f64) -> Vec<Value> {
        if let Some((at, rows)) = self.crag_cache.lock().as_ref() {
            if now - at < 300_000.0 {
                return rows.clone();
            }
        }
        let mut rows = Vec::new();
        if let Some(p8) = self.p8.as_ref() {
            if let Some(lic) = p8.licenses.as_ref() {
                for summary in p8.slots.list() {
                    let (kp, _) = vm2_notify::snapshot::normalize_vm_kind(&summary);
                    if kp == "openai" {
                        continue;
                    }
                    let Some(id) = summary.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(vm) = p8.slots.get(id) else { continue };
                    let answer = lic.get(&vm, false, true);
                    let l = answer.get("license").cloned().unwrap_or(Value::Null);
                    let exp = l.get("expires_at").and_then(Value::as_f64);
                    if let Some(exp) = exp.filter(|e| e.is_finite() && *e > 0.0) {
                        let opt = |k: &str| {
                            l.get(k)
                                .filter(|v| is_truthy(Some(v)))
                                .cloned()
                                .unwrap_or(Value::Null)
                        };
                        rows.push(json!({
                            "vm_id": vm.get("id"),
                            "vm_name": vm.get("name").filter(|v| is_truthy(Some(v))).or(vm.get("id")),
                            "license_id": opt("license_id"),
                            "scope": opt("scope"),
                            "host_id": opt("host_id"),
                            "status": opt("status"),
                            "valid": l.get("valid") == Some(&Value::Bool(true)),
                            "expires_at": exp,
                            "term": opt("term"),
                        }));
                    }
                }
            }
        }
        *self.crag_cache.lock() = Some((now, rows.clone()));
        rows
    }
}

/// `x ?? d` for a numeric config value.
fn nn_f64(v: Option<&Value>) -> Option<f64> {
    v.filter(|x| !x.is_null())
        .map(|x| vm2_notify::js::to_number(Some(x)))
}

#[async_trait]
impl Ports for ProcessPorts {
    fn now(&self) -> f64 {
        vm2_core::jscompat_local::time::now_millis()
    }

    /// `panel.snapshotAccountPool(...)`: the enriched slot views, `stampVmBilling`, today's window.
    async fn snapshot(&self) -> Option<Value> {
        let d = self.p10.as_ref()?;
        let now = self.now();
        let listed = d.slots.list().await;
        let active = d.slots.active_vm_id();
        let mut vms = d.facts.vm_views(listed, active.as_deref(), false).await;
        let snap = d.accounts.snapshot().await;
        let accounts = snap
            .get("accounts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let day_start = vm2_panel::tz::zoned_day_start_ms("Asia/Shanghai", now as i64, 0);
        let today = d
            .usage_totals
            .window_stats(&vm2_store::jscompat_local::iso_from_ms(day_start), false)
            .await;
        let windows = vm2_panel::p10::dashboard::account_windows_pub(d, &snap, &vms);
        let raw_billing = d.usage_totals.billing_stats(&windows, false).await;
        let billing = vm2_panel::p10::dashboard::stamp_vm_billing_pub(
            &mut vms,
            raw_billing.as_ref(),
            &accounts,
            now as i64,
        );
        let mut s =
            vm2_notify::pool::summarize_pool_availability(&vms, now, Some(&billing), Some(&today));
        s[RAW_VMS] = Value::Array(vms);
        Some(s)
    }

    async fn vm_snapshot(&self) -> Option<Vec<Value>> {
        let d = self.p10.as_ref()?;
        Some(vm_connectivity(&d.slots.list().await))
    }

    /// `createSchedulerPoolSnapshot(() => new SchedulerPoolsRepo())`.
    async fn pool_snapshot(&self) -> Option<Vec<Value>> {
        let pools = self
            .store
            .scheduler_pools()
            .list()
            .await
            .unwrap_or_default();
        Some(
            pools
                .into_iter()
                .filter(|p| p.enabled)
                .map(|p| {
                    let v = serde_json::to_value(&p).unwrap_or(Value::Null);
                    let members: Vec<Value> = v
                        .get("members")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|m| m.get("enabled") != Some(&Value::Bool(false)))
                        .collect();
                    let ids: Vec<Value> = members
                        .iter()
                        .filter(|m| matches!(m.get("node_type").and_then(Value::as_str), Some("claude_vm" | "codex_vm")))
                        .map(|m| m.get("node_id").cloned().unwrap_or(Value::Null))
                        .collect();
                    let all: Vec<Value> = members
                        .iter()
                        .map(|m| json!({ "id": m.get("node_id"), "node_type": m.get("node_type") }))
                        .collect();
                    json!({ "id": p.id, "name": p.name, "slug": p.slug, "member_ids": ids, "all_members": all })
                })
                .collect(),
        )
    }

    async fn ops(&self, cfg: &Value, now: f64, include_long: bool) -> Option<OpsInputs> {
        let tz = if is_truthy(cfg.get("timezone")) {
            js_str(&cfg["timezone"])
        } else {
            "Asia/Shanghai".into()
        };
        let iso = |ms: f64| vm2_store::jscompat_local::iso_from_ms(ms as i64);
        let day = vm2_notify::snapshot::day_start_iso_in_tz(now, &tz);
        let win = cfg
            .pointer("/thresholds/anthropic_400_window_min")
            .and_then(Value::as_f64)
            .unwrap_or(10.0)
            .max(1.0);
        let revoked = self
            .rows(
                "SELECT provider, COUNT(DISTINCT credential_key)::bigint AS revoked_cnt FROM credential_lifecycles \
                 WHERE status IN ('revoked', 'banned') AND ended_at >= $1 GROUP BY provider",
                &day,
            )
            .await
            .map(|r| vm2_notify::snapshot::reduce_today_revoked_rows(&r));
        let rpm_p = self.period(&iso(now - 60_000.0), "1m", false).await;
        let rb = rpm_p["requests_by_platform"].clone();
        let total: f64 = ["anthropic", "openai", "google"]
            .iter()
            .map(|k| rb[*k].as_f64().unwrap_or(0.0))
            .sum();
        let keys = self
            .store
            .api_keys()
            .list()
            .await
            .map(|v| {
                v.into_iter()
                    .filter_map(|k| serde_json::to_value(k).ok())
                    .collect::<Vec<_>>()
            })
            .ok();
        let efficiency = vm2_store::repos::notify_audit::NotifyAuditRepo::new(self.store.clone())
            .get_summary("24h", Some(now as i64))
            .await
            .ok();
        Some(OpsInputs {
            today_revoked: revoked,
            daily: self.period(&day, "今日", true).await,
            recent_5m: self.period(&iso(now - 300_000.0), "近 5m", true).await,
            recent_a400: if win == 5.0 {
                None
            } else {
                Some(
                    self.period(
                        &iso(now - win * 60_000.0),
                        &format!("近 {}m", vm2_core::jscompat_local::number_to_string(win)),
                        true,
                    )
                    .await,
                )
            },
            weekly: if include_long {
                Some(
                    self.period(&iso(now - 7.0 * 86_400_000.0), "近 7 天", true)
                        .await,
                )
            } else {
                None
            },
            monthly: if include_long {
                Some(
                    self.period(&iso(now - 30.0 * 86_400_000.0), "近 30 天", true)
                        .await,
                )
            } else {
                None
            },
            rpm: json!({ "total": vm2_core::jscompat_local::json::num(total), "by_platform": rb }),
            gemini_envs: self.gemini_envs(),
            host: Some(host_stats(self.started, self.cpu_pct().await)),
            local_disk: vm2_cluster::local_status::system_statfs(&self.data_dir)
                .map(|st| vm2_cluster::local_status::local_disk(Some(st))),
            local_disks: None,
            cluster: None,
            api_keys: keys,
            crag_licenses: if cfg.pointer("/events/crag_license_expiring")
                == Some(&Value::Bool(false))
            {
                None
            } else {
                Some(self.crag_licenses(now))
            },
            efficiency_24h: efficiency,
            account_overload_bursts: self.account_overload_bursts(cfg, now).await,
        })
    }

    async fn send(&self, cfg: &Value, message: &Value, channels: Option<&[String]>) -> Value {
        self.notify.dispatch_message(cfg, message, channels).await
    }
}

/// Leader job `notify-monitor` (server.mjs `notifyMonitor.start({ immediate: true })` in the leader
/// activation): every 5 s it runs a check when `interval_sec` has passed (the first leader tick runs
/// at once when `run_on_start`), the 30 s credential recheck when due, and fires the report crons
/// (`runReport(type, { force: false })`, period watermarks).
pub fn register(runner: &Arc<vm2_jobs::JobRunner>, notify: Arc<ProcessNotify>) {
    runner.register(
        vm2_jobs::JobSpec::leader("notify-monitor", std::time::Duration::from_secs(5))
            .initial_delay(std::time::Duration::ZERO),
        move |_ctx: vm2_jobs::JobCtx| -> vm2_jobs::JobFuture {
            let notify = notify.clone();
            Box::pin(async move {
                let Some(m) = notify.monitor() else {
                    return Ok(vm2_jobs::JobOutcome::Skipped("no_monitor".into()));
                };
                let cfg = m.config();
                if !is_truthy(cfg.get("enabled")) {
                    *notify.slot.last_run.lock() = None;
                    return Ok(vm2_jobs::JobOutcome::Skipped("disabled".into()));
                }
                let now = vm2_core::jscompat_local::time::now_millis();
                let interval = cfg
                    .get("interval_sec")
                    .and_then(Value::as_f64)
                    .unwrap_or(60.0)
                    * 1000.0;
                let due = {
                    let mut l = notify.slot.last_run.lock();
                    let due = match *l {
                        None => is_truthy(cfg.get("run_on_start")),
                        Some(t) => now - t >= interval,
                    };
                    if l.is_none() && !due {
                        *l = Some(now);
                    }
                    due
                };
                let confirm = notify.slot.confirm_due.lock().is_some_and(|t| now >= t);
                if due || confirm {
                    if due {
                        *notify.slot.last_run.lock() = Some(now);
                    }
                    *notify.slot.confirm_due.lock() = None;
                    let r = m.run_once(true, false, false).await;
                    tracing::debug!(dispatched = %r["dispatched"], "[notify] check");
                    if let Some(d) = m.confirm_recheck_delay_ms() {
                        *notify.slot.confirm_due.lock() = Some(now + d);
                    }
                }
                let fire: Vec<&'static str> = {
                    let mut next = notify.slot.next.lock();
                    let mut out = Vec::new();
                    for (t, n) in next.iter_mut() {
                        if n.is_some_and(|x| now >= x) {
                            out.push(*t);
                        }
                    }
                    if !out.is_empty() {
                        *next = vm2_notify::monitor::next_report_runs(&cfg, now);
                    }
                    out
                };
                for t in fire {
                    let r = m.run_report(t, false).await;
                    tracing::info!(report = t, result = %r, "[notify] report");
                }
                Ok(vm2_jobs::JobOutcome::Done)
            })
        },
    );
}

/// Test transport: every SMTP connection goes to one local `host:port`, plain TCP (no TLS).
struct TestSmtp(String);

#[async_trait]
impl crate::cp_wire::smtp::Transport for TestSmtp {
    async fn connect(
        &self,
        _h: &str,
        _p: u16,
        _secure: bool,
    ) -> Result<Box<dyn crate::cp_wire::smtp::Stream>, String> {
        let s = tokio::net::TcpStream::connect(self.0.as_str())
            .await
            .map_err(|e| e.to_string())?;
        Ok(Box::new(s))
    }
    async fn upgrade(
        &self,
        s: Box<dyn crate::cp_wire::smtp::Stream>,
        _h: &str,
    ) -> Result<Box<dyn crate::cp_wire::smtp::Stream>, String> {
        Ok(s)
    }
}

#[cfg(test)]
mod cpu_tests {
    use super::{cpu_pct_between, cpu_times};

    #[test]
    fn cpu_use_is_measured_between_two_readings() {
        let a = cpu_times("cpu  100 0 50 800 50 0 0 0 0 0\ncpu0 1 2 3 4\n").unwrap();
        let b = cpu_times("cpu  300 0 150 1400 150 0 0 0 0 0\n").unwrap();
        // 300 of 1000 ticks were busy; iowait is idle time.
        assert_eq!(cpu_pct_between(a, b), 30.0);
        assert_eq!(cpu_pct_between(b, b), 0.0);
        assert!(cpu_times("intr 1 2").is_none());
    }
}
