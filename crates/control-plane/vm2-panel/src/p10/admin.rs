//! The legacy `/admin/*` routes (admin only; the web console does not call them, the Node e2e
//! suite and old scripts do) and `POST /api/panel/debug/cpu-profile`.
//!
//! Ports panel-routes.mjs:2778-2904 (routing, quota, vms, activate / deactivate, probe,
//! probe-all, usage summary), :1864-1893 (`deactivateVmSlot` / `activateVmSlot`), :2398-2410
//! (`oauthStatusWithWorker`), :12146-12191 (intercept rules, worker OAuth status / refresh) and
//! panel-api.mjs:2098-2128 (`buildProbeAll`). The heavy parts (usage probe, worker health,
//! account quota tracker, scheduler snapshot) are the [`super`] ports.

use super::{P10Deps, ProbeFailure, deps};
use crate::body::{read_finite_json_body, read_json_body, read_json_body_or_empty};
use crate::handlers::RequestMeta;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use vm2_store::jscompat_local::{to_js_string, to_number, truthy};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/admin/intercept/rules", get(rules_get)),
        (Method::Put, "/admin/intercept/rules", put(rules_put)),
        (
            Method::Delete,
            "/admin/intercept/rules",
            delete(rules_delete),
        ),
        (Method::Get, "/admin/quota", get(quota)),
        (Method::Get, "/admin/routing", get(routing_get)),
        (Method::Post, "/admin/routing", post(routing_put)),
        (Method::Put, "/admin/routing", put(routing_put)),
        (Method::Get, "/admin/usage/summary", get(usage_summary)),
        (Method::Get, "/admin/vm/oauth", get(oauth_status)),
        (Method::Post, "/admin/vm/oauth/refresh", post(oauth_refresh)),
        (Method::Get, "/admin/vms", get(vms_list)),
        (Method::Get, "/admin/vms/:id", get(vm_get)),
        (Method::Post, "/admin/vms/:id/activate", post(vm_activate)),
        (
            Method::Post,
            "/admin/vms/:id/deactivate",
            post(vm_deactivate),
        ),
        (Method::Post, "/admin/vms/:id/probe", post(vm_probe)),
        (Method::Post, "/admin/vms/probe-all", post(vm_probe_all)),
        (
            Method::Post,
            "/api/panel/debug/cpu-profile",
            post(cpu_profile),
        ),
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

/// `{ error: { message } }` 404 of the legacy slot routes.
fn vm_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "error": { "message": "vm not found" } }),
    )
}

/// `p.split('/')[3]` — the raw (undecoded) slot id segment.
fn raw_id(meta: &RequestMeta) -> String {
    meta.path.split('/').nth(3).unwrap_or("").to_owned()
}

fn status_of(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn io_failed(e: &std::io::Error) -> Response {
    tracing::warn!(error = %e, "intercept rules write failed");
    crate::response::internal_error()
}

// ------------------------------------------------------------------------- intercept rules

/// `GET /admin/intercept/rules` → `{ rules: reloadRules() }`.
async fn rules_get(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    json(StatusCode::OK, &json!({ "rules": d.intercept.reload() }))
}

/// `PUT /admin/intercept/rules` (body: array or `{ rules }`, 256 KiB).
async fn rules_put(State(state): State<PanelState>, body: Body) -> Response {
    let d = deps_or_return!(state);
    let body = match read_json_body(body, 256 * 1024).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    let rules = match &body {
        Value::Array(a) => Some(a.clone()),
        Value::Object(o) => o.get("rules").and_then(Value::as_array).cloned(),
        _ => None,
    };
    let Some(rules) = rules else {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "error": { "message": "rules must be array" } }),
        );
    };
    if let Err(e) = d.intercept.save(&rules) {
        return io_failed(&e);
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "count": rules.len(), "rules": rules }),
    )
}

/// `DELETE /admin/intercept/rules`.
async fn rules_delete(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    if let Err(e) = d.intercept.clear() {
        return io_failed(&e);
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "count": 0, "rules": [] }),
    )
}

// ------------------------------------------------------------------------- quota / routing

/// `GET /admin/quota` → `accountQuota.snapshot()`.
async fn quota(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    json(StatusCode::OK, &d.accounts.snapshot().await)
}

fn routing_rt(
    d: &P10Deps,
) -> Result<std::sync::Arc<crate::routing::RoutingRuntime>, Box<Response>> {
    d.routing
        .clone()
        .ok_or_else(|| Box::new(crate::p5::unavailable()))
}

/// `GET /admin/routing`: public routing, sticky stats (with sessions), pool snapshot, runtime rows.
async fn routing_get(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let rt = match routing_rt(&d) {
        Ok(rt) => rt,
        Err(r) => return *r,
    };
    let doc = rt.current();
    let (sticky, pool) = tokio::join!(rt.hooks.sticky_stats(&doc), d.scheduler.pool_snapshot());
    let runtime = d.scheduler.account_runtime().await;
    json(
        StatusCode::OK,
        &json!({
            "routing": crate::routing::config::public_routing_config(&doc),
            "sticky": sticky,
            "pool": pool,
            "account_runtime": runtime,
        }),
    )
}

/// `PUT` / `POST /admin/routing`: `applyValidatedRoutingPatch` (the `PUT /api/panel/routing`
/// implementation), answered with the legacy shape.
async fn routing_put(State(state): State<PanelState>, body: Body) -> Response {
    let d = deps_or_return!(state);
    let rt = match routing_rt(&d) {
        Ok(rt) => rt,
        Err(r) => return *r,
    };
    let body = match read_finite_json_body(body, rt.max_body_bytes as usize).await {
        Ok(v) => v,
        Err(e) => return e.into_response(),
    };
    match rt.put(body).await {
        Ok(data) => json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "routing": crate::routing::config::public_routing_config(&rt.current()),
                "applied": data["applied"],
                "routing_version": data["routing_version"],
                "applied_rpm": data.get("applied_rpm").cloned().unwrap_or(Value::Null),
            }),
        ),
        Err(r) => json(status_of(r.status), &r.body),
    }
}

// ------------------------------------------------------------------------- slots

/// `GET /admin/vms`.
async fn vms_list(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let active = d.slots.active_vm_id();
    let vms: Vec<Value> = d
        .slots
        .list()
        .await
        .into_iter()
        .map(|mut v| {
            let is_active =
                active.is_some() && v.get("id").and_then(Value::as_str) == active.as_deref();
            if let Value::Object(m) = &mut v {
                m.insert("active".into(), Value::Bool(is_active));
            }
            v
        })
        .collect();
    let total = vms.len();
    json(
        StatusCode::OK,
        &json!({ "vms": vms, "active_vm": active, "total": total }),
    )
}

/// `GET /admin/vms/:id` (panel-routes.mjs:2820; missing from the inventory, DIFFERENCES P10-02).
async fn vm_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let d = deps_or_return!(state);
    let id = raw_id(&meta);
    let Some(vm) = d.slots.summary(&id).await else {
        return vm_not_found();
    };
    let active = d.slots.active_vm_id().as_deref() == Some(id.as_str());
    json(StatusCode::OK, &json!({ "vm": vm, "active": active }))
}

/// `activateVmSlot(id)`.
async fn activate(d: &P10Deps, id: &str) -> Value {
    d.slots.set_active(id);
    let vm = d.slots.record(id).await.unwrap_or(Value::Null);
    let is_codex = vm2_slot::kind::is_codex_vm(&vm2_slot::json_bridge::from_serde(&vm));
    let pick = |paths: &[&[&str]]| -> Option<Value> {
        paths.iter().find_map(|p| {
            let mut cur = &vm;
            for k in *p {
                cur = cur.get(*k)?;
            }
            truthy(cur).then(|| cur.clone())
        })
    };
    let account_id = if is_codex {
        pick(&[
            &["codex", "chatgpt_account_id"],
            &["codex", "account_id"],
            &["account_uuid"],
        ])
    } else {
        let key = vm2_schedcfg::claude::resolve_account_session_key(&vm);
        (!key.is_empty()).then_some(Value::String(key))
    }
    .unwrap_or_else(|| json!(id));
    let email = if is_codex {
        pick(&[&["codex", "email"], &["email"]])
    } else {
        pick(&[&["email"], &["codex", "email"], &["claude", "email"]])
    }
    .unwrap_or(Value::Null);
    let cred_type = if is_codex {
        pick(&[&["codex", "mode"]])
            .map(|v| to_js_string(&v))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "openai_oauth".to_owned())
    } else {
        let mode = vm
            .pointer("/claude/mode")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default();
        vm2_slot::credentials::normalize_credential_mode(&mode).to_owned()
    };
    let max_rpm = match vm.pointer("/policy/maxRpm") {
        None | Some(Value::Null) => json!(0),
        Some(v) => v.clone(),
    };
    d.accounts.ensure(&json!({
        "account_id": account_id,
        "vm_id": id,
        "email": email,
        "type": cred_type,
        "max_concurrency": pick(&[&["policy", "maxConcurrency"]]).unwrap_or_else(|| json!(2)),
        "max_rpm": max_rpm,
    }));
    json!({ "ok": true, "active_vm": id, "runtime": "docker-container", "kernel": "mixed-os-docker" })
}

/// `POST /admin/vms/:id/activate`.
async fn vm_activate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let d = deps_or_return!(state);
    let id = raw_id(&meta);
    if d.slots.record(&id).await.is_none() {
        return vm_not_found();
    }
    json(StatusCode::OK, &activate(&d, &id).await)
}

/// `POST /admin/vms/:id/deactivate` (`deactivateVmSlot`).
async fn vm_deactivate(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let d = deps_or_return!(state);
    let id = raw_id(&meta);
    if d.slots.record(&id).await.is_none() {
        return vm_not_found();
    }
    if d.slots.active_vm_id().as_deref() == Some(id.as_str()) {
        d.slots.clear_active();
    }
    json(
        StatusCode::OK,
        &json!({ "ok": true, "active_vm": d.slots.active_vm_id() }),
    )
}

/// `POST /admin/vms/:id/probe` (`hop` defaults to true).
async fn vm_probe(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let d = deps_or_return!(state);
    let id = raw_id(&meta);
    let body = read_json_body_or_empty(body, 4096).await;
    let hop = body.get("hop") != Some(&Value::Bool(false));
    match d.probe.probe_one(&id, hop, false).await {
        Err(ProbeFailure { status, body }) => json(status_of(status), &body),
        Ok(data) => {
            let mut o = Map::new();
            o.insert("vm_id".into(), json!(id));
            // `account_uuid: result.data?.account_uuid` (undefined → omitted).
            if let Some(a) = data.get("account_uuid") {
                o.insert("account_uuid".into(), a.clone());
            }
            o.insert("probe".into(), data);
            json(StatusCode::OK, &Value::Object(o))
        }
    }
}

/// `String(x)` of a JS value as `${err}` would print it (objects → `[object Object]`).
fn js_string(v: &Value) -> String {
    match v {
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_string(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        other => to_js_string(other),
    }
}

/// `POST /admin/vms/probe-all` (`hop` defaults to false; `buildProbeAll` with `force: true`).
async fn vm_probe_all(State(state): State<PanelState>, body: Body) -> Response {
    let d = deps_or_return!(state);
    let body = read_json_body_or_empty(body, 4096).await;
    let hop = body.get("hop") == Some(&Value::Bool(true));
    let mut items = Vec::new();
    for s in d.slots.list().await {
        let id = s.get("id").map(to_js_string).unwrap_or_default();
        match d.probe.probe_one(&id, hop, true).await {
            Ok(data) => items.push(data),
            Err(f) => {
                // `const err = one.body?.error || one`; `err?.message || err?.code || String(err || 'probe_failed')`.
                let whole = json!({ "ok": false, "status": f.status, "body": f.body });
                let err = f
                    .body
                    .get("error")
                    .filter(|e| truthy(e))
                    .cloned()
                    .unwrap_or(whole);
                let msg = ["message", "code"]
                    .iter()
                    .find_map(|k| err.get(*k).filter(|v| truthy(v)).cloned())
                    .unwrap_or_else(|| Value::String(js_string(&err)));
                items.push(json!({ "vm_id": id, "ok": false, "error": msg }));
            }
        }
    }
    let total = items.len();
    json(
        StatusCode::OK,
        &ok(json!({ "items": items, "total": total })),
    )
}

/// `Number(x || 0)`.
fn num_or0(v: Option<&Value>) -> f64 {
    match v {
        Some(x) if truthy(x) => to_number(x),
        _ => 0.0,
    }
}

/// `Math.max(0, ...xs)` (NaN poisons, like JS).
fn js_max0(xs: impl Iterator<Item = f64>) -> f64 {
    let mut m = 0.0_f64;
    for x in xs {
        if x.is_nan() || m.is_nan() {
            m = f64::NAN;
        } else if x > m {
            m = x;
        }
    }
    m
}

fn util(a: &Value, window: &str) -> f64 {
    num_or0(
        a.get("unified")
            .and_then(|u| u.get(window))
            .and_then(|w| w.get("utilization")),
    )
}

/// `s + (a.field || 0)` over the accounts.
fn sum(accounts: &[Value], field: &str) -> Value {
    let mut s = 0.0;
    for a in accounts {
        s += num_or0(a.get(field));
    }
    vm2_store::jscompat_local::number_value(s)
}

/// `GET /admin/usage/summary`.
async fn usage_summary(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let snap = d.accounts.snapshot().await;
    let vms = d.slots.list().await;
    let accounts: Vec<Value> = snap
        .get("accounts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let max5 = js_max0(accounts.iter().map(|a| util(a, "5h")));
    let max7 = js_max0(accounts.iter().map(|a| util(a, "7d")));
    let ratio = snap.get("safety_ratio");
    // `x >= undefined` is false; `x >= null` compares with 0.
    let ge = |x: f64| match ratio {
        None => false,
        Some(r) => x >= to_number(r),
    };
    let near = accounts
        .iter()
        .filter(|a| ge(util(a, "5h")) || ge(util(a, "7d")))
        .count();
    let n = vm2_store::jscompat_local::number_value;
    let mut out = Map::new();
    if let Some(r) = ratio {
        out.insert("safety_ratio".into(), r.clone());
    }
    out.insert("vm_count".into(), json!(vms.len()));
    out.insert("account_count".into(), json!(accounts.len()));
    out.insert(
        "totals".into(),
        json!({
            "requests": sum(&accounts, "requests"),
            "tokens_in": sum(&accounts, "tokens_in"),
            "tokens_out": sum(&accounts, "tokens_out"),
            "peak_5h_utilization": n(max5),
            "peak_7d_utilization": n(max7),
            "near_limit_count": near,
        }),
    );
    out.insert("accounts".into(), Value::Array(accounts));
    out.insert("vms".into(), Value::Array(vms));
    json(StatusCode::OK, &Value::Object(out))
}

// ------------------------------------------------------------------------- worker OAuth

/// `GET /admin/vm/oauth` (`oauthStatusWithWorker()` for the active slot).
async fn oauth_status(State(state): State<PanelState>) -> Response {
    let d = deps_or_return!(state);
    let vm_id = d.slots.active_vm_id();
    let health = match &vm_id {
        Some(id) if d.slots.record(id).await.is_some() => d.oauth.health(id).await,
        _ => None,
    };
    let body = match health {
        None => json!({ "ok": false, "vm_id": vm_id, "error": "vm_not_found" }),
        Some(h) => {
            let ok = h.get("ok").is_some_and(truthy);
            let credential = h
                .get("credential")
                .filter(|c| truthy(c))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "ok": ok,
                "vm_id": vm_id,
                "refresh_owner": "go-slot-worker",
                "proxy_required": true,
                "worker": h,
                "credential": credential,
            })
        }
    };
    json(StatusCode::OK, &body)
}

/// `POST /admin/vm/oauth/refresh` (`vm_id` or the active slot).
async fn oauth_refresh(State(state): State<PanelState>, body: Body) -> Response {
    let d = deps_or_return!(state);
    let body = read_json_body_or_empty(body, 4096).await;
    let raw = body
        .get("vm_id")
        .filter(|v| truthy(v))
        .map(to_js_string)
        .or_else(|| d.slots.active_vm_id())
        .unwrap_or_default();
    let id = vm2_store::jscompat_local::js_trim(&raw).to_owned();
    if id.is_empty() || d.slots.record(&id).await.is_none() {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "VM not found" } }),
        );
    }
    let data = d.oauth.refresh(&id).await;
    let status = if data.get("ok").is_some_and(truthy) {
        StatusCode::OK
    } else {
        StatusCode::BAD_GATEWAY
    };
    json(status, &data)
}

// ------------------------------------------------------------------------- cpu profile

/// `POST /api/panel/debug/cpu-profile`: Node's inspector sampler of its main thread has no
/// counterpart in vm2d (DIFFERENCES P10-01) → 410.
async fn cpu_profile() -> Response {
    json(
        StatusCode::GONE,
        &json!({ "ok": false, "error": {
            "code": "cpu_profile_unsupported",
            "message": "CPU 采样是 Node 进程专用的调试接口；Rust 版请在宿主机上用 perf / tokio-console 采样",
        } }),
    )
}

#[cfg(test)]
#[tokio::test]
async fn admin_routing_rejects_overflow_but_accepts_explicit_null() {
    use crate::config::{Env, PanelConfig};
    use crate::routing::{NoRoutingHooks, RoutingRuntime};
    use crate::state::PanelStateBuilder;
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers};
    use std::sync::Arc;
    use tower::ServiceExt as _;

    let tmp = std::env::temp_dir();
    let path = tmp.join(format!("vm2-admin-routing-{}.json", std::process::id()));
    let rt = Arc::new(RoutingRuntime::new(
        path.clone(),
        json!({}),
        Arc::new(NoRoutingHooks),
    ));
    let mut deps = P10Deps::new(&tmp);
    deps.routing = Some(rt.clone());
    let state = PanelStateBuilder::new(
        PanelConfig::from_env(Env::from_pairs([("VM2API_ADMIN_USER", "admin")])),
        Arc::new(MemorySettings::new()),
        Arc::new(MemoryUsers::new()),
        Arc::new(MemorySessions::new()),
    )
    .p10(Arc::new(deps))
    .build();
    let mut router = axum::Router::new();
    for (_, uri, handler) in handlers() {
        if uri == "/admin/routing" {
            router = router.route(uri, handler);
        }
    }
    let app = router.with_state(state);
    for method in ["PUT", "POST"] {
        for (value, status, expected) in [
            ("50000", StatusCode::OK, json!(50000)),
            ("1e400", StatusCode::BAD_REQUEST, json!(50000)),
            ("null", StatusCode::OK, Value::Null),
        ] {
            let body = r#"{"logging":{"debug_body_chars":LIMIT}}"#.replace("LIMIT", value);
            let req = http::Request::builder()
                .method(method)
                .uri("/admin/routing")
                .body(Body::from(body))
                .unwrap();
            let res = app.clone().oneshot(req).await.unwrap();
            assert_eq!(res.status(), status, "{method} {value}");
            let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for doc in [&*rt.current(), &saved] {
                assert_eq!(doc["logging"].get("debug_body_chars"), Some(&expected));
            }
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[cfg(test)]
mod codex_admin_tests {
    use super::*;
    use crate::p10::{AccountQuota, LegacySlots, P10Deps};
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct RecordingAccounts {
        ensured: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl AccountQuota for RecordingAccounts {
        async fn snapshot(&self) -> Value {
            json!({ "accounts": [] })
        }
        fn ensure(&self, info: &Value) {
            self.ensured.lock().unwrap().push(info.clone());
        }
    }

    struct OneCodexSlot {
        vm: Value,
        active: Mutex<Option<String>>,
    }

    #[async_trait]
    impl LegacySlots for OneCodexSlot {
        async fn list(&self) -> Vec<Value> {
            vec![self.vm.clone()]
        }
        async fn summary(&self, id: &str) -> Option<Value> {
            (self.vm.get("id").and_then(Value::as_str) == Some(id)).then(|| self.vm.clone())
        }
        fn active_vm_id(&self) -> Option<String> {
            self.active.lock().unwrap().clone()
        }
        fn set_active(&self, id: &str) {
            *self.active.lock().unwrap() = Some(id.to_owned());
        }
        async fn record(&self, id: &str) -> Option<Value> {
            (self.vm.get("id").and_then(Value::as_str) == Some(id)).then(|| self.vm.clone())
        }
    }

    #[tokio::test]
    async fn activate_codex_slot_uses_codex_account_email_and_mode() {
        let tmp = std::env::temp_dir().join("vm2-panel-p10-codex-activate");
        let accounts = Arc::new(RecordingAccounts::default());
        let slots = Arc::new(OneCodexSlot {
            vm: json!({
                "id": "vm-cx-1",
                "name": "Codex 1",
                "platform": "openai",
                "codex_kernel": true,
                "codex": {
                    "chatgpt_account_id": "acct-chatgpt-42",
                    "email": "codex@example.com",
                    "mode": "openai_oauth",
                },
                "policy": { "maxRpm": 30 },
            }),
            active: Mutex::new(None),
        });
        let mut deps = P10Deps::new(&tmp);
        deps.accounts = accounts.clone();
        deps.slots = slots.clone();

        let res = activate(&deps, "vm-cx-1").await;
        assert_eq!(res["ok"], json!(true));
        assert_eq!(res["active_vm"], json!("vm-cx-1"));
        assert_eq!(slots.active_vm_id().as_deref(), Some("vm-cx-1"));
        let ensured = accounts.ensured.lock().unwrap().clone();
        assert_eq!(ensured.len(), 1);
        assert_eq!(ensured[0]["account_id"], json!("acct-chatgpt-42"));
        assert_eq!(ensured[0]["email"], json!("codex@example.com"));
        assert_eq!(ensured[0]["type"], json!("openai_oauth"));
        assert_eq!(ensured[0]["max_rpm"], json!(30));
    }
}
