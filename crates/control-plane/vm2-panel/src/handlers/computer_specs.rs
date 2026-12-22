//! `/specs` page: hand-filled computer specs and the shared computer database (Rust only; no
//! Node counterpart). Storage, validation, credential refusal and identifier stripping are
//! vm2-slot's [`vm2_slot::identity::custom_spec`]; this module maps HTTP to it.
//!
//! | route | who |
//! |---|---|
//! | `GET/POST /api/panel/computer-specs`, `PUT/DELETE /api/panel/computer-specs/:id` | admin, user, super |
//! | `GET /api/panel/computer-databases` (shared database summary, no profile content) | admin, user, super |
//! | `POST /api/panel/computer-databases` (import: `mode` = `append` (default) / `replace`) | admin, user, super |
//! | `POST /api/panel/computer-databases/validate` (dry run, nothing stored) | admin, user, super |
//! | `POST /api/panel/computer-databases/clear` (`kind` = `macos` / `pc` / `all`) | admin, user, super |
//! | `DELETE /api/panel/computer-databases/:id` (one template, `ce_…`) | admin, user, super |
//! | `GET /api/panel/computer-databases/template?kind=macos\|pc` | admin, user, super |
//!
//! There is one shared spec list and one shared database for the whole system: every signed-in
//! panel member reads and changes the same items (no per-account visibility). `updated_by` /
//! `created_by` keep who did it. Global routing defaults (`/api/panel/routing`) stay admin-only.

use crate::auth::AuthContext;
use crate::body::read_raw_body;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use http::StatusCode;
use serde_json::{Value, json};
use vm2_slot::identity::custom_spec::{
    ComputerSpecStore, Dropped, MAX_PAYLOAD_BYTES, SpecError, database_template,
};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/computer-specs", get(list_specs)),
        (Method::Post, "/api/panel/computer-specs", post(create_spec)),
        (
            Method::Put,
            "/api/panel/computer-specs/:id",
            put(update_spec),
        ),
        (
            Method::Delete,
            "/api/panel/computer-specs/:id",
            delete(delete_spec),
        ),
        (
            Method::Get,
            "/api/panel/computer-databases",
            get(database_summary),
        ),
        (
            Method::Post,
            "/api/panel/computer-databases",
            post(import_database),
        ),
        (
            Method::Post,
            "/api/panel/computer-databases/validate",
            post(validate_database),
        ),
        (
            Method::Post,
            "/api/panel/computer-databases/clear",
            post(clear_database),
        ),
        (
            Method::Delete,
            "/api/panel/computer-databases/:id",
            delete(delete_entry),
        ),
        (
            Method::Get,
            "/api/panel/computer-databases/template",
            get(template),
        ),
    ]
}

/// The store, when the slot services are wired (`None`: 503).
fn store(state: &PanelState) -> Result<std::sync::Arc<ComputerSpecStore>, Response> {
    state
        .slots
        .as_ref()
        .and_then(|s| s.computer_specs.clone())
        .ok_or_else(|| {
            err(&SpecError::new(
                503,
                "computer_specs_unavailable",
                "本机未启用自定义规格 / 共享真机数据库",
            ))
        })
}

/// Who did it (`updated_by` / `created_by`): the panel user id, else the user name.
fn actor(auth: &AuthContext) -> Option<String> {
    [auth.user_id.as_deref(), auth.user.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

fn err(e: &SpecError) -> Response {
    let mut error = json!({ "code": e.code, "message": e.message });
    if let Some(p) = &e.path {
        error["path"] = json!(p);
        // The web client keeps `details` (not unknown keys) on its ApiError.
        error["details"] = json!({ "path": p });
    }
    json(
        StatusCode::from_u16(e.status).unwrap_or(StatusCode::BAD_REQUEST),
        &json!({ "ok": false, "error": error }),
    )
}

fn ok(data: Value) -> Response {
    json(StatusCode::OK, &json!({ "ok": true, "data": data }))
}

fn now(state: &PanelState) -> String {
    vm2_slot::util::iso_from_ms(state.now())
}

/// The JSON body, capped at 2 MiB. Parse errors never echo the content.
async fn body_json(body: Body) -> Result<Value, Response> {
    let raw = match read_raw_body(body, MAX_PAYLOAD_BYTES).await {
        Ok(r) => r,
        Err(_) => {
            return Err(err(&SpecError::new(
                413,
                "payload_too_large",
                "请求体超过 2 MiB 上限",
            )));
        }
    };
    if raw.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice::<Value>(&raw).map_err(|_| {
        err(&SpecError::new(
            400,
            "invalid_json",
            "请求体不是合法的 JSON",
        ))
    })
}

fn stripped_json(d: &Dropped) -> Value {
    json!({ "stripped_fields": d.stripped, "ignored_fields": d.ignored })
}

macro_rules! try_resp {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(r) => return r,
        }
    };
}

// ------------------------------------------------------------------------------- specs

async fn list_specs(State(state): State<PanelState>) -> Response {
    let st = try_resp!(store(&state));
    match st.list_specs() {
        Ok(items) => ok(json!({ "items": items })),
        Err(e) => err(&e),
    }
}

async fn create_spec(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let st = try_resp!(store(&state));
    let body = try_resp!(body_json(body).await);
    match st.create_spec(actor(&auth).as_deref(), &body, &now(&state)) {
        Ok((doc, dropped)) => ok(json!({ "item": doc, "report": stripped_json(&dropped) })),
        Err(e) => err(&e),
    }
}

async fn update_spec(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let st = try_resp!(store(&state));
    let body = try_resp!(body_json(body).await);
    match st.update_spec(actor(&auth).as_deref(), &id, &body, &now(&state)) {
        Ok((doc, dropped)) => ok(json!({ "item": doc, "report": stripped_json(&dropped) })),
        Err(e) => err(&e),
    }
}

async fn delete_spec(State(state): State<PanelState>, Path(id): Path<String>) -> Response {
    let st = try_resp!(store(&state));
    match st.delete_spec(&id) {
        Ok(()) => ok(json!({ "deleted": id })),
        Err(e) => err(&e),
    }
}

// ----------------------------------------------------------------------- shared database

async fn database_summary(State(state): State<PanelState>) -> Response {
    let st = try_resp!(store(&state));
    match st.database_summary() {
        Ok(v) => ok(v),
        Err(e) => err(&e),
    }
}

/// Dry run: parse, scan and rebuild, then judge the database the import would leave in the
/// requested `mode` (`append` by default); answers the report, stores nothing.
async fn validate_database(State(state): State<PanelState>, body: Body) -> Response {
    let st = try_resp!(store(&state));
    let body = try_resp!(body_json(body).await);
    match st.preview_database(&body) {
        Ok(report) => ok(report.to_json()),
        Err(e) => err(&e),
    }
}

async fn import_database(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let st = try_resp!(store(&state));
    let body = try_resp!(body_json(body).await);
    match st.import_database(actor(&auth).as_deref(), &body, &now(&state)) {
        Ok(out) => ok(json!({ "database": st.database_summary().ok(), "report": out.to_json() })),
        Err(e) => err(&e),
    }
}

async fn clear_database(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let st = try_resp!(store(&state));
    let body = try_resp!(body_json(body).await);
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("");
    match st.clear_database(actor(&auth).as_deref(), kind, &now(&state)) {
        Ok(removed) => ok(json!({ "removed": removed, "database": st.database_summary().ok() })),
        Err(e) => err(&e),
    }
}

async fn delete_entry(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
) -> Response {
    let st = try_resp!(store(&state));
    match st.delete_database_entry(actor(&auth).as_deref(), &id, &now(&state)) {
        Ok(()) => ok(json!({ "deleted": id, "database": st.database_summary().ok() })),
        Err(e) => err(&e),
    }
}

async fn template(Extension(meta): Extension<RequestMeta>) -> Response {
    let kind = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == "kind")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| "macos".into());
    match database_template(&kind) {
        Some(t) => {
            let name = format!("computer-db-{kind}-template.json");
            let text = serde_json::to_string_pretty(&t).unwrap_or_default();
            (
                StatusCode::OK,
                [
                    (
                        http::header::CONTENT_TYPE,
                        "application/json; charset=utf-8".to_string(),
                    ),
                    (
                        http::header::CONTENT_DISPOSITION,
                        format!("attachment; filename=\"{name}\""),
                    ),
                ],
                text,
            )
                .into_response()
        }
        None => err(&SpecError::new(
            400,
            "invalid_kind",
            "kind 应为 macos 或 pc",
        )),
    }
}

/// `GET /vms/create-options` additions: the shared specs and the shared database counts.
pub fn create_options_sources(state: &PanelState) -> Value {
    let Some(st) = state.slots.as_ref().and_then(|s| s.computer_specs.clone()) else {
        return json!({ "custom_specs": [], "computer_database": null });
    };
    // An unreadable spec list is unavailable (`null`) too, never an empty one.
    let specs = st.list_specs().ok().map(|list| {
        list.into_iter()
            .map(|s| json!({ "id": s["id"], "name": s["name"], "os": s["os"] }))
            .collect::<Vec<Value>>()
    });
    // An unreadable database is shown as unavailable (`null`), never as an empty one.
    let database = st.database_summary().ok().map(|db| {
        json!({
            "id": db["id"], "name": db["name"], "entries": db["entries"],
            "kinds": db["kinds"], "distribution": db["distribution"],
        })
    });
    json!({ "custom_specs": specs, "computer_database": database })
}

#[cfg(test)]
mod tests {
    use crate::auth::{AuthContext, AuthKind};
    use crate::config::{Env, PanelConfig};
    use crate::handlers::slots::list::{SlotDataSource, SlotsService};
    use crate::handlers::slots::view::ListInputs;
    use crate::state::{PanelState, PanelStateBuilder};
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use axum::body::Body;
    use axum::routing::MethodRouter;
    use http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt as _;
    use vm2_slot::identity::custom_spec::ComputerSpecStore;

    const PC_SAMPLE: &str = include_str!(
        "../../../vm2-slot/tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json"
    );

    struct NoRecords;
    #[async_trait::async_trait]
    impl SlotDataSource for NoRecords {
        async fn records(&self) -> Vec<Value> {
            Vec::new()
        }
        async fn inputs(&self, _records: &[Value], _bypass: bool) -> ListInputs {
            ListInputs::default()
        }
    }

    fn state(root: &std::path::Path) -> PanelState {
        let mut slots = SlotsService::new(Arc::new(NoRecords), Arc::new(|| 1_700_000_000_000));
        slots.computer_specs = Some(Arc::new(ComputerSpecStore::new(root)));
        PanelStateBuilder::new(
            PanelConfig::from_env(Env::from_pairs([("VM2API_ADMIN_USER", "admin")])),
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .slots(Arc::new(slots))
        .build()
    }

    fn who(role: &str, user_id: &str) -> AuthContext {
        AuthContext {
            scope: None,
            kind: AuthKind::Session,
            user: Some(user_id.into()),
            role: Some(role.into()),
            user_id: Some(user_id.into()),
            vm_create_quota: None,
            buyer_owner: None,
            token: String::new(),
            key_scope: None,
        }
    }

    /// The handler table mounted directly (the ACL gate is covered by `acl` tests).
    async fn call(
        st: &PanelState,
        auth: AuthContext,
        method: &str,
        uri: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut router: axum::Router<PanelState> = axum::Router::new();
        let mut by_path: std::collections::BTreeMap<&str, MethodRouter<PanelState>> =
            Default::default();
        for (_, path, mr) in super::handlers() {
            let e = by_path.remove(path).unwrap_or_default();
            by_path.insert(path, e.merge(mr));
        }
        for (path, mr) in by_path {
            router = router.route(&crate::routes::spec::get(path).axum_path(), mr);
        }
        let (path, search) = uri.split_once('?').map_or((uri, ""), |(p, q)| (p, q));
        let meta = crate::handlers::RequestMeta {
            method: method.into(),
            raw_url: uri.into(),
            path: path.into(),
            search: if search.is_empty() {
                String::new()
            } else {
                format!("?{search}")
            },
            headers: Default::default(),
            remote_addr: None,
            encrypted: false,
        };
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from(if body.is_null() {
                String::new()
            } else {
                body.to_string()
            }))
            .unwrap();
        req.extensions_mut().insert(auth);
        req.extensions_mut().insert(meta);
        let res = router.with_state(st.clone()).oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn scratch() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "vm2-panel-specs-{}-{}",
            std::process::id(),
            vm2_slot::util::random_hex(4).unwrap()
        ))
    }

    fn mac_spec() -> Value {
        json!({ "name": "Air", "os": "macos", "hardware": {
            "model_identifier": "Mac14,2", "model_name": "MacBook Air", "arch": "arm64",
            "chip_brand": "Apple M2", "cores_total": 8, "cores_perf": 4, "cores_eff": 4, "ram_gb": 16,
            "serial_number": "C02XYZ" } })
    }

    #[tokio::test]
    async fn what_one_member_saves_every_member_sees_changes_and_builds_from() {
        let root = scratch();
        let st = state(&root);
        let (a, b, sup, adm) = (
            who("user", "u-a"),
            who("user", "u-b"),
            who("super", "u-s"),
            who("admin", "u-admin"),
        );
        // A fills in a spec (identifiers stripped) and imports PC templates.
        let (s, body) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-specs",
            mac_spec(),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(
            body["data"]["report"]["stripped_fields"]["serial_number"],
            1
        );
        assert!(!body.to_string().contains("C02XYZ"));
        let spec_id = body["data"]["item"]["id"].as_str().unwrap().to_string();
        let (s, body) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases",
            json!({ "content": PC_SAMPLE }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["report"]["added"], 3);
        assert_eq!(
            body["data"]["database"]["distribution"],
            json!({ "macos": 0, "pc": 3 })
        );
        assert!(
            !body.to_string().contains("\"profile\""),
            "no profile content goes back"
        );

        // B, super and the admin see the same spec and database immediately.
        for who in [&b, &sup, &adm] {
            let (_, list) = call(
                &st,
                who.clone(),
                "GET",
                "/api/panel/computer-specs",
                Value::Null,
            )
            .await;
            assert_eq!(list["data"]["items"][0]["id"], spec_id.as_str());
            let (_, db) = call(
                &st,
                who.clone(),
                "GET",
                "/api/panel/computer-databases",
                Value::Null,
            )
            .await;
            assert_eq!(db["data"]["entries"], 3);
            let opts = super::create_options_sources(&st);
            assert_eq!(opts["custom_specs"][0]["id"], spec_id.as_str());
            assert_eq!(opts["computer_database"]["distribution"]["pc"], 3);
        }
        // B edits A's spec; super deletes one template; B replaces the PC templates.
        let mut edited = mac_spec();
        edited["name"] = json!("Air (B)");
        let (s, body) = call(
            &st,
            b.clone(),
            "PUT",
            &format!("/api/panel/computer-specs/{spec_id}"),
            edited,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["item"]["updated_by"], "u-b");
        assert_eq!(body["data"]["item"]["created_by"], "u-a");
        let (_, db) = call(
            &st,
            sup.clone(),
            "GET",
            "/api/panel/computer-databases",
            Value::Null,
        )
        .await;
        let entry = db["data"]["items"][0]["id"].as_str().unwrap().to_string();
        let (s, body) = call(
            &st,
            sup.clone(),
            "DELETE",
            &format!("/api/panel/computer-databases/{entry}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["database"]["entries"], 2);
        let (s, body) = call(
            &st,
            b.clone(),
            "POST",
            "/api/panel/computer-databases",
            json!({ "mode": "replace", "content": PC_SAMPLE }),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{body}");
        assert_eq!(
            (
                body["data"]["report"]["replaced"].as_u64(),
                body["data"]["database"]["entries"].as_u64()
            ),
            (Some(2), Some(3))
        );
        // Clear by system, then everything; unknown ids answer 404.
        let (s, body) = call(
            &st,
            adm.clone(),
            "POST",
            "/api/panel/computer-databases/clear",
            json!({ "kind": "pc" }),
        )
        .await;
        assert_eq!(
            (s, body["data"]["removed"].as_u64()),
            (StatusCode::OK, Some(3))
        );
        let (s, _) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases/clear",
            json!({ "kind": "../x" }),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        for (m, uri) in [
            ("DELETE", format!("/api/panel/computer-databases/{entry}")),
            (
                "DELETE",
                "/api/panel/computer-specs/cs_0000000000000000".to_string(),
            ),
            (
                "DELETE",
                "/api/panel/computer-specs/..%2F..%2Fsecret".to_string(),
            ),
        ] {
            let (s, _) = call(&st, b.clone(), m, &uri, Value::Null).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{m} {uri}");
        }
        let (s, _) = call(
            &st,
            b,
            "DELETE",
            &format!("/api/panel/computer-specs/{spec_id}"),
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        // On disk: one flat store, no per-account directories.
        assert!(root.join("database.json").exists() && !root.join("users").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn secrets_get_a_structured_400_and_nothing_is_stored() {
        let root = scratch();
        let st = state(&root);
        let a = who("user", "u-a");
        let leaked = json!({ "content": "[{\"model_identifier\":\"Mac14,2\",\"note\":\"sk-ant-api03-AAAAAAAA\"}]" });
        for uri in [
            "/api/panel/computer-databases/validate",
            "/api/panel/computer-databases",
        ] {
            let (s, body) = call(&st, a.clone(), "POST", uri, leaked.clone()).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{uri}");
            assert_eq!(body["error"]["code"], "secret_detected");
            assert!(
                !body.to_string().contains("sk-ant"),
                "the value is never echoed"
            );
        }
        let mut spec = mac_spec();
        spec["hardware"]["access_token"] = json!("abc");
        let (s, body) = call(&st, a.clone(), "POST", "/api/panel/computer-specs", spec).await;
        assert_eq!(
            (s, body["error"]["code"].as_str()),
            (StatusCode::BAD_REQUEST, Some("secret_detected"))
        );
        assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());

        // Dry run of a clean database: counts, distribution, nothing written.
        let (s, body) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases/validate",
            json!({ "content": PC_SAMPLE }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body["data"]["valid"], true);
        assert_eq!(body["data"]["distribution"], json!({ "macos": 0, "pc": 3 }));
        assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());

        // Over 2 MiB.
        let big = json!({ "content": "x".repeat(2 * 1024 * 1024 + 16) });
        let (s, body) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases/validate",
            big,
        )
        .await;
        assert_eq!(
            (s, body["error"]["code"].as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, Some("payload_too_large"))
        );
        // Template download.
        let (s, _) = call(
            &st,
            a.clone(),
            "GET",
            "/api/panel/computer-databases/template?kind=pc",
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let (s, _) = call(
            &st,
            a,
            "GET",
            "/api/panel/computer-databases/template?kind=../x",
            Value::Null,
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Codex round 3 P2: the dry run answers what the import would do against the stored
    /// database in the requested `mode` (append by default), and still stores nothing.
    #[tokio::test]
    async fn validate_follows_the_stored_database_and_mode() {
        const MAC_SAMPLE: &str = include_str!(
            "../../../vm2-slot/tests/fixtures/computer-corpus/macos_machine_profiles.sample.json"
        );
        let root = scratch();
        let st = state(&root);
        let a = who("user", "u-a");
        let mac: Value = serde_json::from_str(MAC_SAMPLE).unwrap();
        let pick = |arch: &str| {
            mac["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["arch"] == arch)
                .cloned()
                .unwrap()
        };
        let add_arm = json!({ "arch_weights": { "x64": 100, "arm64": 0 },
            "profiles": [pick("arm64")] })
        .to_string();
        let validate = |mode: Option<&str>| {
            let mut b = json!({ "content": add_arm });
            if let Some(m) = mode {
                b["mode"] = json!(m);
            }
            b
        };
        // Empty store: the arm64 template gets no weight.
        let (s, body) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases/validate",
            validate(None),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body["data"]["valid"], false, "{body}");
        assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());
        // With x64 templates stored, appending is valid; replacing them is not.
        let (s, _) = call(
            &st,
            a.clone(),
            "POST",
            "/api/panel/computer-databases",
            json!({ "content": json!({ "profiles": [pick("x64")] }).to_string() }),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        for (mode, valid) in [
            (None, true),
            (Some("append"), true),
            (Some("replace"), false),
        ] {
            let (s, body) = call(
                &st,
                a.clone(),
                "POST",
                "/api/panel/computer-databases/validate",
                validate(mode),
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(body["data"]["valid"], valid, "{mode:?}: {body}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// Codex round 1 P1-2: github_pat_ / ghs_ / socks4 logins / credential key names refuse the
    /// whole batch; neither the key name nor the value comes back, nothing is stored.
    #[tokio::test]
    async fn kin_credential_patterns_are_refused_without_echo() {
        let root = scratch();
        let st = state(&root);
        let a = who("user", "u-a");
        let cases = [
            ("note", "github_pat_11ABCDEFG0123456789_abcdefghijk"),
            ("note", "ghs_abcdefghijklmnop1234"),
            ("note", "socks4://u:p@host:1080"),
            ("X-Api-Key", "plainvalue123"),
        ];
        for (k, v) in cases {
            let mut entry = serde_json::Map::new();
            entry.insert("model_identifier".into(), json!("Mac14,2"));
            entry.insert(k.into(), json!(v));
            let body = json!({ "content": Value::Array(vec![Value::Object(entry)]).to_string() });
            for uri in [
                "/api/panel/computer-databases/validate",
                "/api/panel/computer-databases",
            ] {
                let (s, out) = call(&st, a.clone(), "POST", uri, body.clone()).await;
                assert_eq!(s, StatusCode::BAD_REQUEST, "{k} {uri}");
                assert_eq!(out["error"]["code"], "secret_detected", "{k} {uri}");
                let text = out.to_string();
                assert!(!text.contains(v), "{uri} echoed the value: {text}");
                if k != "note" {
                    assert!(!text.contains(k), "{uri} echoed the key: {text}");
                    assert!(text.contains("<redacted>"), "{text}");
                }
            }
        }
        let mut spec = mac_spec();
        spec["preset"] = json!({ "apikey": "plainvalue123" });
        let (s, out) = call(&st, a, "POST", "/api/panel/computer-specs", spec).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(!out.to_string().contains("apikey") && !out.to_string().contains("plainvalue"));
        assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}
