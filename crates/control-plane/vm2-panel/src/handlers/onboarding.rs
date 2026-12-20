//! 用户/租户: first-install onboarding (`GET/PUT /api/panel/onboarding`).
//!
//! Ports `src/lib/admin/panel-routes.mjs:3350-3389` (route), :538 (`tenantOwnerIdOrSentinel`),
//! :562-600 (`collectOnboardingFacts`, `onboardingPayloadFor`) and `src/lib/admin/onboarding.mjs`
//! (`stepsForRole`, `onboardingUserOf`, `onboardingRoleOf`, `panelBaseUrl`, `adminPasswordDone`,
//! `vmStepFacts`, `isStepDone`, `buildOnboardingPayload`, `recordOf`, `applyOnboardingAction`,
//! `setOnboardingProfile`, `loadOnboardingState`/`saveOnboardingState`).
//!
//! `action=profile` applies a usage profile (routing + distill + JEV + refusal hot reload,
//! usage-profile.mjs) through the [`crate::services::UsageProfiles`] port, which the settings
//! package (P5) implements; mode validation happens here exactly like Node.

use super::keyscope::{get, normalize_owner_id};
use crate::acl::normalize_panel_role;
use crate::auth::{AuthContext, AuthKind};
use crate::jscompat_local::{js_trim, truthy};
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::services::{NoData, PanelData};
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, get as get_route, put};
use http::StatusCode;
use serde_json::{Map, Value, json};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (
            Method::Get,
            "/api/panel/onboarding",
            get_route(onboarding_get),
        ),
        (Method::Put, "/api/panel/onboarding", put(onboarding_put)),
    ]
}

pub const ONBOARDING_STATE_KEY: &str = "onboarding_state";
pub const MASTER_ONBOARDING_USER: &str = "__master__";
const DEFAULT_ADMIN_PASSWORD: &str = "123456";
const MISSING_TENANT_SENTINEL: &str = "__missing_tenant_id__";

/// `stepsForRole(role)`.
fn steps_for_role(role: &str) -> &'static [&'static str] {
    match role {
        "admin" => &[
            "admin_password",
            "egress",
            "slot_account",
            "schedulable",
            "api_key",
            "first_request",
        ],
        "super" => &["schedulable", "first_request"],
        _ => &[
            "egress",
            "slot_account",
            "schedulable",
            "api_key",
            "first_request",
        ],
    }
}

/// `onboardingUserOf(req)`.
fn onboarding_user_of(auth: &AuthContext) -> String {
    if auth.is_master_kind() {
        return MASTER_ONBOARDING_USER.to_owned();
    }
    let u = js_trim(auth.user.as_deref().unwrap_or("")).to_owned();
    if u.is_empty() {
        MASTER_ONBOARDING_USER.to_owned()
    } else {
        u
    }
}

/// `onboardingRoleOf(req)`.
fn onboarding_role_of(auth: &AuthContext) -> String {
    if auth.is_master_kind() {
        return "admin".into();
    }
    normalize_panel_role(auth.role.as_deref())
        .as_str()
        .to_owned()
}

/// `panelBaseUrl(raw)`.
fn panel_base_url(raw: Option<&str>) -> Option<String> {
    let s = js_trim(raw?).trim_end_matches('/').to_owned();
    (!s.is_empty()).then_some(s)
}

/// `chosenProfile(value)`.
fn chosen_profile(v: Option<&Value>) -> Option<&'static str> {
    match v.and_then(Value::as_str) {
        Some("personal") => Some("personal"),
        Some("relay") => Some("relay"),
        _ => None,
    }
}

/// `recordOf(state, username)`.
struct Rec {
    status: String,
    profile: Option<&'static str>,
    guide_used: bool,
}

fn record_of(state: &Map<String, Value>, user: &str) -> Rec {
    let rec = state.get(user);
    let profile = chosen_profile(rec.and_then(|r| get(r, "profile")));
    let guide_used = rec.and_then(|r| get(r, "guide_used")) == Some(&Value::Bool(true));
    let Some(r) = rec.filter(|r| truthy(Some(r)) && (r.is_object() || r.is_array())) else {
        return Rec {
            status: "pending".into(),
            profile: None,
            guide_used: false,
        };
    };
    let status = match get(r, "status").and_then(Value::as_str) {
        Some(s @ ("completed" | "dismissed" | "pending")) => s.to_owned(),
        _ => "pending".into(),
    };
    Rec {
        status,
        profile,
        guide_used,
    }
}

/// `loadOnboardingState(settings)`.
async fn load_state(data: &PanelData) -> Map<String, Value> {
    match data.store.settings().get(ONBOARDING_STATE_KEY).await {
        Ok(Some(Value::Object(m))) => m,
        _ => Map::new(),
    }
}

/// `statusRecord(state, username, status, now, guide_used)`.
fn status_record(state: &Map<String, Value>, user: &str, status: &str, now: &str) -> Value {
    let prev = record_of(state, user);
    let mut rec = Map::new();
    rec.insert("status".into(), json!(status));
    rec.insert("updated_at".into(), json!(now));
    rec.insert("guide_used".into(), json!(true));
    if let Some(p) = prev.profile {
        rec.insert("profile".into(), json!(p));
    }
    Value::Object(rec)
}

/// Facts for `isStepDone` (`collectOnboardingFacts`).
struct Facts {
    admin_password_done: bool,
    proxy_count: usize,
    vm_with_token: usize,
    schedulable: usize,
    active_keys: usize,
    has_first_request: bool,
}

async fn collect_facts(state: &PanelState, data: &PanelData, auth: &AuthContext) -> Facts {
    let ident = auth.identity();
    let role = ident.role.as_str();
    let tenant = role == "user";
    let user_id = auth
        .user_id
        .as_deref()
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let owner_scope = tenant.then(|| {
        user_id
            .clone()
            .unwrap_or_else(|| MISSING_TENANT_SENTINEL.to_owned())
    });
    let vms = data.slots.list_views().await;
    let proxy_count = data
        .facts
        .visible_proxy_count(role, if tenant { user_id.as_deref() } else { None })
        .await;
    let visible: Vec<&Value> = if role == "admin" || role == "super" {
        vms.iter().collect()
    } else {
        match &owner_scope {
            Some(o) => vms
                .iter()
                .filter(|v| {
                    normalize_owner_id(get(v, "owner_user_id")).as_deref() == Some(o.as_str())
                })
                .collect(),
            None => Vec::new(),
        }
    };
    let vm_with_token = visible
        .iter()
        .filter(|v| truthy(get(v, "has_token")))
        .count();
    let schedulable = visible
        .iter()
        .filter(|v| {
            truthy(get(v, "has_token")) && get(v, "schedulable") != Some(&Value::Bool(false))
        })
        .count();
    let keys = data.store.api_keys().list().await.unwrap_or_default();
    let active_keys = keys
        .iter()
        .filter(|k| {
            let owner = normalize_owner_id(k.user_id.as_ref().map(|s| json!(s)).as_ref());
            // `role === 'user' ? keys.filter(panelOwnsKey) : keys`
            let mine = if !tenant || matches!(auth.kind, AuthKind::Integration) {
                true
            } else if auth.is_master_kind() {
                owner.is_none()
            } else {
                user_id.is_some() && owner == user_id
            };
            mine && k.status.as_deref() == Some("active")
        })
        .count();
    let admin = &state.config.admin;
    let admin_password_done = match data.store.users().get_by_username(&admin.username).await {
        Ok(Some(rec)) => {
            !crate::password::verify_password(DEFAULT_ADMIN_PASSWORD, Some(&rec.password_hash))
        }
        _ => admin.password != DEFAULT_ADMIN_PASSWORD,
    };
    let has_first_request = data
        .facts
        .has_successful_request(owner_scope.as_deref())
        .await;
    Facts {
        admin_password_done,
        proxy_count,
        vm_with_token,
        schedulable,
        active_keys,
        has_first_request,
    }
}

/// `isStepDone(id, facts)`.
fn is_step_done(id: &str, f: &Facts) -> bool {
    match id {
        "admin_password" => f.admin_password_done,
        "egress" => f.proxy_count >= 1,
        "slot_account" => f.vm_with_token >= 1,
        "schedulable" => f.schedulable >= 1,
        "api_key" => f.active_keys >= 1,
        "first_request" => f.has_first_request,
        _ => false,
    }
}

/// `onboardingPayloadFor(req, ctx)` -> `buildOnboardingPayload(...)`.
async fn payload(state: &PanelState, data: &PanelData, auth: &AuthContext) -> Value {
    let user = onboarding_user_of(auth);
    let role = onboarding_role_of(auth);
    let st = load_state(data).await;
    let rec = record_of(&st, &user);
    let facts = collect_facts(state, data, auth).await;
    let steps: Vec<Value> = steps_for_role(&role)
        .iter()
        .map(|id| json!({ "id": id, "done": is_step_done(id, &facts) }))
        .collect();
    let done_count = steps.iter().filter(|s| s["done"] == json!(true)).count();
    let total = steps.len();
    let status = match rec.status.as_str() {
        "completed" | "dismissed" => rec.status.clone(),
        _ => "pending".into(),
    };
    json!({
        "user": user,
        "role": role,
        "status": status,
        // `updated_at` is never passed to buildOnboardingPayload by the route (Node quirk).
        "updated_at": null,
        "needs_welcome": !rec.guide_used,
        "base_url": panel_base_url(state.config.env.get("PUBLIC_BASE_URL").filter(|s| !s.is_empty())),
        "profile": rec.profile,
        "guide_used": rec.guide_used,
        "steps": steps,
        "done_count": done_count,
        "total": total,
    })
}

fn bad_request(code: &str, message: &str) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "message": message, "code": code } }),
    )
}

/// `GET /api/panel/onboarding`.
async fn onboarding_get(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let Some(data) = state.data.as_ref() else {
        return NoData.into_response();
    };
    json(StatusCode::OK, &ok(payload(&state, data, &auth).await))
}

/// `PUT /api/panel/onboarding`.
async fn onboarding_put(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let Some(data) = state.data.as_ref() else {
        return NoData.into_response();
    };
    let body = crate::body::read_json_body(body, 4096)
        .await
        .unwrap_or_else(|_| json!({}));
    let action = get(&body, "action");
    let is_profile = action == Some(&json!("profile"));
    if is_profile && auth.identity().role.as_str() != "admin" {
        return json(
            StatusCode::FORBIDDEN,
            &json!({ "ok": false, "error": { "code": "forbidden", "message": "当前权限无法执行此操作" } }),
        );
    }
    let user = onboarding_user_of(&auth);
    let st = load_state(data).await;
    let now = data.store.now_iso();
    let mut next = st.clone();
    if is_profile {
        let mode = get(&body, "mode");
        let Some(profile) = chosen_profile(mode) else {
            return bad_request("invalid_profile", "mode 必须是 personal 或 relay");
        };
        // PANELGAPS (P3-07): `applyUsageProfile` over the P5 runtime (routing patch, distill
        // rules, JEV, refusal guards); without P5 the onboarding facts port answers.
        let applied = match state.p5.clone() {
            Some(d) if d.routing.is_some() => {
                let result = crate::usage_profile::apply_usage_profile(&d, profile).await;
                // Only the admin profile action saves distill rules during onboarding.
                if result.is_ok() {
                    state
                        .mutations
                        .on_mutation("PUT", "/api/panel/distill", None, false);
                }
                result
            }
            _ => data.facts.apply_usage_profile(profile).await,
        };
        if let Err(e) = applied {
            return bad_request("invalid_profile", &e);
        }
        let prev = record_of(&next, &user);
        let mut rec = Map::new();
        rec.insert("status".into(), json!(prev.status));
        rec.insert("updated_at".into(), json!(now));
        rec.insert("profile".into(), json!(profile));
        if prev.guide_used {
            rec.insert("guide_used".into(), json!(true));
        }
        next.insert(user.clone(), Value::Object(rec));
    } else {
        match action.and_then(Value::as_str) {
            Some("complete") => {
                let r = status_record(&next, &user, "completed", &now);
                next.insert(user.clone(), r);
            }
            Some("dismiss") => {
                let r = status_record(&next, &user, "dismissed", &now);
                next.insert(user.clone(), r);
            }
            Some("reset") => {
                next.remove(&user);
            }
            _ => {
                return bad_request("invalid_action", "action 必须是 complete、dismiss 或 reset");
            }
        }
    }
    if data
        .store
        .settings()
        .set(ONBOARDING_STATE_KEY, &Value::Object(next))
        .await
        .is_err()
    {
        return crate::response::internal_error();
    }
    json(StatusCode::OK, &ok(payload(&state, data, &auth).await))
}
