//! Notification service: the live notify config (`routing.notify`), the panel's read routes over
//! PostgreSQL `notify_deliveries` / `notify_incident_state`, the channel dispatch, and the JEV
//! judge failure alert wired into it.
//!
//! Ports notify.mjs `createNotifyMonitor` status / efficiency / deliveries (:1990-2065, :2548),
//! `notifyChannelsReady` (:1147-1178), `dispatchNotify` (:1746), `isNotifyChannel` (:1742) and
//! server.mjs:1207 (`setJevFailureNotifier` → `dispatchNotify(routing.notify)` when enabled).
//!
//! The pool monitor loop (snapshots, event detection, reports) and the five channel senders
//! (SMTP, Telegram, WeCom, Feishu, DingTalk HTTP) are behind [`NotifyBackend`] (vm2d); without one
//! the routes that need it answer like Node with no monitor.

use crate::routing::config::{normalize_notify, public_notify};
use crate::routing::js::*;
use async_trait::async_trait;
use parking_lot::RwLock;
use regex::Regex;
use serde_json::{Value, json};
use std::sync::{Arc, LazyLock};
use vm2_store::Store;

/// One alert / message to send (`{ type, title, text }` / formatted message).
#[derive(Clone, Debug, PartialEq)]
pub struct NotifyMessage {
    pub kind: String,
    pub title: String,
    pub text: String,
}

/// What actually leaves the process (channel senders, monitor loop, reports).
#[async_trait]
pub trait NotifyBackend: Send + Sync {
    /// Send `message` on one channel with `cfg` (the normalized notify config with secrets).
    async fn send(&self, cfg: &Value, channel: &str, message: &NotifyMessage) -> Value;
    /// `sendNotifyTest(trial, channel, { baseUrl, snapshot })`.
    async fn send_test(&self, cfg: &Value, channel: &str) -> Result<Value, String>;
    /// `notifyMonitor.preview(type)`.
    async fn preview(&self, cfg: &Value, kind: &str) -> Result<Value, String>;
    /// `notifyMonitor.sendReport(type, { force: true })`.
    async fn send_report(&self, cfg: &Value, kind: &str) -> Result<Value, String>;
    /// `notifyMonitor.runOnce({ send: true, force: false, digest })` → `{ events, dispatched }`.
    async fn run_once(&self, cfg: &Value, digest: bool) -> Value;
    /// Monitor state for `GET /notify` (`snapshot`, `last_events`, `last_error`, `last_run_at`,
    /// `next_reports`); `None` = no monitor running.
    fn monitor_state(&self) -> Option<Value>;
    /// `setConfig` restarts the monitor timers / report crons.
    fn reconfigure(&self, _cfg: &Value) {}
}

static FEISHU: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://(?:open\.feishu\.cn|open\.larksuite\.com)/open-apis/bot/v2/hook/[A-Za-z0-9_-]{8,128}$")
        .expect("static regex")
});
static DINGTALK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^https://oapi\.dingtalk\.com/robot/send\?access_token=[A-Za-z0-9_-]{8,128}$")
        .expect("static regex")
});
static WECOM_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9-]{8,128}$").expect("static regex"));

pub const CHANNELS: [&str; 5] = ["email", "telegram", "wecom", "feishu", "dingtalk"];

/// notify.mjs:1349 `wecomWebhookUrl(value)`.
pub fn wecom_webhook_url(v: &str) -> String {
    let s_ = trim(v);
    if s_.is_empty() {
        return String::new();
    }
    if WECOM_KEY.is_match(s_) {
        return format!("https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key={s_}");
    }
    match url::Url::parse(s_) {
        Ok(u)
            if u.scheme() == "https"
                && u.query_pairs().any(|(k, v)| k == "key" && !v.is_empty()) =>
        {
            u.to_string()
        }
        _ => String::new(),
    }
}

/// notify.mjs:1173 `notifyChannelsReady(cfg)`.
pub fn channels_ready(cfg: &Value) -> Value {
    let c = Some(cfg);
    let on = |ch: &str| truthy(prop(prop(c, ch), "enabled"));
    let email = on("email")
        && truthy(prop(prop(c, "email"), "host"))
        && prop(prop(c, "email"), "to")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    let tg = prop(c, "telegram");
    let tg_top_token = truthy(prop(tg, "bot_token"));
    let tg_top_ready = tg_top_token && truthy(prop(tg, "chat_id"));
    let tg_routes_ready = prop(tg, "routes")
        .and_then(Value::as_object)
        .is_some_and(|routes| {
            ["ops_alert", "ops_summary", "supplier_notice"]
                .iter()
                .any(|rk| {
                    routes.get(*rk).and_then(Value::as_object).is_some_and(|r| {
                        let has_chat = truthy(r.get("chat_id"));
                        let has_token = truthy(r.get("bot_token")) || tg_top_token;
                        has_chat && has_token
                    })
                })
        });
    let telegram = on("telegram") && (tg_top_ready || tg_routes_ready);
    let wecom = on("wecom")
        && !wecom_webhook_url(&to_js_string_or_empty(prop(prop(c, "wecom"), "webhook"))).is_empty();
    let feishu =
        on("feishu") && FEISHU.is_match(&to_js_string_or_empty(prop(prop(c, "feishu"), "webhook")));
    let dingtalk = on("dingtalk")
        && DINGTALK.is_match(&to_js_string_or_empty(prop(prop(c, "dingtalk"), "webhook")));
    let any = email || telegram || wecom || feishu || dingtalk;
    json!({ "email": email, "telegram": telegram, "wecom": wecom, "feishu": feishu, "dingtalk": dingtalk, "any": any })
}

/// The live notify config + the backend.
pub struct NotifyService {
    pub store: Store,
    config: RwLock<Value>,
    pub backend: Option<Arc<dyn NotifyBackend>>,
}

impl NotifyService {
    pub fn new(store: Store, routing_notify: Option<&Value>) -> Self {
        Self {
            store,
            config: RwLock::new(normalize_notify(routing_notify)),
            backend: None,
        }
    }

    pub fn with_backend(mut self, b: Arc<dyn NotifyBackend>) -> Self {
        self.backend = Some(b);
        self
    }

    /// The normalized config (secrets included).
    pub fn config(&self) -> Value {
        self.config.read().clone()
    }

    /// `notifyMonitor.setConfig(next)`.
    pub fn set_config(&self, next: &Value) {
        let n = normalize_notify(Some(next));
        *self.config.write() = n.clone();
        if let Some(b) = &self.backend {
            b.reconfigure(&n);
        }
    }

    /// `getStatusAsync()` (with a backend) or Node's no-monitor fallback.
    pub async fn status(&self) -> vm2_store::Result<Value> {
        let cfg = self.config();
        let Some(state) = self.backend.as_ref().and_then(|b| b.monitor_state()) else {
            return Ok(json!({ "config": public_notify(Some(&cfg)), "snapshot": null }));
        };
        let summary = self.store.notify_audit().get_summary("24h", None).await?;
        let active = summary.get("active_incidents").cloned().unwrap_or(json!(0));
        let g = |k: &str| state.get(k).cloned().unwrap_or(Value::Null);
        Ok(json!({
            "config": public_notify(Some(&cfg)),
            "snapshot": g("snapshot"),
            "last_events": state.get("last_events").cloned().unwrap_or(json!([])),
            "last_error": g("last_error"),
            "last_run_at": g("last_run_at"),
            "channels": channels_ready(&cfg),
            "summary_24h": summary,
            "active_incidents": active,
            "next_reports": state.get("next_reports").cloned().unwrap_or(json!({ "daily": null, "weekly": null, "monthly": null })),
        }))
    }

    /// `dispatchNotify(cfg, message)` on every ready channel.
    pub async fn dispatch(&self, cfg: &Value, message: &NotifyMessage) -> Value {
        let ready = channels_ready(cfg);
        if !is_true(ready.get("any")) {
            return json!({ "ok": false, "error": "no_channel", "results": [] });
        }
        let Some(b) = &self.backend else {
            return json!({ "ok": false, "error": "no_channel", "results": [] });
        };
        let mut results = Vec::new();
        for ch in CHANNELS {
            if !is_true(ready.get(ch)) {
                continue;
            }
            results.push(b.send(cfg, ch, message).await);
        }
        let ok = results.iter().any(|r| is_true(r.get("ok")));
        json!({ "ok": ok, "results": results })
    }
}

/// server.mjs:1207: consecutive judge failures alert through the panel's notify channels
/// (`routing.notify.enabled ? dispatchNotify(routing.notify, message) : skipped`).
pub struct JevAlertNotifier {
    pub notify: Arc<NotifyService>,
    pub rt: tokio::runtime::Handle,
}

impl vm2_review::jev::alert::FailureNotifier for JevAlertNotifier {
    fn notify(&self, event: &vm2_review::jev::alert::AlertEvent) {
        let svc = self.notify.clone();
        let msg = NotifyMessage {
            kind: event.kind.to_owned(),
            title: event.title.to_owned(),
            text: event.text.clone(),
        };
        self.rt.spawn(async move {
            let cfg = svc.config();
            if !is_true(cfg.get("enabled")) {
                return;
            }
            let r = svc.dispatch(&cfg, &msg).await;
            if !is_true(r.get("ok")) {
                tracing::warn!(result = %r, "jev failure alert not delivered");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::channels_ready;
    use serde_json::json;

    #[test]
    fn channels_ready_accepts_routes_only_telegram_with_route_token() {
        let cfg = json!({
            "telegram": {
                "enabled": true,
                "bot_token": "",
                "chat_id": "",
                "routes": {
                    "ops_alert": { "chat_id": "-100123", "bot_token": "tok-ops" }
                }
            }
        });
        let ready = channels_ready(&cfg);
        assert_eq!(ready["telegram"], json!(true));
        assert_eq!(ready["any"], json!(true));
    }

    #[test]
    fn channels_ready_accepts_routes_only_telegram_inheriting_top_level_token() {
        let cfg = json!({
            "telegram": {
                "enabled": true,
                "bot_token": "tok-default",
                "chat_id": "",
                "routes": {
                    "supplier_notice": { "chat_id": "-100sup" }
                }
            }
        });
        let ready = channels_ready(&cfg);
        assert_eq!(ready["telegram"], json!(true));
        assert_eq!(ready["any"], json!(true));
    }

    #[test]
    fn channels_ready_rejects_routes_without_effective_token_or_chat_id() {
        let cfg = json!({
            "telegram": {
                "enabled": true,
                "bot_token": "",
                "chat_id": "",
                "routes": {
                    "ops_summary": { "chat_id": "-100sum" }
                }
            }
        });
        let ready = channels_ready(&cfg);
        assert_eq!(ready["telegram"], json!(false));
        assert_eq!(ready["any"], json!(false));
    }
}
