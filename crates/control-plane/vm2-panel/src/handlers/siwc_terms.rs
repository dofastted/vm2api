//! SIWC risk terms and the server-side consent gate.

use crate::auth::{AuthContext, AuthKind};
use crate::body::read_json_body;
use crate::jscompat_local::iso_from_ms;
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
    ]
}

pub(crate) fn is_siwc_request(body: &Value) -> bool {
    ["flavor", "type"]
        .iter()
        .find_map(|key| body.get(*key).and_then(Value::as_str))
        .is_some_and(|flavor| flavor.trim().eq_ignore_ascii_case("siwc"))
}

/// Check the current panel principal before generating the SIWC authorization URL.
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
    record.accepted_version.is_some()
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
                "title": "这是什么与当前状态",
                "text": "Sign in with ChatGPT 用于把你的 ChatGPT 账号连接到本系统。本系统不是 OpenAI 官方产品，也不代表 OpenAI 背书。功能开启后，SIWC 槽可加入 OpenAI 分组号池，由多个用户共用并处理请求。同意本条款不代表功能已经开启。官方条款第 1 节要求 Authentication Token 只能持久保存在你本人控制的本地环境，不得保存在远程或托管环境。当前 vm2api 会把 SIWC 凭据保存在服务端槽位文件中，因此这一现状与官方本地保存要求存在冲突。"
            },
            {
                "title": "第 3.1 节的明确禁止",
                "text": "官方条款第 3.1 节明确禁止本系统启用或鼓励以下行为：创建多个账号、拆分套餐用量、轮换账号或绕过用量限制；把套餐用量或 Authentication Token 放入号池、转让、转售、赠送或共享；用一个用户的订阅处理另一个用户的请求；向其他工具或无关请求提供通用 API；为使用该套餐额度向用户收费，或要求用户升级到付费版应用。"
            },
            {
                "title": "只能服务本人和已连接应用",
                "text": "请求只能来自认证用户本人控制的本地运行环境，或来自认证用户本人控制的远程运行环境。请求只能用于认证用户本人的活动，或用于认证用户明确授权的自动化。后台运行前必须取得该用户的明确同意，其他用户的活动不得触发请求。SIWC 只能服务已连接的本系统，不能作为供其他工具或无关请求调用的通用接口。"
            },
            {
                "title": "保存、撤回与官方执行",
                "text": "当前系统会保存 SIWC 授权凭据和必要的授权元数据。授权凭据保存在服务端对应槽位的受保护凭据文件中，面板记录只保存必要的非令牌元数据，用于识别账号和刷新凭据。你可以使用总开关停用 SIWC，停用单个槽位的调度，或在面板清除凭据，也可以在 ChatGPT 侧撤销授权来使凭据失效。按照官方条款第 7 节，OpenAI 可能因违反条款，或出于安全、保障或滥用风险，暂停或停用本应用的 SIWC 访问。账号或应用访问也可能受到限制，是否退款取决于适用条款，系统不承诺退款。"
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
    state
        .settings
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
    let now = iso_from_ms(state.now());
    let record = ConsentRecord {
        accepted_version: Some(CURRENT_VERSION.to_owned()),
        accepted_at: Some(now.clone()),
        accepted_by: Some(actor_name(&auth)),
        withdrawn_at: None,
        withdrawn_by: None,
    };
    if state
        .settings
        .set(&settings_key(&auth), &record_value(&record), &now)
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
        record_value, settings_key, terms_document,
    };
    use crate::auth::AuthContext;
    use crate::config::{Env, PanelConfig};
    use crate::handlers::RequestMeta;
    use crate::handlers::slots::{ListInputs, SlotDataSource, SlotsService};
    use crate::node_headers::NodeHeaders;
    use crate::state::{PanelState, PanelStateBuilder};
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers, SettingsStore, StoreError};
    use async_trait::async_trait;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::{get, post};
    use http::{Method, Request, StatusCode};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use tower::ServiceExt as _;
    use vm2_slot::jscompat_local::json::JsValue;
    use vm2_slot::json_bridge::from_serde;

    struct EmptySlotData;

    #[async_trait]
    impl SlotDataSource for EmptySlotData {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }

        async fn inputs(&self, _: &[Value], _: bool) -> ListInputs {
            ListInputs::default()
        }
    }

    struct FailingSettings;

    #[async_trait]
    impl SettingsStore for FailingSettings {
        async fn get(&self, _: &str) -> Result<Option<Value>, StoreError> {
            Err(StoreError::Unavailable("terms test outage".to_owned()))
        }

        async fn set(&self, _: &str, _: &Value, _: &str) -> Result<(), StoreError> {
            Err(StoreError::Unavailable("terms test outage".to_owned()))
        }

        async fn remove(&self, _: &str) -> Result<(), StoreError> {
            Err(StoreError::Unavailable("terms test outage".to_owned()))
        }
    }

    fn state_with(
        settings: Arc<dyn SettingsStore>,
        slots: Option<Arc<SlotsService>>,
    ) -> PanelState {
        let builder = PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([("VM2API_ADMIN_USER", "admin")])),
            settings,
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        );
        match slots {
            Some(slots) => builder.slots(slots).build(),
            None => builder.build(),
        }
    }

    fn test_router(state: PanelState) -> Router {
        Router::new()
            .route("/api/panel/siwc/terms", get(super::get_terms))
            .route("/api/panel/siwc/terms/accept", post(super::accept_terms))
            .route(
                "/api/panel/vms/{id}/oauth/generate-auth-url",
                post(crate::handlers::slots::credw::authlink::generate_auth_url),
            )
            .route(
                "/api/panel/vms/{id}/oauth/exchange-code",
                post(crate::handlers::slots::credw::authlink::exchange_code),
            )
            .route(
                "/api/panel/vms/{id}/schedulable",
                post(crate::handlers::slots::sched::schedulable),
            )
            .route(
                "/api/panel/vms/{id}/siwc/enabled",
                post(crate::handlers::slots::sched::siwc_enabled),
            )
            .route(
                "/api/panel/vms/{id}",
                axum::routing::patch(crate::handlers::slots::patch::patch_vm),
            )
            .with_state(state)
    }

    fn lifecycle_root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "siwc-terms-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("vms")).expect("create test vms directory");
        root
    }

    fn write_vm(lifecycle: &vm2_slot::lifecycle::SlotLifecycle, id: &str, vm: Value) {
        let vm = match from_serde(&vm) {
            JsValue::Object(vm) => vm,
            _ => panic!("test vm must be an object"),
        };
        lifecycle.deps.store.write(id, &vm).expect("write test vm");
    }

    fn route_cases() -> [(Method, &'static str, Value); 4] {
        [
            (
                Method::POST,
                "/api/panel/vms/vm-siwc/oauth/generate-auth-url",
                json!({"flavor":"siwc"}),
            ),
            (
                Method::POST,
                "/api/panel/vms/vm-siwc/oauth/exchange-code",
                json!({"flavor":"siwc","code":"callback-code","callback":"http://127.0.0.1:1455/auth/callback?code=x&state=y"}),
            ),
            (
                Method::POST,
                "/api/panel/vms/vm-siwc/schedulable",
                json!({"schedulable":true}),
            ),
            (
                Method::PATCH,
                "/api/panel/vms/vm-siwc",
                json!({"schedulable":true}),
            ),
        ]
    }

    async fn call(
        router: &Router,
        method: Method,
        path: &str,
        body: Value,
        auth: &AuthContext,
    ) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("build test request");
        request.extensions_mut().insert(auth.clone());
        request.extensions_mut().insert(RequestMeta {
            method: method.to_string(),
            raw_url: path.to_owned(),
            path: path.to_owned(),
            search: String::new(),
            headers: NodeHeaders::default(),
            remote_addr: None,
            encrypted: false,
        });
        let response = router
            .clone()
            .oneshot(request)
            .await
            .expect("route response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("read route response")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).expect("JSON route response");
        (status, body)
    }

    fn assert_terms_required(status: StatusCode, body: &Value) {
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "siwc_terms_required");
    }

    fn assert_not_terms_required(status: StatusCode, body: &Value) {
        assert!(
            !(status == StatusCode::FORBIDDEN && body["error"]["code"] == "siwc_terms_required")
        );
    }

    fn siwc_slots(root: &std::path::Path) -> Arc<SlotsService> {
        let lifecycle =
            crate::handlers::slots::credw::refresh::admin_refresh_tests::test_lifecycle(root);
        write_vm(
            &lifecycle,
            "vm-siwc",
            json!({
                "id":"vm-siwc",
                "platform":"openai",
                "status":"running",
                "schedulable":false,
                "codex":{"siwc":{"subject":"test-subject"}}
            }),
        );
        write_vm(
            &lifecycle,
            "vm-codex",
            json!({
                "id":"vm-codex",
                "platform":"openai",
                "status":"running",
                "schedulable":false,
                "codex":{"account_id":"ordinary-codex"}
            }),
        );
        Arc::new(
            SlotsService::new(Arc::new(EmptySlotData), Arc::new(|| 0)).with_lifecycle(lifecycle),
        )
    }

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
        let sections = terms_document()["sections"].clone();
        let text = serde_json::to_string(&sections).expect("serialize terms sections");
        for phrase in [
            "轮换账号或绕过用量限制",
            "把套餐用量或 Authentication Token 放入号池、转让、转售、赠送或共享",
            "用一个用户的订阅处理另一个用户的请求",
            "向其他工具或无关请求提供通用 API",
            "为使用该套餐额度向用户收费",
            "只能持久保存在你本人控制的本地环境",
            "功能开启后，SIWC 槽可加入 OpenAI 分组号池",
            "第 7 节",
        ] {
            assert!(text.contains(phrase), "terms must contain {phrase}");
        }
    }

    #[test]
    fn any_recorded_consent_remains_usable() {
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
        assert!(is_usable(&withdrawn));
    }

    #[test]
    fn old_versions_remain_usable_after_the_one_time_confirmation() {
        let old = ConsentRecord {
            accepted_version: Some("2026-12-29".to_owned()),
            ..ConsentRecord::default()
        };
        assert!(is_usable(&old));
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

    #[tokio::test]
    async fn only_generation_requires_terms_once() {
        let root = lifecycle_root("gate");
        let settings = Arc::new(MemorySettings::new());
        let state = state_with(settings.clone(), Some(siwc_slots(&root)));
        let router = test_router(state);
        let auth = AuthContext::master();

        let records = [
            ("unconsented", None),
            (
                "historically_withdrawn",
                Some(ConsentRecord {
                    accepted_version: Some(CURRENT_VERSION.to_owned()),
                    accepted_at: Some("2026-12-30T00:00:00.000Z".to_owned()),
                    accepted_by: Some("master".to_owned()),
                    withdrawn_at: Some("2026-12-30T00:01:00.000Z".to_owned()),
                    withdrawn_by: Some("master".to_owned()),
                }),
            ),
            (
                "old-version",
                Some(ConsentRecord {
                    accepted_version: Some("2026-12-29".to_owned()),
                    accepted_at: Some("2026-12-29T00:00:00.000Z".to_owned()),
                    accepted_by: Some("master".to_owned()),
                    ..ConsentRecord::default()
                }),
            ),
        ];
        for (label, record) in records {
            let mut rows = BTreeMap::new();
            if let Some(record) = record {
                rows.insert(
                    settings_key(&auth),
                    serde_json::to_string(&record_value(&record)).expect("serialize record"),
                );
            }
            settings.replace_all(rows);
            let (status, body) = call(
                &router,
                Method::POST,
                "/api/panel/vms/vm-siwc/oauth/generate-auth-url",
                json!({"flavor":"siwc"}),
                &auth,
            )
            .await;
            if label == "unconsented" {
                assert_terms_required(status, &body);
            } else {
                assert_not_terms_required(status, &body);
            }

            for (method, path, body) in route_cases().into_iter().skip(1) {
                let (status, body) = call(&router, method, path, body, &auth).await;
                assert_not_terms_required(status, &body);
            }
        }

        let (status, body) = call(
            &router,
            Method::POST,
            "/api/panel/siwc/terms/accept",
            json!({"version":CURRENT_VERSION,"confirmation":CONFIRMATION}),
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["data"]["usable"], true);
        for (method, path, body) in route_cases() {
            let (status, body) = call(&router, method, path, body, &auth).await;
            assert_not_terms_required(status, &body);
        }
        std::fs::remove_dir_all(root).expect("remove test directory");
    }

    #[tokio::test]
    async fn ordinary_codex_routes_do_not_use_siwc_gate() {
        let root = lifecycle_root("codex");
        let state = state_with(Arc::new(MemorySettings::new()), Some(siwc_slots(&root)));
        let router = test_router(state);
        let auth = AuthContext::master();
        for (path, body) in [
            (
                "/api/panel/vms/vm-codex/oauth/generate-auth-url",
                json!({"flavor":"codex"}),
            ),
            (
                "/api/panel/vms/vm-codex/oauth/exchange-code",
                json!({"flavor":"codex","code":"callback-code"}),
            ),
        ] {
            let (status, body) = call(&router, Method::POST, path, body, &auth).await;
            assert_not_terms_required(status, &body);
        }
        std::fs::remove_dir_all(root).expect("remove test directory");
    }

    #[tokio::test]
    async fn terms_routes_return_storage_unavailable() {
        let state = state_with(Arc::new(FailingSettings), None);
        let router = test_router(state);
        let auth = AuthContext::master();
        for (method, path, body) in [
            (Method::GET, "/api/panel/siwc/terms", json!({})),
            (
                Method::POST,
                "/api/panel/vms/vm-siwc/oauth/generate-auth-url",
                json!({"flavor":"siwc"}),
            ),
        ] {
            let (status, body) = call(&router, method, path, body, &auth).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(body["error"]["code"], "siwc_terms_storage_unavailable");
        }
    }

    #[tokio::test]
    async fn admin_can_toggle_one_siwc_slot_without_touching_the_batch_import_route() {
        let root = lifecycle_root("toggle");
        let state = state_with(Arc::new(MemorySettings::new()), Some(siwc_slots(&root)));
        let router = test_router(state.clone());
        let auth = AuthContext::master();

        let (status, body) = call(
            &router,
            Method::POST,
            "/api/panel/vms/vm-siwc/siwc/enabled",
            json!({"enabled": true}),
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["enabled"], true);

        let (status, body) = call(
            &router,
            Method::POST,
            "/api/panel/vms/vm-siwc/siwc/enabled",
            json!({"enabled": false}),
            &auth,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["enabled"], false);

        let records = state
            .slots
            .as_ref()
            .expect("test slots")
            .lifecycle
            .as_ref()
            .expect("test lifecycle")
            .deps
            .store
            .read("vm-siwc")
            .expect("read slot")
            .expect("slot exists");
        let stored = vm2_slot::json_bridge::to_serde(&JsValue::Object(records));
        assert_eq!(stored.pointer("/codex/siwc/enabled"), Some(&json!(false)));
        std::fs::remove_dir_all(root).expect("remove test directory");
    }
}
