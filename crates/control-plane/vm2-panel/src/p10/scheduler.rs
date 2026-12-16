//! `POST /api/panel/scheduler/explain` and `POST /api/panel/scheduler/nodes/:id/unrest`
//! (scheduler-pools-routes.mjs:2032-2350 + `sendSchedulerError` :1431-1448,
//! scheduler-runtime.mjs:349-412 `parseNodeKey` / `inferModelFamily` / `resolveVirtualPoolId`,
//! :580-627 `formatSchedulerError`, resource-owner.mjs:122 `ownerScopeFromApiKey`).
//!
//! The dispatch simulation, the pool access resolution and the node un-rest are the embedded
//! scheduler's / data plane's ([`super::SchedulerControl`]); without it both routes answer Node's
//! "runtime missing" 503. The panel validates the request, resolves the API key, builds the live
//! context and shapes the answer (node names / slot codes / e-mails, order, exclusions, session
//! gate, affinity, prompt policy) exactly like Node.

use super::pools::{LiveCtx, build_live_ctx};
use super::{P10Deps, SchedulerFailure};
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::{HeaderValue, StatusCode};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_store::jscompat_local::{js_trim, number_value, to_js_string, to_number, truthy};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Post, "/api/panel/scheduler/explain", post(explain)),
        (
            Method::Post,
            "/api/panel/scheduler/nodes/:id/unrest",
            post(unrest),
        ),
    ]
}

/// `sendSchedulerError(res, err, fallbackCode)` over `formatSchedulerError(err)`.
pub fn scheduler_error(err: &SchedulerFailure, fallback: &str) -> Response {
    let (status, code, message, retry, explain) = match err {
        SchedulerFailure::Unavailable(message) => (
            503,
            "scheduler_unavailable".to_owned(),
            message.clone(),
            Some(1.0),
            None,
        ),
        SchedulerFailure::Api {
            status,
            code,
            message,
            retry_after_sec,
            explain,
        } => (
            if *status == 0 { 503 } else { *status },
            if code.is_empty() {
                "scheduler_error".to_owned()
            } else {
                code.clone()
            },
            if message.is_empty() {
                "scheduler request rejected".to_owned()
            } else {
                message.clone()
            },
            *retry_after_sec,
            explain.as_deref().filter(|e| truthy(e)).cloned(),
        ),
    };
    let mut e = Map::new();
    e.insert(
        "code".into(),
        json!(if code.is_empty() { fallback } else { &code }),
    );
    e.insert("message".into(), json!(message));
    if let Some(r) = retry {
        e.insert("retry_after_sec".into(), number_value(r));
    }
    if let Some(x) = explain {
        e.insert("explain".into(), x);
    }
    let mut res = json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
        &json!({ "ok": false, "error": e }),
    );
    if let Some(r) = retry {
        if let Ok(v) = HeaderValue::from_str(&to_js_string(&number_value(r))) {
            res.headers_mut().insert(http::header::RETRY_AFTER, v);
        }
    }
    res
}

fn runtime_missing() -> Response {
    scheduler_error(
        &SchedulerFailure::Unavailable("scheduler runtime is not available".into()),
        "scheduler_error",
    )
}

/// `parseNodeKey(nodeKey)` → `(node_type, node_id)`.
pub fn parse_node_key(raw: &str) -> Option<(String, String)> {
    let raw = js_trim(raw);
    let idx = raw.find(':')?;
    if idx == 0 || idx == raw.len() - 1 {
        return None;
    }
    Some((
        js_trim(&raw[..idx]).to_owned(),
        js_trim(&raw[idx + 1..]).to_owned(),
    ))
}

/// `inferModelFamily(model, protocol)`.
pub fn infer_model_family(model: &str, protocol: &str) -> &'static str {
    let lower = js_trim(model).to_lowercase();
    let m = lower.strip_prefix("models/").unwrap_or(&lower);
    if !m.is_empty() {
        if m.starts_with("ag-") {
            return "gemini";
        }
        if m.starts_with("claude") {
            return "claude";
        }
        if ["gemini", "imagen", "veo", "gemma"]
            .iter()
            .any(|p| m.starts_with(p))
        {
            return "gemini";
        }
        let o_series = m.len() >= 2
            && m.starts_with('o')
            && matches!(m.as_bytes()[1], b'1' | b'3' | b'4')
            && (m.len() == 2 || m.as_bytes()[2] == b'-');
        if m.starts_with("gpt-") || m.starts_with("chatgpt-") || m.starts_with("codex") || o_series
        {
            return "openai";
        }
    }
    let p = js_trim(protocol).to_lowercase();
    if p.starts_with("anthropic") || p.starts_with("claude") || p == "messages" {
        return "claude";
    }
    if p.starts_with("openai")
        || p.starts_with("codex")
        || matches!(p.as_str(), "responses" | "chat" | "images" | "search")
    {
        return "openai";
    }
    if p.starts_with("google") || p.starts_with("gemini") {
        return "gemini";
    }
    "other"
}

/// `resolveVirtualPoolId({ modelFamily, provider })`.
pub fn resolve_virtual_pool_id(model_family: &str, provider: &str) -> &'static str {
    match js_trim(provider).to_lowercase().as_str() {
        "anthropic" | "claude" => return "__virtual_claude__",
        "openai" | "codex" => return "__virtual_codex__",
        "google" | "gemini" => return "__virtual_gemini__",
        "api" | "api_custom" => return "__virtual_api__",
        _ => {}
    }
    match model_family {
        "claude" => "__virtual_claude__",
        "openai" => "__virtual_codex__",
        "gemini" => "__virtual_gemini__",
        _ => "__virtual_all__",
    }
}

/// `ownerScopeFromApiKey(record, { apiKeyKind })` (no owner role passed by the route).
pub fn owner_scope(record: Option<&Value>, kind: &str) -> Value {
    let platform = json!({ "type": "platform" });
    if kind == "master" {
        return platform;
    }
    let owner = |v: Option<&Value>| crate::handlers::keyscope::normalize_owner_id(v);
    if let Some(o) = owner(record.and_then(|r| r.get("owner_id"))) {
        return json!({ "type": "user", "userId": o });
    }
    let tier = record
        .and_then(|r| r.get("permission_tier"))
        .filter(|v| !v.is_null())
        .map(to_js_string)
        .unwrap_or_default();
    let tier = js_trim(&tier).to_lowercase();
    match owner(record.and_then(|r| r.get("user_id"))) {
        None if tier == "tenant" => json!({ "type": "none" }),
        None => platform,
        Some(u) => json!({ "type": "user", "userId": u }),
    }
}

/// `String(x).trim()` of a truthy body field (`body?.x ? String(body.x).trim() : fallback`).
fn opt_trim(body: &Value, k: &str) -> Option<String> {
    body.get(k)
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_owned())
}

/// `nodeMetaOf(nodeKey)` → `{ name, slot_code, email }`.
fn node_meta(ctx: &LiveCtx, nk: &Value) -> (Value, Value, Value) {
    let raw = if nk.is_null() {
        String::new()
    } else {
        to_js_string(nk)
    };
    let Some((t, id)) = parse_node_key(&raw) else {
        return (nk.clone(), Value::Null, Value::Null);
    };
    let ident: Option<&Value> = ctx.slot_identities.as_ref().and_then(|m| m.get(&id));
    let first = |vals: &[Option<&Value>]| -> Value {
        vals.iter()
            .flatten()
            .find(|v| truthy(v))
            .map(|v| (*v).clone())
            .unwrap_or(Value::Null)
    };
    let at = |v: Option<&Value>, path: &[&str]| -> Option<Value> {
        let mut cur = v?;
        for k in path {
            cur = cur.get(*k)?;
        }
        Some(cur.clone())
    };
    let ident_slot = at(ident, &["slot_code"]);
    let ident_email = at(ident, &["email"]);
    if t == "claude_vm" || t == "codex_vm" {
        let vm = ctx.vm_by_id.get(&id);
        let email = first(&[
            at(vm, &["email"]).as_ref(),
            at(vm, &["claude", "email"]).as_ref(),
            at(vm, &["codex", "email"]).as_ref(),
            ident_email.as_ref(),
        ]);
        let name = first(&[at(vm, &["name"]).as_ref(), Some(&email)]);
        return (
            if name.is_null() { json!(id) } else { name },
            first(&[ident_slot.as_ref(), at(vm, &["slot_code"]).as_ref()]),
            email,
        );
    }
    if t == "gemini_env" {
        let env = ctx.gemini_by_id.get(&id);
        let pref = ctx.gemini_prefs.get(&id).filter(|p| truthy(p));
        let email = first(&[
            at(env, &["email"]).as_ref(),
            at(env, &["account", "email"]).as_ref(),
            at(env, &["account", "principal_email"]).as_ref(),
            at(env, &["computer_profile", "account", "principal_email"]).as_ref(),
            ident_email.as_ref(),
        ]);
        let name = first(&[
            at(pref, &["display_name"]).as_ref(),
            at(env, &["name"]).as_ref(),
            Some(&email),
        ]);
        return (
            if name.is_null() { json!(id) } else { name },
            first(&[
                ident_slot.as_ref(),
                at(env, &["slot_code"]).as_ref(),
                at(pref, &["slot_code"]).as_ref(),
            ]),
            email,
        );
    }
    if t == "api_endpoint" {
        let name = ctx
            .ep_by_id
            .get(&id)
            .and_then(|e| e.get("name"))
            .filter(|v| truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(id));
        return (name, Value::Null, Value::Null);
    }
    (
        json!(id),
        first(&[ident_slot.as_ref()]),
        first(&[ident_email.as_ref()]),
    )
}

fn deps2(state: &PanelState) -> Option<(Arc<crate::p7::P7Deps>, Arc<P10Deps>)> {
    Some((state.p7.clone()?, state.p10.clone()?))
}

fn empty_explain(origin: Value, code: Value, message: Value) -> Response {
    json(
        StatusCode::OK,
        &ok(json!({
            "origin_pool_id": origin,
            "resolved_pool_id": null,
            "resolved_pool_name": null,
            "fallback_chain": [],
            "selected_node": null,
            "order": [],
            "excluded": [],
            "error": { "code": code, "message": message },
        })),
    )
}

/// `POST /api/panel/scheduler/explain` (body ≤ 64 KiB, unreadable → `{}`).
async fn explain(State(state): State<PanelState>, body: Body) -> Response {
    let Some((p7, d)) = deps2(&state) else {
        return crate::response::internal_error();
    };
    let Some(ctl) = d.scheduler_control.clone() else {
        return runtime_missing();
    };
    let body = read_json_body_or_empty(body, 64 * 1024).await;
    let model = opt_trim(&body, "model").unwrap_or_default();
    if model.is_empty() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "missing_model", "message": "model 不能为空" } }),
        );
    }
    let key_id = opt_trim(&body, "api_key_id").unwrap_or_default();
    let raw_key = opt_trim(&body, "api_key").unwrap_or_default();
    let not_found = |m: &str| {
        json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "api_key_not_found", "message": m } }),
        )
    };
    let (record, kind) = if !key_id.is_empty() {
        match ctl.api_key_by_id(&key_id).await {
            Some(r) => (Some(r), "managed"),
            None => return not_found("API 密钥不存在"),
        }
    } else if !raw_key.is_empty() {
        match ctl.authenticate_key(&raw_key).await {
            Some(r) => (Some(r), "managed"),
            None => return not_found("API 密钥无效或不存在"),
        }
    } else {
        (None, "master")
    };
    let requested = opt_trim(&body, "pool_id").filter(|s| !s.is_empty());
    let ctx = match build_live_ctx(&d, &p7.store, state.now()).await {
        Ok(c) => c,
        Err(_) => return crate::response::internal_error(),
    };
    let scope = owner_scope(record.as_ref(), kind);
    let mut access = Value::Null;
    if record.is_some() || requested.is_some() {
        access = ctl
            .pool_access(record.as_ref(), kind, requested.as_deref(), &model, &scope)
            .await;
        if !access.get("ok").is_some_and(truthy) {
            let origin = requested
                .clone()
                .map(Value::String)
                .or_else(|| {
                    record
                        .as_ref()
                        .and_then(|r| r.get("default_pool_id"))
                        .filter(|v| truthy(v))
                        .cloned()
                })
                .unwrap_or(Value::Null);
            let code = access
                .get("code")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("pool_unavailable"));
            let message = access
                .get("message")
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or(json!("分组池不可用"));
            return empty_explain(origin, code, message);
        }
    }
    let protocol = body
        .get("protocol")
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_owned())
        .unwrap_or_default();
    let family = infer_model_family(&model, &protocol);
    let provider = body
        .get("provider")
        .filter(|v| truthy(v))
        .map(to_js_string)
        .unwrap_or_default();
    let origin_pool_id = access
        .pointer("/originPool/id")
        .filter(|v| truthy(v))
        .cloned()
        .or_else(|| requested.clone().map(Value::String))
        .unwrap_or_else(|| json!(resolve_virtual_pool_id(family, &provider)));
    let session_id = opt_trim(&body, "session_id");
    let req = json!({
        "originPoolId": origin_pool_id,
        "poolAccess": if access.is_null() { Value::Null } else { access.clone() },
        "apiKeyRecord": record.clone().unwrap_or(Value::Null),
        "apiKeyKind": kind,
        "ownerScope": scope,
        "model": model,
        "modelFamily": family,
        "protocol": protocol,
        "machineId": opt_trim(&body, "machine_id"),
        "sessionId": session_id,
        "parentSessionId": opt_trim(&body, "parent_session_id"),
    });
    let rust = match ctl.explain_dispatch(&req).await {
        Ok(v) => v,
        Err(SchedulerFailure::Api {
            status: 400 | 403 | 404,
            code,
            message,
            ..
        }) => {
            return empty_explain(origin_pool_id, json!(code), json!(message));
        }
        Err(e) => return scheduler_error(&e, "explain_failed"),
    };
    let exp = rust
        .get("explain")
        .filter(|v| truthy(v))
        .cloned()
        .unwrap_or(json!({}));
    // `slotRegistry.resolveSlotIdentity(id)` for every node the answer names.
    let mut ctx = ctx;
    let mut ids: Vec<String> = Vec::new();
    let named = rust
        .pointer("/selected_node/node_key")
        .into_iter()
        .chain(
            exp.get("order")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|o| o.get("node")),
        )
        .chain(
            exp.get("excluded")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|o| o.get("node")),
        );
    for nk in named {
        if let Some((_, id)) = parse_node_key(&to_js_string(nk)) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ctx.slot_identities = d.pool_live.slot_identities(&ids).await;
    let ctx = ctx;
    let ev = |k: &str| exp.get(k);
    let resolved_id = rust
        .get("resolved_pool_id")
        .filter(|v| truthy(v))
        .or_else(|| ev("resolved_pool_id").filter(|v| truthy(v)))
        .cloned()
        .unwrap_or_else(|| origin_pool_id.clone());
    let resolved_pool = if truthy(&resolved_id) {
        p7.store
            .scheduler_pools()
            .get(&to_js_string(&resolved_id))
            .await
            .ok()
            .flatten()
    } else {
        None
    };
    let affinity = ev("affinity").filter(|v| truthy(v));
    let selected = rust.get("selected_node").filter(|v| truthy(v));
    let sel_key = selected
        .and_then(|s| s.get("node_key"))
        .filter(|v| truthy(v))
        .or_else(|| {
            affinity
                .and_then(|a| a.get("selected_node"))
                .filter(|v| truthy(v))
        })
        .cloned();
    let selected_node = selected.map(|s| {
        let (name, slot, email) = node_meta(&ctx, s.get("node_key").unwrap_or(&Value::Null));
        let mut o = s.as_object().cloned().unwrap_or_default();
        o.insert("name".into(), name);
        o.insert("slot_code".into(), slot);
        o.insert("email".into(), email);
        o.insert(
            "stood_in".into(),
            json!(rust.get("stood_in").is_some_and(truthy)),
        );
        Value::Object(o)
    });
    let role_by_key: std::collections::HashMap<String, Value> = resolved_pool
        .as_ref()
        .map(|p| {
            p.members
                .iter()
                .map(|m| {
                    (
                        format!("{}:{}", m.node_type, m.node_id),
                        json!(if m.member_role.is_empty() {
                            "active"
                        } else {
                            &m.member_role
                        }),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let num0 = |v: Option<&Value>| {
        let x = v.map_or(f64::NAN, to_number);
        if x.is_nan() { 0.0 } else { x }
    };
    let order: Vec<Value> = ev("order")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|o| {
            let node = o.get("node").cloned().unwrap_or(Value::Null);
            let node_s = if node.is_null() {
                String::new()
            } else {
                to_js_string(&node)
            };
            let parsed = parse_node_key(&node_s);
            let (name, slot, email) = node_meta(&ctx, &node);
            let max_conc = num0(o.get("max_conc"));
            let in_flight = num0(o.get("in_flight"));
            let live = ctx.live_nodes.get(&node_s);
            let role = o
                .get("member_role")
                .filter(|v| truthy(v))
                .cloned()
                .or_else(|| role_by_key.get(&node_s).cloned())
                .unwrap_or(json!("active"));
            let restricted = match o.get("restricted").filter(|v| !v.is_null()) {
                Some(v) => truthy(v),
                None => live.and_then(|l| l.get("restricted")).is_some_and(truthy),
            };
            let raw_reasons = o
                .get("restrict_reasons")
                .filter(|v| v.is_array())
                .or_else(|| {
                    live.and_then(|l| l.get("restrict_reasons"))
                        .filter(|v| v.is_array())
                });
            let reasons = json!(super::pools::attribute_saturation(
                raw_reasons,
                live.or(Some(o)),
            ));
            let bps = if max_conc > 0.0 {
                (in_flight * 10_000.0 / max_conc).round()
            } else {
                0.0
            };
            let mut m = Map::new();
            m.insert("node_key".into(), node.clone());
            m.insert("node".into(), node.clone());
            m.insert("member_role".into(), role);
            m.insert("restricted".into(), json!(restricted));
            m.insert("restrict_reasons".into(), reasons);
            if let Some((t, id)) = &parsed {
                m.insert("node_type".into(), json!(t));
                m.insert("node_id".into(), json!(id));
            }
            m.insert("name".into(), name);
            m.insert("slot_code".into(), slot);
            m.insert("email".into(), email);
            for (k, src) in [
                ("effective_weight_tier", "tier"),
                ("tier", "tier"),
                ("sub_weight", "sub_weight"),
                ("sub_bucket", "sub_bucket"),
            ] {
                if let Some(v) = o.get(src) {
                    m.insert(k.into(), v.clone());
                }
            }
            m.insert("inflight".into(), number_value(in_flight));
            m.insert("in_flight".into(), number_value(in_flight));
            m.insert("max_concurrency".into(), number_value(max_conc));
            m.insert("max_conc".into(), number_value(max_conc));
            for k in ["active_sessions", "max_sessions"] {
                if let Some(v) = o.get(k) {
                    m.insert(k.into(), v.clone());
                }
            }
            m.insert("load_ratio_bps".into(), number_value(bps));
            m.insert(
                "sink_seq".into(),
                json!(if o.get("sunk").is_some_and(truthy) {
                    1
                } else {
                    0
                }),
            );
            m.insert("sunk".into(), json!(o.get("sunk").is_some_and(truthy)));
            m.insert(
                "selected".into(),
                json!(sel_key.as_ref().is_some_and(|k| truthy(k) && *k == node)),
            );
            Value::Object(m)
        })
        .collect();
    let excluded: Vec<Value> = ev("excluded")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|x| {
            let node = x.get("node").cloned().unwrap_or(Value::Null);
            let mut m = Map::new();
            m.insert("node_key".into(), node.clone());
            m.insert("node".into(), node.clone());
            m.insert("name".into(), node_meta(&ctx, &node).0);
            if let Some(v) = x.get("pool_id") {
                m.insert("pool_id".into(), v.clone());
            }
            if let Some(v) = x.get("reason") {
                m.insert("reason".into(), v.clone());
            }
            m.insert(
                "detail".into(),
                x.get("detail")
                    .filter(|v| truthy(v))
                    .cloned()
                    .unwrap_or(json!("")),
            );
            Value::Object(m)
        })
        .collect();
    let gate = ev("session_gate");
    let gv = |k: &str| gate.and_then(|g| g.get(k));
    let busy = gv("busy_at_peek").is_some_and(truthy);
    let depth = num0(gv("queue_depth_at_peek").filter(|v| truthy(v)));
    let gate_key = match &session_id {
        Some(s) => json!(format!("{}:{family}:{s}", to_js_string(&origin_pool_id))),
        None => Value::Null,
    };
    let prompt = rust
        .get("prompt_policy")
        .filter(|v| truthy(v))
        .or_else(|| ev("prompt_policy").filter(|v| truthy(v)));
    let pv = |k: &str| prompt.and_then(|p| p.get(k));
    let nn = |v: Option<&Value>| v.filter(|x| !x.is_null()).cloned().unwrap_or(Value::Null);
    let prompt_policy = prompt.map(|_| {
        let mut m = Map::new();
        if let Some(v) = pv("mode") {
            m.insert("mode".into(), v.clone());
        }
        m.insert("preset".into(), nn(pv("preset")));
        m.insert("text".into(), nn(pv("text")));
        m.insert(
            "client_system_policy".into(),
            nn(pv("client_system_policy")),
        );
        if let Some(v) = pv("source") {
            m.insert("source".into(), v.clone());
        }
        m.insert(
            "applies".into(),
            json!(pv("source").and_then(Value::as_str) != Some("provider_exempt")),
        );
        Value::Object(m)
    });
    let affinity_view = affinity.map(|a| {
        let av = |k: &str| a.get(k);
        json!({
            "why": nn(av("why")),
            "target_node_key": av("selected_node").filter(|v| !v.is_null()).or_else(|| av("machine_home_node")).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            "machine_home_node": nn(av("machine_home_node")),
            "selected_node": nn(av("selected_node")),
            "machine_id_present": av("machine_id_present").is_some_and(truthy),
            "session_id_source": nn(av("session_id_source")),
            "stood_in": rust.get("stood_in").filter(|v| !v.is_null()).or_else(|| av("stood_in")).is_some_and(truthy),
            "preserve_machine_home": rust.get("preserve_machine_home").filter(|v| !v.is_null()).or_else(|| av("preserve_machine_home")).is_some_and(truthy),
            "notes": av("notes").and_then(Value::as_array).into_iter().flatten().map(|n| {
                let mut m = Map::new();
                if let Some(v) = n.get("why") { m.insert("why".into(), v.clone()); }
                if let Some(v) = n.get("node") {
                    m.insert("node_key".into(), v.clone());
                    m.insert("node".into(), v.clone());
                }
                Value::Object(m)
            }).collect::<Vec<_>>(),
        })
    });
    let error = if rust.get("ok") == Some(&Value::Bool(false)) {
        let code = rust
            .get("error_code")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_else(|| "pool_exhausted".into());
        json!({ "code": code, "message": format!("调度模拟无可用节点 ({code})") })
    } else {
        Value::Null
    };
    let pool_name = resolved_pool
        .as_ref()
        .filter(|p| !p.name.is_empty())
        .map(|p| json!(p.name))
        .unwrap_or_else(|| resolved_id.clone());
    let payload = json!({
        "origin_pool_id": ev("origin_pool_id").filter(|v| truthy(v)).cloned().unwrap_or_else(|| origin_pool_id.clone()),
        "resolved_pool_id": resolved_id,
        "resolved_pool_name": pool_name,
        "fallback_chain": ev("fallback_chain").filter(|v| v.is_array()).cloned().unwrap_or(json!([])),
        "jev_profile": resolved_pool.as_ref().filter(|p| !p.jev_profile.is_empty()).map_or(json!("inherit_global"), |p| json!(p.jev_profile)),
        "config_version": ev("config_version").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| ctl.config_version()),
        "decide_us": ev("decide_us").filter(|v| !v.is_null()).cloned().unwrap_or(json!(0)),
        "session_gate": {
            "key": gate_key,
            "held": busy,
            "queue_depth": number_value(depth),
            "queue_max": resolved_pool.as_ref().map_or(json!(16), |p| json!(p.session_queue_max)),
            "would_wait": busy,
            "busy_at_peek": busy,
            "queue_depth_at_peek": number_value(depth),
            "wait_ms": number_value(num0(gv("wait_ms").filter(|v| truthy(v)))),
        },
        "selected_node": selected_node,
        "affinity": affinity_view,
        "prompt_policy": prompt_policy,
        "order": order,
        "excluded": excluded,
        "error": error,
    });
    json(StatusCode::OK, &ok(payload))
}

/// `POST /api/panel/scheduler/nodes/:nodeKey/unrest` (`{ model_scope? }`, 16 KiB).
async fn unrest(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(d) = state.p10.clone() else {
        return crate::response::internal_error();
    };
    let Some(ctl) = d.scheduler_control.clone() else {
        return runtime_missing();
    };
    let Some(seg) =
        crate::jscompat_local::decode_uri_component(meta.path.split('/').nth(5).unwrap_or(""))
    else {
        return crate::response::internal_error();
    };
    let node_key = js_trim(&seg).to_owned();
    if parse_node_key(&node_key).is_none() {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "code": "invalid_node_key", "message": "node_key 格式应为 <node_type>:<node_id>" } }),
        );
    }
    let body = read_json_body_or_empty(body, 16 * 1024).await;
    match ctl
        .unrest_node(&node_key, opt_trim(&body, "model_scope"))
        .await
    {
        Ok(r) => {
            d.pool_cache.invalidate_namespace("panel");
            let n0 = |k: &str| {
                let x = r.get(k).map_or(f64::NAN, to_number);
                number_value(if x.is_nan() { 0.0 } else { x })
            };
            json(
                StatusCode::OK,
                &ok(json!({
                    "unrested": true,
                    "node_key": node_key,
                    "cleared_cooldowns": n0("cleared_cooldowns"),
                    "sink_cleared": r.get("sink_cleared").is_some_and(truthy),
                    "db_cleared": n0("db_cleared"),
                })),
            )
        }
        Err(e) => scheduler_error(&e, "unrest_failed"),
    }
}
