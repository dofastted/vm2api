//! Errors thrown inside a Gemini panel handler and the catch block that turns them into the
//! panel answer (routes.mjs:6907-6973), plus `respondUsageProbeFailure` (routes.mjs:3891-3915).

use crate::answer::{PanelAnswer, fail, fail_code, fail_with};
use crate::gemini_host::GeminiError;
use crate::gemini_host::host_tables::{AUTH_STAGE_MESSAGES, host_error, is_auth_stage_code};
use serde_json::{Map, Value};

pub const FAILURE: &str = "gemini_host_unavailable";
pub const PROTOCOL_ERROR: &str = "gemini_host_protocol_error";
pub const FAILURE_MESSAGE: &str = "未检测到可用的 Gemini 宿主机服务";

/// A thrown Node error as the panel catch block reads it: the host client's property bag plus
/// the two fields only the CRAG subscription layer sets (`recovery`, `authorityRequestId`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelError {
    pub inner: GeminiError,
    pub recovery: Option<String>,
    pub authority_request_id: Option<String>,
}

impl From<GeminiError> for PanelError {
    fn from(inner: GeminiError) -> Self {
        Self {
            inner,
            ..Self::default()
        }
    }
}

impl PanelError {
    /// `hostError(code, status)`.
    pub fn host(code: &str, status: u16) -> Self {
        GeminiError::coded(code, status).into()
    }

    /// `hostError(PROTOCOL_ERROR)` (status 503).
    pub fn protocol() -> Self {
        Self::host(PROTOCOL_ERROR, 503)
    }

    pub fn code(&self) -> &str {
        &self.inner.code
    }

    pub fn status(&self) -> Option<u16> {
        self.inner.status
    }

    /// `Object.hasOwn(HOST_ERRORS, error?.code) ? error.code : FAILURE`.
    pub fn host_code(&self) -> &str {
        if host_error(&self.inner.code).is_some() {
            &self.inner.code
        } else {
            FAILURE
        }
    }
}

impl std::fmt::Display for PanelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.fmt(f)
    }
}

impl std::error::Error for PanelError {}

/// `AUTH_STAGE_MESSAGES[stage]`.
pub fn auth_stage_message(stage: &str) -> Option<&'static str> {
    AUTH_STAGE_MESSAGES
        .iter()
        .find(|(s, _)| *s == stage)
        .map(|(_, m)| *m)
}

/// The stage a host error keeps (`AUTH_STAGE_CODES.has(code) && AUTH_STAGE_MESSAGES[stage]`).
fn kept_stage<'a>(code: &str, stage: Option<&'a str>) -> Option<&'a str> {
    let stage = stage?;
    (is_auth_stage_code(code) && auth_stage_message(stage).is_some()).then_some(stage)
}

/// Host message, replaced by the stage message for the two authorization codes.
fn resolved_message(code: &str, message: &'static str, stage: Option<&str>) -> &'static str {
    match stage {
        Some(stage)
            if code == "gemini_authorization_unavailable"
                || code == "gemini_egress_setup_failed" =>
        {
            auth_stage_message(stage).unwrap_or(message)
        }
        _ => message,
    }
}

/// The generic part of the panel catch block (everything but the inventory fallback).
pub fn catch_answer(error: &PanelError) -> PanelAnswer {
    let code = error.inner.code.as_str();
    if let Some((status, message)) = host_error(code) {
        let stage = kept_stage(code, error.inner.stage.as_deref());
        let message = resolved_message(code, message, stage);
        let mut details = Map::new();
        if let Some(r) = error.recovery.as_deref()
            && matches!(r, "not_activated" | "host_id_collision" | "failed")
        {
            details.insert("recovery".into(), Value::from(r));
        }
        if let Some(id) = error.authority_request_id.as_deref()
            && !id.is_empty()
        {
            details.insert("authority_request_id".into(), Value::from(id));
        }
        let mut extra = Map::new();
        if let Some(stage) = stage {
            extra.insert("stage".into(), Value::from(stage));
        }
        if !details.is_empty() {
            extra.insert("details".into(), Value::Object(details));
        }
        return fail_with(status, code, message, (!extra.is_empty()).then_some(extra));
    }
    match code {
        "computer_binary_missing" => {
            return host_fail("gemini_computer_unavailable");
        }
        "computer_create_failed" => {
            return host_fail("gemini_computer_create_failed");
        }
        "gemini_proxy_unavailable" => {
            return fail(409, code, "需要绑定可用的 SOCKS5 / HTTP 代理");
        }
        "gemini_proxy_pool_busy" => {
            return fail(503, code, "代理池正忙，请稍后自动重试");
        }
        "gemini_environment_not_found" => return fail(404, code, "Gemini 环境不存在"),
        "gemini_environment_conflict" => {
            return fail(409, code, "Gemini 环境状态已变化，请刷新后重试");
        }
        _ => {}
    }
    match error.inner.status {
        Some(413) => fail_code(413, "request_too_large"),
        Some(400) => fail_code(400, "invalid_json"),
        _ => fail(503, FAILURE, FAILURE_MESSAGE),
    }
}

/// `fail(status, code, message)` with the `HOST_ERRORS` row of `code`.
pub fn host_fail(code: &str) -> PanelAnswer {
    match host_error(code) {
        Some((status, message)) => fail(status, code, message),
        None => fail(503, FAILURE, FAILURE_MESSAGE),
    }
}

/// `respondUsageProbeFailure(fail, outcome)`: `code` = `outcome.error`, `stage` = `outcome.stage`.
pub fn usage_probe_failure(code: Option<&str>, stage: Option<&str>) -> PanelAnswer {
    let code = code
        .filter(|c| !c.is_empty())
        .unwrap_or("gemini_usage_probe_failed");
    match code {
        "gemini_proxy_unavailable" => return fail(409, code, "需要绑定可用的 SOCKS5 / HTTP 代理"),
        "gemini_environment_not_found" => return fail(404, code, "Gemini 环境不存在"),
        "gemini_environment_conflict" => {
            return fail(409, code, "Gemini 环境状态已变化，请刷新后重试");
        }
        "gemini_oauth_required" => {
            let message = host_error(code).map_or("需要重新授权 Gemini 账号", |(_, m)| m);
            return fail(401, code, message);
        }
        _ => {}
    }
    if let Some((status, message)) = host_error(code) {
        let stage = kept_stage(code, stage);
        let message = resolved_message(code, message, stage);
        let extra = stage.map(|s| {
            let mut m = Map::new();
            m.insert("stage".into(), Value::from(s));
            m
        });
        return fail_with(status, code, message, extra);
    }
    fail(502, "gemini_usage_probe_failed", "Gemini 额度探测失败")
}
