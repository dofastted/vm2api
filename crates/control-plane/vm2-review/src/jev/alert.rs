//! jev-failure-alert.mjs: N consecutive failed judge attempts (authoritative lane only; HTTP 401 /
//! 402 / 429 / 529 / 5xx, network error or timeout) raise one alert; a later success raises one
//! recovery note. Alerts go to a [`FailureNotifier`] (the panel's notify channels in vm2d); without
//! one they are logged.

use std::sync::Arc;

use parking_lot::Mutex;
use vm2_jscompat::time::iso_millis;

use super::usage::AttemptUsage;

pub const JEV_FAILURE_ALERT_THRESHOLD: u32 = 5;
pub const JEV_FAILURE_ALERT_COOLDOWN_MS: i64 = 30 * 60_000;

/// `{ type, title, text }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlertEvent {
    pub kind: &'static str,
    pub title: &'static str,
    pub text: String,
}

/// Receives alerts (fire-and-forget; errors are the notifier's business, like Node's `.catch`).
pub trait FailureNotifier: Send + Sync {
    fn notify(&self, event: &AlertEvent);
}

/// The last failure (`lastFailure`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LastFailure {
    /// `network` | `http`.
    pub kind: &'static str,
    pub status: Option<u16>,
    pub at: String,
}

/// `jevFailureWatchState()`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchState {
    pub consecutive: u32,
    pub alerting: bool,
    pub last_failure: Option<LastFailure>,
    pub alerted_at: i64,
}

/// The process-wide failure watch.
#[derive(Default)]
pub struct FailureWatch {
    state: Mutex<WatchState>,
    notifier: Mutex<Option<Arc<dyn FailureNotifier>>>,
}

fn failure_of(usage: &AttemptUsage) -> Option<(&'static str, Option<u16>)> {
    let status = usage.http_status.unwrap_or(0.0);
    let status = if status.is_nan() { 0.0 } else { status };
    if usage.outcome == "network_error" {
        return Some(("network", None));
    }
    if usage.outcome == "http_error"
        && ([401.0, 402.0, 429.0, 529.0].contains(&status) || status >= 500.0)
    {
        return Some(("http", Some(status as u16)));
    }
    None
}

impl FailureWatch {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `setJevFailureNotifier(fn)`.
    pub fn set_notifier(&self, notifier: Option<Arc<dyn FailureNotifier>>) {
        *self.notifier.lock() = notifier;
    }

    /// `resetJevFailureWatch()`.
    pub fn reset(&self) {
        *self.state.lock() = WatchState::default();
    }

    /// `jevFailureWatchState()`.
    pub fn state(&self) -> WatchState {
        self.state.lock().clone()
    }

    fn send(&self, event: &AlertEvent) {
        match self.notifier.lock().clone() {
            Some(n) => n.notify(event),
            None => tracing::warn!("[jev] {}: {}", event.title, event.text),
        }
    }

    /// `observeJevAttempt(usage, now)`: the alert raised, if any.
    pub fn observe(&self, usage: &AttemptUsage, now_ms: i64) -> Option<AlertEvent> {
        if usage.phase == "shadow" || usage.outcome == "aborted" {
            return None;
        }
        let event = {
            let mut st = self.state.lock();
            match failure_of(usage) {
                None => {
                    if usage.outcome != "success" {
                        return None;
                    }
                    let was = st.alerting;
                    let failed = st.consecutive;
                    st.consecutive = 0;
                    st.last_failure = None;
                    if !was {
                        return None;
                    }
                    st.alerting = false;
                    AlertEvent {
                        kind: "jev_judge_recovered",
                        title: "审核判官已恢复",
                        text: format!("审核判官恢复正常（此前连续失败 {failed} 次以上）。"),
                    }
                }
                Some((kind, status)) => {
                    st.consecutive += 1;
                    st.last_failure = Some(LastFailure {
                        kind,
                        status,
                        at: iso_millis(now_ms as f64).unwrap_or_default(),
                    });
                    if st.consecutive < JEV_FAILURE_ALERT_THRESHOLD {
                        return None;
                    }
                    if st.alerting && now_ms - st.alerted_at < JEV_FAILURE_ALERT_COOLDOWN_MS {
                        return None;
                    }
                    st.alerting = true;
                    st.alerted_at = now_ms;
                    let what = match (kind, status) {
                        ("network", _) => "网络异常或超时".to_string(),
                        (_, Some(402)) => "HTTP 402（余额或额度用完）".to_string(),
                        (_, Some(401)) => "HTTP 401（密钥失效）".to_string(),
                        (_, Some(429)) => "HTTP 429（限流）".to_string(),
                        (_, Some(s)) => format!("HTTP {s}"),
                        (_, None) => "HTTP 0".to_string(),
                    };
                    AlertEvent {
                        kind: "jev_judge_down",
                        title: "审核判官连续失败",
                        text: format!(
                            "审核判官已连续失败 {} 次，最近一次：{what}。fail_open 关闭时受审请求会回 529 policy_judge_busy，请检查判官密钥余额与网络。",
                            st.consecutive
                        ),
                    }
                }
            }
        };
        self.send(&event);
        Some(event)
    }
}
