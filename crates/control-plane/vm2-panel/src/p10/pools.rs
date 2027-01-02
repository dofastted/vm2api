use super::{P10Deps, PoolLive};
use crate::body::read_json_body_or_empty;
use crate::handlers::RequestMeta;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::send_cached_json;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get, patch, post, put};
use http::StatusCode;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use vm2_store::error::StoreError;
use vm2_store::jscompat_local::{js_trim, number_value, to_js_string, to_number, truthy};
use vm2_store::repos::scheduler_pools::{
    SchedulerPool, default_system_prompt_mode_for_provider, is_prompt_locked_provider,
    normalize_service_tier_policy, slugify_pool_name,
};

mod input;
mod members;

pub use input::{normalize_member_list, validate_fallback_chain, validate_pool_input};
pub use members::{attribute_saturation, enrich_member, enrich_pool_view, find_account_in};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/pools", get(pools_list)),
        (Method::Post, "/api/panel/pools", post(pool_create)),
        (
            Method::Post,
            "/api/panel/pools/presets/reset",
            post(pool_presets_reset),
        ),
        (Method::Get, "/api/panel/pools/:id", get(pool_get)),
        (Method::Patch, "/api/panel/pools/:id", patch(pool_patch)),
        (
            Method::Put,
            "/api/panel/pools/:id/members",
            put(pool_members),
        ),
    ]
}

fn num(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, to_number)
}

fn nn(v: Option<&Value>) -> Option<&Value> {
    v.filter(|x| !x.is_null())
}

fn num_or(v: Option<&Value>, fallback: f64) -> f64 {
    let x = num(v);
    if x == 0.0 || x.is_nan() { fallback } else { x }
}

fn n(x: f64) -> Value {
    number_value(x)
}

fn at<'a>(v: Option<&'a Value>, path: &[&str]) -> Option<&'a Value> {
    let mut cur = v?;
    for k in path {
        cur = cur.as_object()?.get(*k)?;
    }
    Some(cur)
}

fn first_truthy(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .flatten()
        .find(|v| truthy(v))
        .map(|v| (*v).clone())
        .unwrap_or(Value::Null)
}

fn js_str(v: &Value) -> String {
    match v {
        Value::Object(_) => "[object Object]".into(),
        Value::Array(a) => a
            .iter()
            .map(|x| {
                if x.is_null() {
                    String::new()
                } else {
                    js_str(x)
                }
            })
            .collect::<Vec<_>>()
            .join(","),
        other => to_js_string(other),
    }
}

#[derive(Clone, Debug)]
pub struct PoolErr {
    pub status: Option<u16>,
    pub code: String,
    pub message: String,
    pub conflicting_pools: Option<Box<Value>>,
}

fn bad(code: &str, message: impl Into<String>) -> PoolErr {
    PoolErr {
        status: Some(400),
        code: code.into(),
        message: message.into(),
        conflicting_pools: None,
    }
}

impl From<StoreError> for PoolErr {
    fn from(e: StoreError) -> Self {
        PoolErr {
            status: None,
            code: e.code().unwrap_or("").to_owned(),
            message: e.to_string(),
            conflicting_pools: None,
        }
    }
}

fn pool_failure(e: &PoolErr, fallback: &str) -> Response {
    let status = e.status.unwrap_or(match e.code.as_str() {
        "pool_not_found" | "vm_pool_not_found" => 404,
        "scheduler_pool_name_taken" | "scheduler_pool_slug_taken" | "scheduler_pool_in_use" => 409,
        _ => 400,
    });
    let mut err = Map::new();
    err.insert("message".into(), json!(e.message));
    err.insert(
        "code".into(),
        json!(if e.code.is_empty() { fallback } else { &e.code }),
    );
    if let Some(c) = &e.conflicting_pools {
        err.insert("conflicting_pools".into(), (**c).clone());
    }
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        &json!({ "ok": false, "error": err }),
    )
}

fn pool_not_found() -> Response {
    json(
        StatusCode::NOT_FOUND,
        &json!({ "ok": false, "error": { "code": "pool_not_found", "message": "分组池不存在" } }),
    )
}

fn as_js(v: &Value) -> vm2_slot::jscompat_local::json::JsValue {
    vm2_slot::json_bridge::from_serde(v)
}

fn is_codex_vm(vm: &Value) -> bool {
    vm2_slot::kind::is_codex_vm(&as_js(vm))
}

fn kernel_dataplane(vm: &Value, routing: &Value) -> Value {
    vm2_slot::engine::resolve_kernel_dataplane(&as_js(vm), &as_js(routing))
        .map_or(Value::Null, |s| json!(s))
}

pub fn runtime_kind_of_vm(vm: Option<&Value>, routing: &Value) -> Value {
    let Some(vm) = vm else {
        return Value::Null;
    };
    if is_codex_vm(vm) {
        return json!("codex");
    }
    if let Some(k) = vm.get("runtime_kind").and_then(Value::as_str) {
        if k == "crag" || k == "cli-node" {
            return json!(k);
        }
    }
    if at(Some(vm), &["kernel_installation", "kernel"]).and_then(Value::as_str) == Some("crag")
        || at(Some(vm), &["runtime", "runtime_variant"]).and_then(Value::as_str) == Some("crag-v2")
    {
        return json!("crag");
    }
    if kernel_dataplane(vm, routing).as_str() == Some("crag") {
        return json!("crag");
    }
    json!("cli-node")
}

pub fn evaluate_member_conflicts(
    target: &Value,
    members: &[Value],
    all: &[Value],
    vm_by_id: &HashMap<String, Value>,
    routing: &Value,
) -> Result<Vec<Value>, PoolErr> {
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let not_false = |v: Option<&Value>| v != Some(&Value::Bool(false));
    let target_id = str_of(target, "id");
    let mut warnings = Vec::new();
    for cand in members.iter().filter(|m| not_false(m.get("enabled"))) {
        let (ct, ci) = (str_of(cand, "node_type"), str_of(cand, "node_id"));
        let holders: Vec<&Value> = all
            .iter()
            .filter(|p| {
                str_of(p, "id") != target_id
                    && p.get("members")
                        .and_then(Value::as_array)
                        .is_some_and(|ms| {
                            ms.iter().any(|m| {
                                not_false(m.get("enabled"))
                                    && str_of(m, "node_type") == ct
                                    && str_of(m, "node_id") == ci
                            })
                        })
            })
            .collect();
        if holders.is_empty() {
            continue;
        }
        let names = |ps: &[&Value]| {
            ps.iter()
                .map(|p| str_of(p, "name"))
                .collect::<Vec<_>>()
                .join("、")
        };
        let ids = |ps: &[&Value]| {
            json!(
                ps.iter()
                    .map(|p| p.get("id").cloned().unwrap_or(Value::Null))
                    .collect::<Vec<_>>()
            )
        };
        if target.get("exclusive_members").is_some_and(truthy) {
            let mut e = bad(
                "exclusive_member_conflict",
                format!(
                    "本池已开启成员独占（exclusive_members），节点 {ct}:{ci} 已属于其他池：{}",
                    names(&holders)
                ),
            );
            e.conflicting_pools = Some(Box::new(ids(&holders)));
            return Err(e);
        }
        let exclusive: Vec<&Value> = holders
            .iter()
            .copied()
            .filter(|p| p.get("exclusive_members").is_some_and(truthy))
            .collect();
        if !exclusive.is_empty() {
            let mut e = bad(
                "exclusive_member_conflict",
                format!("节点 {ct}:{ci} 已被独占池占用：{}", names(&exclusive)),
            );
            e.conflicting_pools = Some(Box::new(ids(&exclusive)));
            return Err(e);
        }
        let target_scope = str_of(target, "provider_scope");
        if ct == "claude_vm"
            && not_false(target.get("enabled"))
            && !is_prompt_locked_provider(&target_scope)
        {
            let mode = str_of(target, "system_prompt_mode");
            let conflicts: Vec<&Value> = holders
                .iter()
                .copied()
                .filter(|p| {
                    not_false(p.get("enabled"))
                        && !is_prompt_locked_provider(&str_of(p, "provider_scope"))
                        && str_of(p, "system_prompt_mode") != mode
                })
                .collect();
            if !conflicts.is_empty() {
                let summary: Vec<Value> = conflicts
                    .iter()
                    .map(|p| {
                        json!({
                            "id": p.get("id").cloned().unwrap_or(Value::Null),
                            "name": p.get("name").cloned().unwrap_or(Value::Null),
                            "system_prompt_mode": p.get("system_prompt_mode").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                let kind = runtime_kind_of_vm(vm_by_id.get(&ci), routing);
                if kind.as_str() != Some("crag") {
                    let mut e = bad(
                        "cli_node_prompt_conflict",
                        format!(
                            "旧式 cli-node 槽位 {ci} 禁止同时加入不同 System Prompt 模式的启用池（冲突池：{}）",
                            names(&conflicts)
                        ),
                    );
                    e.conflicting_pools = Some(Box::new(Value::Array(summary)));
                    return Err(e);
                }
                let listed = conflicts
                    .iter()
                    .map(|p| format!("{}:{}", str_of(p, "name"), str_of(p, "system_prompt_mode")))
                    .collect::<Vec<_>>()
                    .join("、");
                warnings.push(json!({
                    "code": "crag_cross_prompt",
                    "node_type": ct,
                    "node_id": ci,
                    "conflicting_pools": summary,
                    "message": format!("风控警告：Anthropic CRAG VM {ci} 同时属于不同 Prompt 模式池（{listed}），已按 D1 允许复用"),
                }));
            }
        }
    }
    Ok(warnings)
}

fn is_zero_inject(pool: &Value) -> bool {
    pool.get("system_prompt_mode")
        .and_then(Value::as_str)
        .is_some_and(|mode| mode.eq_ignore_ascii_case("zero_inject"))
}

/// Includes disabled members entering zero-inject so enabling one later needs no second check.
fn slots_entering_zero_inject(
    existing: Option<&Value>,
    target: &Value,
    members: &[Value],
) -> Vec<String> {
    if !is_zero_inject(target) {
        return Vec::new();
    }
    let claude_ids = |list: &[Value]| -> Vec<String> {
        list.iter()
            .filter(|m| m.get("node_type").and_then(Value::as_str) == Some("claude_vm"))
            .filter_map(|m| m.get("node_id").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    };
    let known = existing
        .filter(|pool| is_zero_inject(pool))
        .and_then(|pool| pool.get("members").and_then(Value::as_array))
        .map(|list| claude_ids(list))
        .unwrap_or_default();
    let mut entering = claude_ids(members);
    entering.retain(|id| !known.contains(id));
    entering
}

#[allow(clippy::too_many_arguments)]
async fn evaluate_pool_risk_guards(
    p7: &crate::p7::P7Deps,
    existing: Option<&Value>,
    target: &Value,
    members: &[Value],
    vm_by_id: &HashMap<String, Value>,
    routing: &Value,
    now_ms: i64,
    confirm_legacy_persona_switch: bool,
) -> Result<Vec<Value>, PoolErr> {
    let str_of = |p: &Value, k: &str| p.get(k).map(to_js_string).unwrap_or_default();
    let not_false = |v: Option<&Value>| v != Some(&Value::Bool(false));
    let mut warnings = Vec::new();
    let pool_id = str_of(target, "id");
    let pool_name = str_of(target, "name");
    let target_is_zero = is_zero_inject(target);

    if target_is_zero
        && str_of(target, "session_overflow_policy").eq_ignore_ascii_case("spill_immediately")
    {
        warnings.push(json!({
            "code": "zero_inject_spill_immediately",
            "message": "风险提示：零注入池建议将 session_overflow_policy 设为 wait_then_spill 且 session_busy_wait_ms >= 5000，避免高并发会话瞬间横向扩散。"
        }));
    }

    let entering = slots_entering_zero_inject(existing, target, members);
    if !entering.is_empty() {
        let routing_js = vm2_slot::json_bridge::from_serde(routing);
        for vm_id in &entering {
            let Some(vm) = vm_by_id.get(vm_id) else {
                continue;
            };
            let prev_persona = vm2_slot::kernel_config::resolve_slot_persona_preset(
                &vm2_slot::json_bridge::from_serde(vm),
                &routing_js,
            );
            let created_ms = vm2_slot::proxy_risk::parse_timestamp_ms(vm.get("created_at"));
            if let Some(check) = vm2_slot::proxy_risk::check_legacy_persona_zero_switch(
                vm_id,
                created_ms,
                now_ms,
                prev_persona,
                true,
                confirm_legacy_persona_switch,
            ) {
                if check.blocked {
                    return Err(PoolErr {
                        status: Some(StatusCode::CONFLICT.as_u16()),
                        code: "legacy_persona_switch_blocked".into(),
                        message: check.message,
                        conflicting_pools: None,
                    });
                }
                warnings.push(json!({
                    "code": "legacy_persona_switch_confirmed",
                    "node_id": vm_id,
                    "age_days": check.age_days,
                    "message": check.message,
                }));
            }
        }
    }

    let claude_ids: Vec<String> = members
        .iter()
        .filter(|m| not_false(m.get("enabled")) && str_of(m, "node_type") == "claude_vm")
        .map(|m| str_of(m, "node_id"))
        .filter(|id| !id.is_empty())
        .collect();
    if claude_ids.is_empty() {
        return Ok(warnings);
    }

    let rows: Option<Vec<Map<String, Value>>> = if let Some(svc) = p7.proxies.as_deref() {
        let snap = svc.cached_copy();
        Some(
            snap.rows
                .iter()
                .map(|p| {
                    let mut m = vm2_slot::json_bridge::obj_to_serde(p);
                    let ids = vm2_slot::exit::bound_vm_ids_of(p);
                    m.insert(
                        "bound_vm_id".into(),
                        vm2_slot::exit::encode_bound_vm_ids(&ids)
                            .map_or(Value::Null, Value::String),
                    );
                    m
                })
                .collect(),
        )
    } else {
        p7.store.proxies().load_all().await.ok()
    };
    if let Some(rows) = rows {
        let enforce = crate::handlers::proxies::proxy_risk_enforce_enabled();
        warnings.extend(evaluate_pool_proxy_risk(
            &pool_id,
            &pool_name,
            target_is_zero,
            &claude_ids,
            &rows,
            enforce,
        )?);
    }

    Ok(warnings)
}

fn evaluate_pool_proxy_risk(
    pool_id: &str,
    pool_name: &str,
    target_is_zero: bool,
    claude_ids: &[String],
    rows: &[Map<String, Value>],
    enforce: bool,
) -> Result<Vec<Value>, PoolErr> {
    let mut warnings = Vec::new();
    let mut vm_subnets: HashMap<String, (Option<String>, String)> = HashMap::new();
    let mut vm_dc_isp: HashMap<String, (Option<String>, &'static str)> = HashMap::new();
    for row in rows {
        let rv = Value::Object(row.clone());
        let pid = rv.get("id").and_then(Value::as_str).map(str::to_owned);
        let subnet = vm2_slot::proxy_risk::proxy_slash24(&rv);
        let (tier, matched_isp) = vm2_slot::proxy_risk::classify_proxy_value(&rv);
        let bound = vm2_slot::exit::parse_bound_vm_ids(
            rv.get("bound_vm_id")
                .map(vm2_slot::json_bridge::from_serde)
                .as_ref(),
        );
        for vm_id in bound {
            if let Some(ref s) = subnet {
                vm_subnets.insert(vm_id.clone(), (pid.clone(), s.clone()));
            }
            if tier == vm2_slot::proxy_risk::ProxyIspTier::DatacenterHighRisk {
                vm_dc_isp.insert(vm_id, (pid.clone(), matched_isp.unwrap_or("datacenter")));
            }
        }
    }
    let conflicts = vm2_slot::proxy_risk::audit_pool_member_subnets(
        pool_id,
        pool_name,
        &vm_subnets,
        claude_ids,
    );
    if enforce {
        if let Some(first) = conflicts.first() {
            return Err(PoolErr {
                status: Some(StatusCode::CONFLICT.as_u16()),
                code: "proxy_subnet_conflict".into(),
                message: format!(
                    "同池 /24 子网互斥：活跃账号 {} 与 {} 共用 {}，禁止同池绑定以免连坐封号。",
                    first.vm_id, first.peer_vm_id, first.subnet
                ),
                conflicting_pools: None,
            });
        }
    } else {
        for c in &conflicts {
            let msg = format!(
                "同池 /24 子网风控告警：活跃账号 {} 与 {} 共用 {}，存在连坐封号风险。",
                c.vm_id, c.peer_vm_id, c.subnet
            );
            tracing::warn!(
                target: "proxy_risk_warn",
                code = "proxy_subnet_conflict",
                severity = "danger",
                pool_id = %c.pool_id,
                pool_name = %c.pool_name,
                subnet = %c.subnet,
                vm_id = %c.vm_id,
                peer_vm_id = %c.peer_vm_id,
                "[proxy-risk-warn] {msg}"
            );
            warnings.push(json!({
                "code": "proxy_subnet_conflict",
                "severity": "danger",
                "message": msg,
                "details": {
                    "pool_id": c.pool_id,
                    "pool_name": c.pool_name,
                    "subnet": c.subnet,
                    "vm_id": c.vm_id,
                    "peer_vm_id": c.peer_vm_id,
                    "proxy_id": c.proxy_id,
                    "peer_proxy_id": c.peer_proxy_id,
                }
            }));
        }
    }
    if target_is_zero {
        for vm_id in claude_ids {
            if let Some((pid, isp)) = vm_dc_isp.get(vm_id) {
                if enforce {
                    return Err(PoolErr {
                        status: Some(StatusCode::CONFLICT.as_u16()),
                        code: "proxy_datacenter_isp_forbidden".into(),
                        message: format!(
                            "零注入池禁止加入使用高危机房代理（{isp}）的账号 {vm_id}，请先换绑家宽 ISP 代理。"
                        ),
                        conflicting_pools: None,
                    });
                }
                let msg = format!(
                    "零注入池机房代理风控告警：账号 {vm_id} 使用高危机房代理（{isp}），建议换绑家宽 ISP 代理。"
                );
                tracing::warn!(
                    target: "proxy_risk_warn",
                    code = "proxy_datacenter_isp_risk",
                    severity = "danger",
                    pool_id,
                    pool_name,
                    vm_id = %vm_id,
                    proxy_id = ?pid,
                    matched_isp = isp,
                    "[proxy-risk-warn] {msg}"
                );
                warnings.push(json!({
                    "code": "proxy_datacenter_isp_risk",
                    "severity": "danger",
                    "message": msg,
                    "details": {
                        "pool_id": pool_id,
                        "pool_name": pool_name,
                        "vm_id": vm_id,
                        "proxy_id": pid,
                        "matched_isp": isp,
                    }
                }));
            }
        }
    }
    Ok(warnings)
}

pub struct LiveCtx {
    pub routing: Value,
    pub vms: Vec<Value>,
    pub vm_by_id: HashMap<String, Value>,
    pub ep_by_id: HashMap<String, Value>,
    pub account_snap: Option<Value>,
    pub pool_snap: Option<Value>,
    pub live_snap: Option<Value>,
    pub live_nodes: HashMap<String, Value>,
    pub gemini_by_id: HashMap<String, Value>,
    pub gemini_prefs: Value,
    pub penalties: HashMap<String, (i64, String)>,
    pub credential_health: HashMap<String, Value>,
    pub slot_identities: Option<HashMap<String, Value>>,
    pub now_ms: i64,
}

pub async fn build_live_ctx(
    d: &P10Deps,
    store: &vm2_store::Store,
    now_ms: i64,
) -> Result<LiveCtx, PoolErr> {
    let routing = d
        .routing
        .as_ref()
        .map(|r| (*r.current()).clone())
        .unwrap_or_else(|| json!({}));
    let live = &d.pool_live;
    let pools_repo = store.scheduler_pools();
    let endpoints_repo = store.api_endpoints();
    let (vms, endpoints, account_snap, gemini_prefs, active_penalties, health_states) = tokio::join!(
        d.slots.list(),
        endpoints_repo.list_hydrated(),
        d.accounts.snapshot(),
        live.gemini_prefs(),
        pools_repo.list_active_node_penalties(Some(now_ms)),
        pools_repo.list_credential_health_states(Some(now_ms)),
    );
    let mut vm_by_id = HashMap::new();
    for v in &vms {
        if let Some(id) = v.get("id") {
            vm_by_id.insert(to_js_string(id), v.clone());
        }
    }
    let mut ep_by_id = HashMap::new();
    if let Ok(endpoints) = endpoints {
        for ep in endpoints {
            let id = ep.id.clone();
            if let Ok(v) = serde_json::to_value(&ep) {
                ep_by_id.insert(id, v);
            }
        }
    }
    let account_snap = Some(account_snap).filter(|v| !v.is_null());
    let live_snap = live.live_snapshot();
    let mut live_nodes = HashMap::new();
    if let Some(Value::Array(nodes)) = live_snap.as_ref().and_then(|l| l.get("nodes")) {
        for node in nodes {
            if let Some(k) = node.get("node_key").filter(|k| truthy(k)) {
                live_nodes.insert(to_js_string(k), node.clone());
            }
        }
    }
    let pool_snap = live.pool_snapshot(live_snap.as_ref());
    let mut gemini_by_id = HashMap::new();
    for env in live.gemini_envs() {
        let id = ["id", "env_id", "name"]
            .iter()
            .find_map(|k| nn(env.get(*k)))
            .map(to_js_string)
            .unwrap_or_default();
        let id = js_trim(&id).to_owned();
        if !id.is_empty() {
            gemini_by_id.insert(id, env);
        }
    }
    let mut penalties: HashMap<String, (i64, String)> = HashMap::new();
    for p in active_penalties? {
        let k = format!("{}:{}", p.node_type, p.node_id);
        if penalties
            .get(&k)
            .is_none_or(|cur| p.cooldown_until_ms > cur.0)
        {
            penalties.insert(k, (p.cooldown_until_ms, p.reason));
        }
    }
    let mut credential_health: HashMap<String, Value> = HashMap::new();
    if let Ok(states) = health_states {
        for st in states {
            let key = st.node_key.clone();
            if let Ok(v) = serde_json::to_value(&st) {
                credential_health.insert(key, v);
            }
        }
    }
    Ok(LiveCtx {
        routing,
        vms,
        vm_by_id,
        ep_by_id,
        account_snap,
        pool_snap,
        live_snap,
        live_nodes,
        gemini_by_id,
        gemini_prefs,
        penalties,
        credential_health,
        slot_identities: None,
        now_ms,
    })
}

async fn load_slot_identities(
    live: &dyn PoolLive,
    pools: &[Value],
) -> Option<HashMap<String, Value>> {
    let mut ids = Vec::new();
    for p in pools {
        for m in p
            .get("members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let t = m.get("node_type").map(to_js_string).unwrap_or_default();
            let Some(nid) = m.get("node_id").filter(|v| truthy(v)) else {
                continue;
            };
            if t == "api_endpoint" {
                continue;
            }
            let nid = js_trim(&to_js_string(nid)).to_owned();
            if nid.is_empty() {
                continue;
            }
            ids.push(nid.clone());
            if t == "gemini_env" {
                ids.push(match nid.strip_prefix("gemini:") {
                    Some(rest) => rest.to_owned(),
                    None => format!("gemini:{nid}"),
                });
            }
        }
    }
    live.slot_identities(&ids).await
}

fn both(state: &PanelState) -> Result<(Arc<crate::p7::P7Deps>, Arc<P10Deps>), Box<Response>> {
    match (state.p7.clone(), state.p10.clone()) {
        (Some(a), Some(b)) => Ok((a, b)),
        _ => Err(Box::new(crate::response::internal_error())),
    }
}

macro_rules! both_or_return {
    ($state:expr) => {
        match both(&$state) {
            Ok(x) => x,
            Err(r) => return *r,
        }
    };
}

mod presets;
mod write;

use presets::pool_presets_reset;
use write::{pool_create, pool_members, pool_patch};

fn to_value(p: &SchedulerPool) -> Value {
    serde_json::to_value(p).unwrap_or(Value::Null)
}

async fn all_pools(store: &vm2_store::Store) -> Result<Vec<Value>, PoolErr> {
    Ok(store
        .scheduler_pools()
        .list()
        .await?
        .iter()
        .map(to_value)
        .collect())
}

async fn bound_by_pool(store: &vm2_store::Store, id: &str) -> Result<Vec<Value>, PoolErr> {
    Ok(store
        .scheduler_pools()
        .list_bound_key_summaries_by_pool(id)
        .await?
        .iter()
        .map(|b| serde_json::to_value(b).unwrap_or(Value::Null))
        .collect())
}

fn query(meta: &RequestMeta, name: &str) -> Option<String> {
    url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

fn seg(meta: &RequestMeta, idx: usize) -> Option<String> {
    crate::jscompat_local::decode_uri_component(meta.path.split('/').nth(idx).unwrap_or(""))
}

pub fn derive_etag(base: &str, tag: &str, parts: &Value) -> Option<String> {
    use sha2::Digest;
    if !base.ends_with('"') {
        return None;
    }
    let digest = sha2::Sha256::digest(vm2_core::jscompat_local::json::stringify(parts).as_bytes());
    Some(format!(
        "{}-{tag}:{}\"",
        &base[..base.len() - 1],
        &hex::encode(digest)[..12]
    ))
}

async fn pools_baseline(
    p7: &Arc<crate::p7::P7Deps>,
    d: &Arc<P10Deps>,
    now_ms: i64,
    bypass: bool,
) -> Result<crate::swr::Entry, String> {
    let (store, deps) = (p7.store.clone(), d.clone());
    let loader: crate::swr::Loader = Arc::new(move || {
        let (store, deps) = (store.clone(), deps.clone());
        Box::pin(async move {
            let repo = store.scheduler_pools();
            let (raw, bound, ctx) = tokio::join!(
                repo.list(),
                repo.list_all_bound_key_summaries(),
                build_live_ctx(&deps, &store, now_ms),
            );
            let raw: Vec<Value> = raw
                .map_err(|e| e.to_string())?
                .iter()
                .map(to_value)
                .collect();
            let bound = bound.map_err(|e| e.to_string())?;
            let mut ctx = ctx.map_err(|e| e.message)?;
            ctx.slot_identities = load_slot_identities(deps.pool_live.as_ref(), &raw).await;
            let mut by_pool: HashMap<String, Vec<Value>> = HashMap::new();
            for b in &bound {
                by_pool
                    .entry(b.pool_id.clone())
                    .or_default()
                    .push(serde_json::to_value(b).unwrap_or(Value::Null));
            }
            let pools: Vec<Value> = raw
                .iter()
                .map(|p| {
                    let id = p.get("id").map(to_js_string).unwrap_or_default();
                    enrich_pool_view(
                        p,
                        by_pool.get(&id).cloned().unwrap_or_default(),
                        &ctx,
                        deps.pool_live.as_ref(),
                    )
                })
                .collect();
            let main = at(ctx.live_snap.as_ref(), &["main_pools"])
                .filter(|v| truthy(v))
                .or_else(|| at(ctx.pool_snap.as_ref(), &["main_pools"]).filter(|v| truthy(v)))
                .cloned();
            let mut data = Map::new();
            data.insert("pools".into(), Value::Array(pools));
            if let Some(m) = main {
                data.insert("main_pools".into(), m);
            }
            Ok(ok(Value::Object(data)))
        })
    });
    d.pool_cache
        .swr(
            "panel",
            &json!({ "ep": "pools" }),
            loader,
            5_000,
            15_000,
            bypass,
        )
        .await
}

async fn pools_list(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let q = |k: &str| query(&meta, k).filter(|s| !s.is_empty());
    let (scope, role, prompt, tag, enabled) = (
        q("provider_scope"),
        q("pool_role"),
        q("system_prompt_mode"),
        q("plan_tag"),
        q("enabled"),
    );
    let bypass = query(&meta, "refresh").as_deref() == Some("1");
    let base = match pools_baseline(&p7, &d, state.now(), bypass).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "pools baseline failed");
            return crate::response::internal_error();
        }
    };
    let norm_scope = scope
        .as_ref()
        .map(|s| vm2_store::repos::scheduler_pools::normalize_provider_scope(Some(&json!(s))));
    if norm_scope.is_none()
        && role.is_none()
        && prompt.is_none()
        && tag.is_none()
        && enabled.is_none()
    {
        return send_cached_json(
            &meta,
            StatusCode::OK,
            &base.value,
            Some(&base.etag),
            Some(base.cache_status),
        );
    }
    let field = |p: &Value, k: &str| p.get(k).cloned().unwrap_or(Value::Null);
    let pools: Vec<Value> = base.value["data"]["pools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| {
            norm_scope
                .as_ref()
                .is_none_or(|s| field(p, "provider_scope") == json!(s))
        })
        .filter(|p| {
            role.as_ref()
                .is_none_or(|r| field(p, "pool_role") == json!(r))
        })
        .filter(|p| {
            prompt
                .as_ref()
                .is_none_or(|m| field(p, "system_prompt_mode") == json!(m))
        })
        .filter(|p| {
            tag.as_ref().is_none_or(|t| {
                p.get("plan_tags")
                    .and_then(Value::as_array)
                    .is_some_and(|tags| tags.iter().any(|x| x.as_str() == Some(t.as_str())))
            })
        })
        .filter(|p| match enabled.as_deref() {
            Some("1" | "true") => p.get("enabled").is_some_and(truthy),
            Some("0" | "false") => !p.get("enabled").is_some_and(truthy),
            _ => true,
        })
        .collect();
    let mut data = Map::new();
    data.insert("pools".into(), Value::Array(pools));
    if let Some(m) = base.value["data"].get("main_pools").filter(|v| truthy(v)) {
        data.insert("main_pools".into(), m.clone());
    }
    let parts = json!([
        norm_scope.unwrap_or_default(),
        role.unwrap_or_default(),
        prompt.unwrap_or_default(),
        tag.unwrap_or_default(),
        enabled.unwrap_or_default(),
    ]);
    let etag = derive_etag(&base.etag, "f", &parts);
    send_cached_json(
        &meta,
        StatusCode::OK,
        &ok(Value::Object(data)),
        etag.as_deref(),
        Some(base.cache_status),
    )
}

async fn pool_get(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (p7, d) = both_or_return!(state);
    let Some(id) = seg(&meta, 4) else {
        return crate::response::internal_error();
    };
    let bypass = query(&meta, "refresh").as_deref() == Some("1");
    let now = state.now();
    let base = match pools_baseline(&p7, &d, now, bypass).await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(error = %e, "pools baseline failed");
            return crate::response::internal_error();
        }
    };
    if let Some(p) = base.value["data"]["pools"].as_array().and_then(|a| {
        a.iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(id.as_str()))
    }) {
        let etag = derive_etag(&base.etag, "id", &json!(id));
        return send_cached_json(
            &meta,
            StatusCode::OK,
            &ok(json!({ "pool": p })),
            etag.as_deref(),
            Some(base.cache_status),
        );
    }
    if base.cache_status != "miss" && base.cache_status != "bypass" {
        match p7.store.scheduler_pools().get(&id).await {
            Ok(Some(pool)) => {
                let pool = to_value(&pool);
                let built = async {
                    let mut ctx = build_live_ctx(&d, &p7.store, now).await?;
                    ctx.slot_identities =
                        load_slot_identities(d.pool_live.as_ref(), std::slice::from_ref(&pool))
                            .await;
                    let bound = bound_by_pool(&p7.store, &id).await?;
                    Ok::<_, PoolErr>(enrich_pool_view(&pool, bound, &ctx, d.pool_live.as_ref()))
                }
                .await;
                return match built {
                    Ok(v) => send_cached_json(
                        &meta,
                        StatusCode::OK,
                        &ok(json!({ "pool": v })),
                        None,
                        None,
                    ),
                    Err(_) => crate::response::internal_error(),
                };
            }
            Ok(None) => {}
            Err(_) => return crate::response::internal_error(),
        }
    }
    pool_not_found()
}

async fn after_write(d: &P10Deps, reason: &str) {
    d.pool_cache.invalidate_namespace("panel");
    d.pool_live.sync_config(reason).await;
}

#[cfg(test)]
mod tests;
