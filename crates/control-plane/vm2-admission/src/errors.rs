//! Error bodies, byte-for-byte as Node's `makeError` builds them (core/errors.mjs:562):
//! `{"error":{"type","code","message"[,"param"][,"details"][,"request_id"]}}`.

use crate::blocked::BlockableClient;
use crate::patterns::UUID_ANY_CASE;
use crate::policy::ClaudeClientPolicy;
use serde_json::{Map, Value, json};

pub const PERMISSION_ERROR: &str = "permission_error";
pub const CLAUDE_CODE_ONLY: &str = "claude_code_only";
pub const CLIENT_BLOCKED: &str = "client_blocked";
pub const CLIENT_VERSION_OUTDATED: &str = "client_version_outdated";

pub const MESSAGE_OFFICIAL_ONLY: &str = "当前仅允许官方 Claude Code 或 Claude Desktop 客户端调用 Claude 模型。请使用 Claude 官方客户端。";
pub const MESSAGE_OFFICIAL_OR_OMP: &str = "当前仅允许 Claude Code、Claude Desktop 或 OMP 客户端调用 Claude 模型。请使用 Claude 官方客户端或 OMP。";

/// An error response: HTTP status + JSON body.
#[derive(Clone, Debug, PartialEq)]
pub struct ErrorResult {
    pub status: u16,
    pub body: Value,
}

impl ErrorResult {
    /// `body.error.message`.
    pub fn message(&self) -> &str {
        self.body
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// `body.error.code`.
    pub fn code(&self) -> &str {
        self.body
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("")
    }
}

/// The request id `claudeCodeOnlyError` puts in the body: the caller's id lower-cased when it is a UUID other
/// than the nil UUID, otherwise a fresh random v4 (Sub2 uses it for non-punitive handling).
pub fn claude_code_only_request_id(request_id: Option<&str>) -> String {
    match request_id {
        Some(id) if UUID_ANY_CASE.is_match(id) && id != "00000000-0000-0000-0000-000000000000" => {
            id.to_lowercase()
        }
        _ => uuid::Uuid::new_v4().to_string(),
    }
}

/// `claudeCodeOnlyError(routing, requestId)` (claude-code-only.mjs:377). The message names OMP only when the
/// effective policy allows it.
pub fn claude_code_only_error(policy: ClaudeClientPolicy, request_id: Option<&str>) -> ErrorResult {
    let message = if policy == ClaudeClientPolicy::ClaudeCodeOrOmp {
        MESSAGE_OFFICIAL_OR_OMP
    } else {
        MESSAGE_OFFICIAL_ONLY
    };
    let mut error = Map::new();
    error.insert("type".into(), PERMISSION_ERROR.into());
    error.insert("code".into(), CLAUDE_CODE_ONLY.into());
    error.insert("message".into(), message.into());
    error.insert(
        "request_id".into(),
        claude_code_only_request_id(request_id).into(),
    );
    ErrorResult {
        status: 403,
        body: json!({ "error": error }),
    }
}

/// `blockedClientError(client)` (blocked-clients.mjs:117).
pub fn blocked_client_error(client: &BlockableClient) -> ErrorResult {
    let mut error = Map::new();
    error.insert("type".into(), PERMISSION_ERROR.into());
    error.insert("code".into(), CLIENT_BLOCKED.into());
    error.insert(
        "message".into(),
        format!("当前不支持 {} 客户端调用 Claude 模型。", client.label).into(),
    );
    error.insert("details".into(), json!({ "client": client.id }));
    ErrorResult {
        status: 403,
        body: json!({ "error": error }),
    }
}
