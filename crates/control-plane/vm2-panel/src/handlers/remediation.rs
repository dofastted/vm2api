//! Remediation recovery endpoint (`POST /api/panel/remediation/recover`, also delegated from
//! `POST /api/integration/v1/remediation/recover`).

use crate::auth::AuthContext;
use crate::response::{json, make_error_body};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Extension, State};
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use http_body_util::BodyExt;
use serde::Deserialize;
use serde_json::{Value, json as json_val};

const MAX_RECOVER_BODY: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
pub struct RemediationRecoverRequest {
    pub platform: String,
    pub node_id: String,
    #[serde(default)]
    pub trigger_recheck: bool,
    #[serde(default)]
    pub force_unban: Option<bool>,
}

/// Host-provided hook that performs full account/environment recovery (resolving remediation
/// records, clearing `scheduler_credential_health_states`, notifying `SchedulerEngine`,
/// re-enabling the account/env, and enqueuing `account.recovered` into `afo_sync_outbox`).
#[async_trait]
pub trait RemediationRecoveryHook: Send + Sync {
    async fn recover(
        &self,
        platform: &str,
        node_id: &str,
        trigger_recheck: bool,
        force_unban: bool,
    ) -> Result<Value, (StatusCode, &'static str, String)>;
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(
        Method::Post,
        "/api/panel/remediation/recover",
        post(recover_handler),
    )]
}

pub fn is_supported_remediation_platform(platform: &str) -> bool {
    matches!(
        platform,
        "claude"
            | "anthropic"
            | "gemini"
            | "google"
            | "openai"
            | "codex"
            | "codex_vm"
            | "gpt"
            | "chatgpt"
    )
}

async fn recover_handler(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    if auth.identity().role != crate::acl::PanelRole::Admin {
        return json(
            StatusCode::FORBIDDEN,
            &make_error_body(
                "permission_error",
                "forbidden",
                "Admin or integration token required for remediation recovery",
            ),
        );
    }
    let Some(hook) = state.remediation_recovery.as_ref() else {
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &make_error_body(
                "service_unavailable",
                "remediation_unavailable",
                "Remediation recovery service is not wired",
            ),
        );
    };
    let bytes = match body.collect().await {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return json(
                StatusCode::BAD_REQUEST,
                &make_error_body(
                    "invalid_request_error",
                    "invalid_body",
                    "Failed to read body",
                ),
            );
        }
    };
    if bytes.len() > MAX_RECOVER_BODY {
        return json(
            StatusCode::PAYLOAD_TOO_LARGE,
            &make_error_body("invalid_request_error", "body_too_large", "Body too large"),
        );
    }
    let req: RemediationRecoverRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return json(
                StatusCode::BAD_REQUEST,
                &make_error_body(
                    "invalid_request_error",
                    "invalid_json",
                    &format!("Invalid recovery payload: {e}"),
                ),
            );
        }
    };
    let platform = req.platform.trim().to_ascii_lowercase();
    let node_id = req.node_id.trim();
    if !is_supported_remediation_platform(&platform) {
        return json(
            StatusCode::BAD_REQUEST,
            &make_error_body(
                "invalid_request_error",
                "invalid_platform",
                "platform must be 'claude', 'gemini', or 'openai'/'codex'",
            ),
        );
    }
    if node_id.is_empty() || node_id.len() > 128 {
        return json(
            StatusCode::BAD_REQUEST,
            &make_error_body(
                "invalid_request_error",
                "invalid_node_id",
                "node_id is required",
            ),
        );
    }
    match hook
        .recover(
            &platform,
            node_id,
            req.trigger_recheck,
            req.force_unban.unwrap_or(false),
        )
        .await
    {
        Ok(data) => json(StatusCode::OK, &json_val!({ "ok": true, "data": data })),
        Err((status, code, msg)) => json(status, &make_error_body("remediation_error", code, &msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::is_supported_remediation_platform;

    #[test]
    fn accepts_claude_gemini_and_codex_platforms() {
        for p in [
            "claude",
            "anthropic",
            "gemini",
            "google",
            "openai",
            "codex",
            "codex_vm",
            "gpt",
            "chatgpt",
        ] {
            assert!(
                is_supported_remediation_platform(p),
                "expected {p} to be supported"
            );
        }
        assert!(!is_supported_remediation_platform(""));
        assert!(!is_supported_remediation_platform("unknown"));
    }
}
