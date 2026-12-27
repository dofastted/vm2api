//! `PUT /vms/:id/oauth/credential` (panel-routes.mjs:10379) and `POST /vms/:id/oauth/to-setup-token`
//! (:10423): replace the slot's credential with an edited account export, or relabel the live OAuth
//! grant as a full setup-token. Both commit through [`super::commit`] with `skipOfficialCc`.

use super::commit::{CommitArgs, commit_imported_oauth};
use super::{
    actor_of, commit_ctx, committed_answer, err, ok, read_existing, seg4, st, summary, vm_not_found,
};
use crate::auth::AuthContext;
use crate::body::read_json_body;
use crate::handlers::RequestMeta;
use crate::handlers::slots::js::{string_or_empty, truthy};
use crate::response::json;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use vm2_oauth::mode::{is_api_key_mode, is_official_setup_token_mode, is_setup_token_mode};
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};

const MAX_DETECT_DEPTH: usize = 8;

fn plain(v: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
    v.and_then(Value::as_object)
}

/// `credHasToken(cred, depth)` (oauth/sub2api-account.mjs:233).
pub fn cred_has_token(cred: Option<&Value>, depth: usize) -> bool {
    let Some(c) = plain(cred) else {
        return false;
    };
    if depth > MAX_DETECT_DEPTH {
        return false;
    }
    if plain(c.get("claudeAiOauth")).is_some() {
        return cred_has_token(c.get("claudeAiOauth"), depth + 1);
    }
    if plain(c.get("anthropicApiKey")).is_some() {
        return cred_has_token(c.get("anthropicApiKey"), depth + 1);
    }
    [
        "access_token",
        "accessToken",
        "refresh_token",
        "refreshToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| truthy(c.get(*k)))
}

/// `isSub2apiAccountExport(doc, depth)` (:248).
pub fn is_sub2api_account_export(doc: Option<&Value>, depth: usize) -> bool {
    let Some(d) = plain(doc) else {
        return false;
    };
    if depth > MAX_DETECT_DEPTH {
        return false;
    }
    if d.get("type") == Some(&json!("vm2api-vm-package")) {
        let Some(cred) = plain(d.get("credential")) else {
            return false;
        };
        let vm = d.get("vm");
        for raw in [
            cred.get("platform"),
            vm.and_then(|v| v.get("platform")),
            vm.and_then(|v| v.get("family")),
        ] {
            let tag = string_or_empty(raw.filter(|v| truthy(Some(v))))
                .trim()
                .to_lowercase();
            if !tag.is_empty() && tag != "anthropic" && tag != "claude" {
                return false;
            }
        }
        let target = cred
            .get("export")
            .filter(|v| truthy(Some(v)))
            .or(d.get("credential"));
        return is_sub2api_account_export(target, depth + 1) || cred_has_token(target, depth + 1);
    }
    if let Some(Value::Array(accounts)) = d.get("accounts") {
        return accounts.iter().any(|item| {
            let c = item
                .get("credentials")
                .filter(|v| truthy(Some(v)))
                .unwrap_or(item);
            cred_has_token(Some(c), depth + 1)
        });
    }
    for k in ["credentials", "claudeAiOauth", "anthropicApiKey"] {
        if plain(d.get(k)).is_some() {
            return cred_has_token(d.get(k), depth + 1);
        }
    }
    false
}

/// `sub2apiAccountToOauth(doc, existing)` (vm2-slot's port; `existing` fills missing identity).
pub fn sub2api_account_to_oauth(doc: &Value, existing: &Value, now_ms: i64) -> Value {
    let JsValue::Object(o) = from_serde(doc) else {
        return json!({});
    };
    let mut out = to_serde(&JsValue::Object(
        vm2_slot::package_import::sub2api_account_to_oauth(&o, now_ms),
    ));
    if let Some(m) = out.as_object_mut() {
        for (k, src) in [
            ("email", "email"),
            ("account_uuid", "account_uuid"),
            ("org_uuid", "org_uuid"),
        ] {
            if !truthy(m.get(k)) {
                if let Some(v) = existing
                    .get("claude")
                    .and_then(|c| c.get(src))
                    .filter(|v| truthy(Some(v)))
                {
                    m.insert(k.into(), v.clone());
                }
            }
        }
    }
    out
}

/// `parseCredentialEdit(doc)` (:373): GET payload, full export, single account, credentials.json,
/// vm-package, or raw oauth fields.
pub fn parse_credential_edit(doc: &Value, now_ms: i64) -> Option<Value> {
    let d = plain(Some(doc))?;
    let nested = plain(d.get("export"))
        .map(|_| d.get("export").cloned().unwrap_or(Value::Null))
        .unwrap_or_else(|| doc.clone());
    if is_sub2api_account_export(Some(&nested), 0)
        || cred_has_token(Some(&nested), 0)
        || cred_has_token(nested.get("credentials"), 0)
    {
        return Some(sub2api_account_to_oauth(&nested, &json!({}), now_ms));
    }
    None
}

/// `PUT /api/panel/vms/:id/oauth/credential`.
pub async fn put_credential(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(mut existing) = read_existing(&cx, &id) else {
        return vm_not_found();
    };
    let body = match read_json_body(body, 256 * 1024).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    if vm2_slot::kind::is_codex_vm(&from_serde(&existing)) {
        return match cx
            .rt
            .codex_edit_credential(&existing, &body, &actor_of(&auth))
            .await
        {
            Ok(data) => {
                cx.rt.invalidate_live_credentials();
                ok(data)
            }
            Err(e) => {
                if let Some(data) = e.data {
                    json(
                        st(e.status),
                        &json!({ "ok": false, "error": { "code": e.code, "message": e.message }, "data": data }),
                    )
                } else {
                    err(e.status, &e.code, &e.message)
                }
            }
        };
    }
    let oauth = parse_credential_edit(&body, cx.now());
    let has = |k: &str| oauth.as_ref().is_some_and(|o| truthy(o.get(k)));
    let usable = has("access_token") || has("refresh_token") || has("api_key");
    let Some(mut oauth) = oauth.filter(|_| usable) else {
        return err(
            400,
            "credential_required",
            "账号 JSON 需要 access_token、refresh_token 或 api_key",
        );
    };
    let explicit_source = ["load_source", "source"]
        .into_iter()
        .find_map(|k| {
            body.get(k).filter(|v| truthy(Some(v))).map(|v| {
                string_or_empty(Some(v))
                    .trim()
                    .chars()
                    .take(64)
                    .collect::<String>()
            })
        })
        .filter(|s| !s.is_empty());
    let source = explicit_source
        .clone()
        .or_else(|| {
            oauth
                .get("source")
                .filter(|v| truthy(Some(v)))
                .map(|v| string_or_empty(Some(v)))
        })
        .unwrap_or_else(|| "sub2api-account-export".into());
    if explicit_source.is_some() {
        if let Some(m) = oauth.as_object_mut() {
            m.insert("source".into(), json!(source));
        }
    }
    let committed = commit_imported_oauth(
        &cx,
        &mut existing,
        CommitArgs {
            vm_id: id.clone(),
            oauth,
            source: source.clone(),
            name: None,
            skip_official_cc: true,
            actor: actor_of(&auth),
            load_source: source,
            attempt: None,
            from_native_login: false,
            force_overwrite: truthy(body.get("force_overwrite")),
            allow_duplicate_refresh: truthy(body.get("allow_duplicate_refresh")),
        },
    )
    .await;
    if !committed.ok {
        return json(
            st(committed.status.unwrap_or(502)),
            &json!({ "ok": false, "error": committed.error }),
        );
    }
    cx.rt.invalidate_live_credentials();
    let vm = summary(&cx, &existing);
    let mut answer = committed_answer(
        &cx,
        &existing,
        vm,
        committed.official_cc_bootstrap,
        committed.telemetry_error,
        true,
    );
    if let Some(w) = committed.dual_write_warning {
        answer.insert("dual_write_warning".into(), w);
    }
    ok(Value::Object(answer))
}

/// `POST /api/panel/vms/:id/oauth/to-setup-token`.
pub async fn to_setup_token(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let cx = match commit_ctx(&state) {
        Ok(c) => c,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let Some(mut existing) = read_existing(&cx, &id) else {
        return vm_not_found();
    };
    if vm2_slot::kind::is_codex_vm(&from_serde(&existing)) {
        return err(
            409,
            "credential_kind_mismatch",
            "Codex 槽不能转为 Claude Setup Token",
        );
    }
    let cred = vm2_oauth::credfile::read_worker_credential_file(&cx.home_dir(&id));
    let vm_mode = string_or_empty(
        existing
            .get("claude")
            .and_then(|c| c.get("mode"))
            .filter(|v| truthy(Some(v))),
    );
    let cred_mode = string_or_empty(cred.as_ref().and_then(|c| {
        c.get("type")
            .filter(|v| truthy(Some(v)))
            .or_else(|| c.get("mode"))
    }));
    if is_api_key_mode(&vm_mode) || is_api_key_mode(&cred_mode) {
        return err(
            400,
            "credential_kind_mismatch",
            "Console API Key 不能转为 Setup Token",
        );
    }
    if is_official_setup_token_mode(&vm_mode) || is_official_setup_token_mode(&cred_mode) {
        return err(
            400,
            "credential_kind_mismatch",
            "官方 Setup Token 只有 inference，不能转为完整 Setup Token",
        );
    }
    if is_setup_token_mode(&vm_mode) || is_setup_token_mode(&cred_mode) {
        let vm = summary(&cx, &existing);
        return ok(Value::Object(committed_answer(
            &cx,
            &existing,
            vm,
            json!({ "scheduled": false, "reason": "already_setup_token" }),
            None,
            true,
        )));
    }
    let oauth =
        match vm2_oauth::mode::live_oauth_to_setup_token(cred.as_ref().unwrap_or(&json!({}))) {
            Ok(o) => o,
            Err(e) => {
                let code = if e.code.is_empty() {
                    "credential_required"
                } else {
                    e.code.as_str()
                };
                let m: String = e.message.chars().take(240).collect();
                return err(400, code, &m);
            }
        };
    let committed = commit_imported_oauth(
        &cx,
        &mut existing,
        CommitArgs {
            vm_id: id.clone(),
            oauth,
            source: "oauth-to-setup-token".into(),
            name: None,
            skip_official_cc: true,
            actor: actor_of(&auth),
            load_source: "oauth-to-setup-token".into(),
            attempt: None,
            from_native_login: false,
            force_overwrite: true,
            allow_duplicate_refresh: false,
        },
    )
    .await;
    if !committed.ok {
        return json(
            st(committed.status.unwrap_or(502)),
            &json!({ "ok": false, "error": committed.error }),
        );
    }
    cx.rt.invalidate_live_credentials();
    let vm = summary(&cx, &existing);
    ok(Value::Object(committed_answer(
        &cx,
        &existing,
        vm,
        committed.official_cc_bootstrap,
        committed.telemetry_error,
        true,
    )))
}
