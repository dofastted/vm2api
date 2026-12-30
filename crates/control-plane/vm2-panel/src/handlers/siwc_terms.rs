//! SIWC risk terms and the server-side consent gate.

use crate::auth::{AuthContext, AuthKind};
use crate::body::read_json_body;
use crate::response::{fail_body, json};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post};
use hex::encode as hex_encode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const CURRENT_VERSION: &str = "2026-12-30";
pub const CONFIRMATION: &str = "我已了解上述风险，并自行决定使用。";
const SETTINGS_PREFIX: &str = "siwc_terms.acceptance.";
const TERMS_REQUIRED_MESSAGE: &str = "请先阅读并同意 SIWC 用户风险条款";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConsentRecord {
    accepted_version: Option<String>,
    accepted_at: Option<String>,
    accepted_by: Option<String>,
    withdrawn_at: Option<String>,
    withdrawn_by: Option<String>,
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/siwc/terms", get(get_terms)),
        (
            Method::Post,
            "/api/panel/siwc/terms/accept",
            post(accept_terms),
        ),
        (
            Method::Post,
            "/api/panel/siwc/terms/withdraw",
            post(withdraw_terms),
        ),
    ]
}

pub(crate) fn is_siwc_request(body: &Value) -> bool {
    ["flavor", "type"]
        .iter()
        .find_map(|key| body.get(*key).and_then(Value::as_str))
        .is_some_and(|flavor| flavor.trim().eq_ignore_ascii_case("siwc"))
}

/// Check the current panel principal before any SIWC onboarding or admission work starts.
pub(crate) async fn require_current_terms(
    state: &PanelState,
    auth: &AuthContext,
) -> Result<(), Response> {
    let record = load_record(state, auth).await?;
    if is_usable(&record) {
        return Ok(());
    }
    Err(json(
        http::StatusCode::FORBIDDEN,
        &fail_body("siwc_terms_required", TERMS_REQUIRED_MESSAGE),
    ))
}

fn principal_key(auth: &AuthContext) -> String {
    if auth.is_master_kind() {
        return match auth.kind {
            AuthKind::Master => "master_key".to_owned(),
            AuthKind::Integration => "integration_key".to_owned(),
            _ => "operator".to_owned(),
        };
    }
    if let Some(id) = auth.user_id.as_deref().filter(|id| !id.trim().is_empty()) {
        return format!("user_id:{id}");
    }
    auth.user
        .as_deref()
        .filter(|user| !user.trim().is_empty())
        .map_or_else(|| "operator".to_owned(), |user| format!("user:{user}"))
}

fn actor_name(auth: &AuthContext) -> String {
    match auth.kind {
        AuthKind::Master => "master".to_owned(),
        AuthKind::Integration => "integration".to_owned(),
        AuthKind::Session | AuthKind::Managed => auth
            .user
            .as_deref()
            .filter(|user| !user.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| auth.identity().role.as_str().to_owned()),
    }
}

fn settings_key(auth: &AuthContext) -> String {
    let digest = Sha256::digest(principal_key(auth).as_bytes());
    format!("{SETTINGS_PREFIX}{}", hex_encode(digest))
}

fn record_from_value(value: Option<Value>) -> ConsentRecord {
    let Some(Value::Object(value)) = value else {
        return ConsentRecord::default();
    };
    let string = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    ConsentRecord {
        accepted_version: string("accepted_version"),
        accepted_at: string("accepted_at"),
        accepted_by: string("accepted_by"),
        withdrawn_at: string("withdrawn_at"),
        withdrawn_by: string("withdrawn_by"),
    }
}

fn record_value(record: &ConsentRecord) -> Value {
    json!({
        "accepted_version": record.accepted_version,
        "accepted_at": record.accepted_at,
        "accepted_by": record.accepted_by,
        "withdrawn_at": record.withdrawn_at,
        "withdrawn_by": record.withdrawn_by,
    })
}

pub(crate) fn is_usable(record: &ConsentRecord) -> bool {
    record.accepted_version.as_deref() == Some(CURRENT_VERSION) && record.withdrawn_at.is_none()
}

pub(crate) fn terms_document() -> Value {
    json!({
        "product": "siwc",
        "version": CURRENT_VERSION,
        "title": "使用 Sign in with ChatGPT 前的风险提示",
        "official_terms_url": "https://openai.com/policies/sign-in-with-chatgpt-terms/",
        "lawyer_reviewed": false,
        "sections": [
            {
                "title": "这是什么",
                "text": "Sign in with ChatGPT 会授权本系统使用你的 ChatGPT 账号套餐额度。此功能不是 OpenAI 官方产品，也不代表 OpenAI 背书。"
            },
            {
                "title": "你需要知道的风险",
                "text": "账号池化、多账号轮换或替他人使用账号，可能违反 OpenAI 条款。你的账号可能被限制、暂停或封禁，套餐费用也可能无法退款。"
            },
            {
                "title": "你的责任",
                "text": "请只使用你自己的账号或已获授权的账号。替他人操作前，请先向对方说明上述风险。"
            },
            {
                "title": "保存、撤回与删除",
                "text": "系统会保存 SIWC 授权凭据和必要的授权元数据。授权凭据保存在服务端对应槽位的受保护凭据文件中，面板记录只保存必要的非令牌元数据，用于识别账号和刷新凭据。你可以在面板清除凭据，或在 ChatGPT 侧撤销授权来删除或使凭据失效。撤回本条款同意会停止新的 SIWC 上号、回调提交和调度准入，但不会删除已有凭据，已有凭据的续期和现有保活任务会继续运行。"
            }
        ],
        "confirmation": CONFIRMATION,
    })
}

fn response_data(record: &ConsentRecord) -> Value {
    json!({
        "enabled": true,
        "terms": terms_document(),
        "consent": {
            "accepted": is_usable(record),
            "accepted_version": record.accepted_version,
            "accepted_at": record.accepted_at,
            "accepted_by": record.accepted_by,
            "withdrawn_at": record.withdrawn_at,
        },
        "usable": is_usable(record),
    })
}

async fn load_record(state: &PanelState, auth: &AuthContext) -> Result<ConsentRecord, Response> {
    let Some(data) = state.data.as_ref() else {
        return Err(storage_unavailable());
    };
    data.store
        .settings()
        .get(&settings_key(auth))
        .await
        .map(record_from_value)
        .map_err(|_| storage_unavailable())
}

fn storage_unavailable() -> Response {
    json(
        http::StatusCode::SERVICE_UNAVAILABLE,
        &fail_body(
            "siwc_terms_storage_unavailable",
            "SIWC 用户风险条款存储暂时不可用",
        ),
    )
}

async fn get_terms(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    match load_record(&state, &auth).await {
        Ok(record) => json(
            http::StatusCode::OK,
            &json!({ "ok": true, "data": response_data(&record) }),
        ),
        Err(response) => response,
    }
}

async fn accept_terms(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let body = match read_json_body(body, 8 * 1024).await {
        Ok(body) => body,
        Err(error) => return error.into_response(),
    };
    if body.get("version").and_then(Value::as_str) != Some(CURRENT_VERSION) {
        return json(
            http::StatusCode::CONFLICT,
            &fail_body(
                "siwc_terms_version_mismatch",
                "提交的 SIWC 用户风险条款版本已过期，请重新读取条款",
            ),
        );
    }
    if body.get("confirmation").and_then(Value::as_str) != Some(CONFIRMATION) {
        return json(
            http::StatusCode::BAD_REQUEST,
            &fail_body(
                "siwc_terms_confirmation_required",
                "请先确认已了解 SIWC 用户风险条款中的风险",
            ),
        );
    }
    let Some(data) = state.data.as_ref() else {
        return storage_unavailable();
    };
    let now = data.store.now_iso();
    let record = ConsentRecord {
        accepted_version: Some(CURRENT_VERSION.to_owned()),
        accepted_at: Some(now),
        accepted_by: Some(actor_name(&auth)),
        withdrawn_at: None,
        withdrawn_by: None,
    };
    if data
        .store
        .settings()
        .set(&settings_key(&auth), &record_value(&record))
        .await
        .is_err()
    {
        return storage_unavailable();
    }
    json(
        http::StatusCode::OK,
        &json!({ "ok": true, "data": response_data(&record) }),
    )
}

async fn withdraw_terms(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(data) = state.data.as_ref() else {
        return storage_unavailable();
    };
    let previous = match data.store.settings().get(&settings_key(&auth)).await {
        Ok(value) => record_from_value(value),
        Err(_) => return storage_unavailable(),
    };
    let record = ConsentRecord {
        accepted_version: previous.accepted_version,
        accepted_at: previous.accepted_at,
        accepted_by: previous.accepted_by,
        withdrawn_at: Some(data.store.now_iso()),
        withdrawn_by: Some(actor_name(&auth)),
    };
    if data
        .store
        .settings()
        .set(&settings_key(&auth), &record_value(&record))
        .await
        .is_err()
    {
        return storage_unavailable();
    }
    json(
        http::StatusCode::OK,
        &json!({ "ok": true, "data": response_data(&record) }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        CONFIRMATION, CURRENT_VERSION, ConsentRecord, actor_name, is_siwc_request, is_usable,
        terms_document,
    };
    use crate::auth::AuthContext;
    use serde_json::json;

    #[test]
    fn current_version_and_confirmation_are_fixed() {
        assert_eq!(CURRENT_VERSION, "2026-12-30");
        assert_eq!(CONFIRMATION, "我已了解上述风险，并自行决定使用。");
        assert_eq!(terms_document()["version"], json!(CURRENT_VERSION));
        assert_eq!(terms_document()["lawyer_reviewed"], json!(false));
        assert_eq!(
            terms_document()["sections"].as_array().map(Vec::len),
            Some(4)
        );
    }

    #[test]
    fn consent_requires_current_version_and_no_withdrawal() {
        let active = ConsentRecord {
            accepted_version: Some(CURRENT_VERSION.to_owned()),
            withdrawn_at: None,
            ..ConsentRecord::default()
        };
        assert!(is_usable(&active));

        let withdrawn = ConsentRecord {
            withdrawn_at: Some("2026-12-31T00:00:00.000Z".to_owned()),
            ..active
        };
        assert!(!is_usable(&withdrawn));
    }

    #[test]
    fn old_versions_are_not_usable() {
        let old = ConsentRecord {
            accepted_version: Some("2026-12-29".to_owned()),
            ..ConsentRecord::default()
        };
        assert!(!is_usable(&old));
    }

    #[test]
    fn only_siwc_flavor_requests_use_the_terms_gate() {
        assert!(is_siwc_request(&json!({ "flavor": "SIWC" })));
        assert!(is_siwc_request(&json!({ "type": "siwc" })));
        assert!(!is_siwc_request(&json!({ "flavor": "codex" })));
        assert!(!is_siwc_request(&json!({ "flavor": "" })));
    }

    #[test]
    fn master_and_integration_acceptors_are_recorded_separately() {
        assert_eq!(actor_name(&AuthContext::master()), "master");
        assert_eq!(actor_name(&AuthContext::integration()), "integration");
    }
}
