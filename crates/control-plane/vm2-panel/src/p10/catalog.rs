//! 模型目录 / 计费价目: `GET /api/panel/models`, the five `model-policy` routes and the three
//! `pricing` routes P4 left (`pricing/reprice` is P4's).
//!
//! Ports panel-routes.mjs:10826-10990 (models, model-policy GET / PUT / reset / sync-worker),
//! :10991-11005 (pricing GET / overrides / sync), :11079-11120 (sync-gemini) and
//! admin/pricing-view.mjs (`buildPricing`, `policyPrices`), usage-logs-repo.mjs:1557
//! (`unpricedModels`). The policy store / catalog syncs are the [`super::ModelCatalog`] port, the
//! price catalog is D4's [`super::PriceCatalog`]. Supports `anthropic`, `google`, and `openai`
//! (`openai` / `gpt` / `codex`).

use super::{ModelCatalog, deps};
use crate::body::{read_json_body, read_json_body_or_empty};
use crate::handlers::RequestMeta;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use vm2_store::jscompat_local::{to_js_string, truthy};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/models", get(models)),
        (Method::Get, "/api/panel/model-policy", get(policy_get)),
        (Method::Put, "/api/panel/model-policy", put(policy_put)),
        (
            Method::Post,
            "/api/panel/model-policy/reset",
            post(policy_reset),
        ),
        (
            Method::Post,
            "/api/panel/model-policy/sync-worker",
            post(sync_worker),
        ),
        (
            Method::Post,
            "/api/panel/model-policy/sync-gemini",
            post(sync_gemini),
        ),
        (Method::Get, "/api/panel/pricing", get(pricing_get)),
        (
            Method::Put,
            "/api/panel/pricing/overrides",
            put(pricing_overrides),
        ),
        (Method::Post, "/api/panel/pricing/sync", post(pricing_sync)),
    ]
}

macro_rules! deps_or_return {
    ($state:expr) => {
        match deps(&$state) {
            Ok(d) => d,
            Err(r) => return *r,
        }
    };
}

/// An optional port or 503 `{ ok:false, error:{ code } }` (not wired by vm2d).
macro_rules! need {
    ($opt:expr, $code:literal) => {
        match $opt.as_deref() {
            Some(v) => v,
            None => {
                return json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    &json!({ "ok": false, "error": { "code": $code, "message": $code } }),
                );
            }
        }
    };
}

/// The three model policy platforms supported by `/api/panel/model-policy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    Anthropic,
    Google,
    OpenAi,
}

/// `String(x || '').toLowerCase()` → platform.
fn platform_of(raw: &str) -> Platform {
    match raw.to_lowercase().as_str() {
        "openai" | "gpt" | "codex" => Platform::OpenAi,
        "google" | "gemini" => Platform::Google,
        _ => Platform::Anthropic,
    }
}

fn query(meta: &RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// `{ policy, models, effective, platform }` of one platform.
fn policy_payload(c: &dyn ModelCatalog, p: Platform, policy: Value) -> Map<String, Value> {
    let mut o = Map::new();
    o.insert("policy".into(), policy);
    match p {
        Platform::OpenAi => {
            let models = c.policy_models(p);
            o.insert("models".into(), models.clone());
            o.insert("effective".into(), models);
            o.insert("image_tools".into(), c.image_tools());
            o.insert("platform".into(), json!("openai"));
        }
        Platform::Google => {
            let models = c.policy_models(p);
            o.insert("models".into(), models.clone());
            o.insert("effective".into(), models);
            if let Some(ids) = c.available_models(p) {
                o.insert("available".into(), json!(ids));
            }
            o.insert("platform".into(), json!("google"));
        }
        Platform::Anthropic => {
            o.insert("models".into(), c.policy_models(p));
            o.insert("effective".into(), c.official_models());
            o.insert("platform".into(), json!("anthropic"));
        }
    }
    o
}

/// `GET /api/panel/models` → `panel.ok(await fetchWorkerModels())`.
async fn models(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<crate::auth::AuthContext>,
) -> Response {
    if query(&meta, "purpose").as_deref() == Some("image_only") {
        return crate::handlers::keys::image::candidates(&state, &auth, &meta).await;
    }
    let d = deps_or_return!(state);
    let c = need!(d.models, "model_catalog_unavailable");
    json(StatusCode::OK, &ok(c.worker_models().await))
}

/// `GET /api/panel/model-policy?platform=`.
async fn policy_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let d = deps_or_return!(state);
    let p = platform_of(&query(&meta, "platform").unwrap_or_default());
    let c = need!(d.models, "model_catalog_unavailable");
    let mut body = policy_payload(c, p, c.policy(p));
    if matches!(p, Platform::Anthropic) && query(&meta, "presets").as_deref() == Some("1") {
        body.insert("presets".into(), c.claude_presets());
    }
    json(StatusCode::OK, &ok(Value::Object(body)))
}

/// `String(body.platform || url.searchParams.get('platform') || '')`.
fn body_platform(body: &Value, meta: &RequestMeta) -> String {
    body.get("platform")
        .filter(|v| truthy(v))
        .map(to_js_string)
        .or_else(|| query(meta, "platform").filter(|s| !s.is_empty()))
        .unwrap_or_default()
}

/// `PUT /api/panel/model-policy` (`body.policy || body`, 2 MiB).
async fn policy_put(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let d = deps_or_return!(state);
    let body = match read_json_body(body, 2 * 1024 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let p = platform_of(&body_platform(&body, &meta));
    let next = body
        .get("policy")
        .filter(|v| truthy(v))
        .unwrap_or(&body)
        .clone();
    let c = need!(d.models, "model_catalog_unavailable");
    let saved = c.save_policy(p, &next);
    if p == Platform::Anthropic {
        // seedModelCatalog() + syncClaudeKernelConfigs(project, routing)
        c.after_claude_policy_change();
    }
    json(
        StatusCode::OK,
        &ok(Value::Object(policy_payload(c, p, saved))),
    )
}

/// `POST /api/panel/model-policy/reset` (body ≤ 8 KiB, unreadable → `{}`).
async fn policy_reset(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let d = deps_or_return!(state);
    let body = read_json_body_or_empty(body, 8192).await;
    let p = platform_of(&body_platform(&body, &meta));
    let c = need!(d.models, "model_catalog_unavailable");
    let saved = c.reset_policy(p);
    if p == Platform::Anthropic {
        c.after_claude_policy_change();
    }
    json(
        StatusCode::OK,
        &ok(Value::Object(policy_payload(c, p, saved))),
    )
}

/// The failed catalog sync answer (`{ ok:false, error:{ code, message }, data:{ synced:0, catalog_sync } }`).
fn sync_failed(status: StatusCode, code: &Value, catalog_sync: Value) -> Response {
    json(
        status,
        &json!({
            "ok": false,
            "error": { "code": code, "message": code },
            "data": { "synced": 0, "catalog_sync": catalog_sync },
        }),
    )
}

/// `POST /api/panel/model-policy/sync-worker` (live Anthropic `/v1/models` through a slot).
async fn sync_worker(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let c = need!(d.models, "model_catalog_unavailable");
    let status = c.sync_claude().await;
    if status.get("status").and_then(Value::as_str) != Some("ok") {
        let code = if status.get("status").and_then(Value::as_str) == Some("skipped") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        let err = status.get("error").cloned().unwrap_or(Value::Null);
        return sync_failed(code, &err, c.catalog_sync());
    }
    let added = status.get("added").cloned().unwrap_or(json!([]));
    let synced = added.as_array().map_or(0, Vec::len);
    let mut o = policy_payload(c, Platform::Anthropic, c.policy(Platform::Anthropic));
    o.shift_remove("platform");
    o.insert("synced".into(), json!(synced));
    o.insert("added".into(), added);
    o.insert("catalog_sync".into(), c.catalog_sync());
    json(StatusCode::OK, &ok(Value::Object(o)))
}

/// `POST /api/panel/model-policy/sync-gemini`.
async fn sync_gemini(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let c = need!(d.models, "model_catalog_unavailable");
    let result = c.sync_gemini().await;
    if !result.get("ok").is_some_and(truthy) {
        let err = result.get("error").cloned().unwrap_or(Value::Null);
        let code = if err.as_str() == Some("no_google_models") {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::BAD_GATEWAY
        };
        return sync_failed(code, &err, c.catalog_sync());
    }
    let or_empty = |k: &str| {
        result
            .get(k)
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or(json!([]))
    };
    let mut o = policy_payload(c, Platform::Google, c.policy(Platform::Google));
    o.insert(
        "synced".into(),
        result.get("synced").cloned().unwrap_or(Value::Null),
    );
    o.insert("added".into(), or_empty("added"));
    o.insert("sources".into(), or_empty("sources"));
    o.insert("catalog_sync".into(), c.catalog_sync());
    json(StatusCode::OK, &ok(Value::Object(o)))
}

/// usage-logs-repo.mjs:1557 `unpricedModels()`: models of rows priced `unpriced`.
pub async fn unpriced_models(db: &vm2_store::pool::Db) -> Result<Vec<Value>, String> {
    let c = db.heavy().await.map_err(|e| e.to_string())?;
    let rows = c
        .query(
            "SELECT COALESCE(NULLIF(upstream_model, ''), NULLIF(model, ''), NULLIF(requested_model, ''), '') AS model, \
                    COUNT(*) AS requests, MAX(created_at) AS last_seen \
             FROM usage_logs WHERE pricing_model = 'unpriced' \
             GROUP BY 1 ORDER BY requests DESC, last_seen DESC",
            &[],
        )
        .await
        .map_err(|e| e.to_string())?;
    Ok(rows
        .iter()
        .map(|r| {
            let model: Option<String> = r.get(0);
            let requests: i64 = r.get(1);
            let last_seen: Option<String> = r.get(2);
            json!({
                "model": model,
                "requests": requests,
                "last_seen": last_seen.filter(|s| !s.is_empty()),
            })
        })
        .collect())
}

/// `GET /api/panel/pricing` (`buildPricing({ requestLog })`).
async fn pricing_get(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let pc = need!(d.prices, "price_catalog_unavailable");
    let c = need!(d.models, "model_catalog_unavailable");
    // Subscription prices are quoted before the channel and key multipliers.
    let mut policy = Map::new();
    for id in c.policy_catalog_ids() {
        let v = match pc.resolve(&id) {
            Some(hit) => json!({
                "id": hit.get("id").cloned().unwrap_or(Value::Null),
                "source": hit.get("source").cloned().unwrap_or(Value::Null),
                "oauth_multiplier": hit.get("oauth_multiplier"),
                "effective": hit.get("price").cloned().unwrap_or(Value::Null),
            }),
            None => Value::Null,
        };
        policy.insert(id, v);
    }
    let mut in_policy: std::collections::HashSet<String> = policy.keys().cloned().collect();
    for row in policy.values() {
        if let Some(id) = row.get("id").filter(|_| !row.is_null()) {
            in_policy.insert(to_js_string(id));
        }
    }
    let unpriced = match &state.usage {
        Some(u) => unpriced_models(u.store.db()).await.unwrap_or_default(),
        None => Vec::new(),
    };
    let models: Vec<Value> = pc
        .entries()
        .into_iter()
        .map(|mut e| {
            let hit = e
                .get("id")
                .is_some_and(|id| in_policy.contains(&to_js_string(id)));
            if let Value::Object(m) = &mut e {
                m.insert("in_policy".into(), Value::Bool(hit));
            }
            e
        })
        .collect();
    json(
        StatusCode::OK,
        &ok(json!({
            "models": models,
            "models_dev": pc.models_dev_status(),
            "overrides": pc.overrides(),
            "unpriced": unpriced,
            "policy": policy,
            "catalog_sync": c.catalog_sync(),
        })),
    )
}

/// `PUT /api/panel/pricing/overrides { key, price|null }` (256 KiB).
async fn pricing_overrides(
    State(state): State<PanelState>,
    Extension(auth): Extension<crate::auth::AuthContext>,
    body: Body,
) -> Response {
    if !crate::handlers::keys::image::admin(&auth) {
        return json(
            StatusCode::FORBIDDEN,
            &json!({"ok":false,"error":{"code":"image_key_admin_required","message":"仅管理员可设置价格"}}),
        );
    }
    let d = deps_or_return!(state);
    let body = match crate::body::read_finite_json_body(body, 256 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    // `String(body?.key || '')`, `body?.price ?? null`.
    let key = body
        .get("key")
        .filter(|v| truthy(v))
        .map(to_js_string)
        .unwrap_or_default();
    let price = body.get("price").cloned().unwrap_or(Value::Null);
    let pc = need!(d.prices, "price_catalog_unavailable");
    if let Err(message) = pc.set_override(&key, &price) {
        if message == "image_config_conflict" || message == "price_catalog_unavailable" {
            let status = if message == "image_config_conflict" {
                StatusCode::CONFLICT
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            return json(
                status,
                &json!({"ok":false,"error":{"code":message,"message":"Price catalog could not be updated"}}),
            );
        }
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_price", "message": message } }),
        );
    }
    json(
        StatusCode::OK,
        &ok(json!({ "ok": true, "overrides": pc.overrides() })),
    )
}

/// `POST /api/panel/pricing/sync` → `{ models_dev: await syncModelsDev() }`.
async fn pricing_sync(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let pc = need!(d.prices, "price_catalog_unavailable");
    json(
        StatusCode::OK,
        &ok(json!({ "models_dev": pc.sync_models_dev().await })),
    )
}
