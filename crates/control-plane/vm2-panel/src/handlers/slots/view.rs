use super::availability::{
    EvalInput, SlotStateIn, cred_status_from_availability, evaluate_account,
    is_leftover_grant_revoke_runtime, is_leftover_quota_schedule_off, is_quota_window_reason,
    project_two_state_status, resolve_slot_state, restriction_text_for,
};
use super::js::{
    Obj, at, coalesce, num, number, number_or0, or, or_null, path, present, string,
    string_or_empty, trim, truthy,
};
use super::quota::{
    GATE_OPEN, apply_vm_quota_config, apply_vm_quota_policy, gate_zone, hard_block_of,
    infer_claude_tier, parse_reset_ms, quota_from_account, quota_gate_of,
    resolve_credential_schedule_level_with_reset, resolve_tier_policy, slot_denies_fable_for_plan,
    vm_quota_view,
};
use super::summary::{active_hours_zone_of, evaluate_active_hours};
use super::{availability, js, quota, summary, tz};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use vm2_sched_helpers::claude;
use vm2_slot::json_bridge::from_serde;

mod account;
mod credentials;
mod physical;
mod proxy;
mod sessions;

use account::accounts;
pub use account::{AccountIndex, find_account};
pub use credentials::public_live_credential;
use credentials::{live_credential, normalize_panel_expires_at};
pub use physical::public_physical_features;
pub use proxy::{ProxyIndex, ipv6_enabled_of};
use proxy::{can_reveal_cluster_nodes, merge_vm_proxy, node_name_of};
pub(crate) use sessions::warmup_summary;
pub use sessions::{attach_hourly_session_view, build_daily_session_view, seat_session_label};
use sessions::{
    daily_sessions_fallback, family_limits, inherited_daily_session_limit, is_anthropic_session_vm,
    resolve_session_slots,
};

#[derive(Clone, Debug, Default)]
pub struct ListInputs {
    pub active_vm: Option<String>,
    pub routing: Value,
    pub account_snapshot: Option<Value>,
    pub quota_config: Value,
    pub tiers: Option<Value>,
    pub concurrency: Option<Value>,
    pub runtime_by_id: Option<HashMap<String, Value>>,
    /// Failed runtime read must fail closed rather than treating the account as unblocked.
    pub runtime_unavailable: bool,
    pub pool: Value,
    pub live_nodes: HashMap<String, Value>,
    pub live_main_pools: Option<Value>,
    pub node_penalties: HashMap<String, Value>,
    pub proxy_pool: Option<Value>,
    pub ipv6_enabled: bool,
    pub live_health: HashMap<String, Value>,
    pub credential_files: HashMap<String, Value>,
    pub codex_computer_profiles: HashMap<String, Value>,
    pub openai_degradation: HashMap<String, Value>,
    pub cluster_nodes: Vec<Value>,
    pub supplier_tags: HashMap<String, Value>,
    pub slot_identities: Option<HashMap<String, Value>>,
    pub lifecycles: Option<HashMap<String, Value>>,
    /// Slots that changed tenants on the same account; only current lifecycle counts, not archived totals.
    pub billing_restarted: HashMap<String, Option<i64>>,
    pub billing_since_change: Option<Value>,
    pub daily_sessions: Option<HashMap<String, Value>>,
    pub kernel_faults: HashMap<String, Value>,
    pub slot_account_uuids: HashMap<String, String>,
    pub billing: Option<Value>,
    pub darwin_nodes: Vec<String>,
    pub phase_ms: Vec<(&'static str, u64)>,
    pub account_index: std::sync::OnceLock<AccountIndex>,
    pub proxy_index: std::sync::OnceLock<ProxyIndex>,
}

static LEFTOVER_KEY_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"refresh_token_missing|invalid_grant|token_revoked|invalidated oauth token|worker_unhealthy").expect("re")
});
static LEFTOVER_ERR_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)invalid_grant|refresh token not found|oauth_revoked|credential_refresh_failed|token_revoked|invalidated oauth token").expect("re")
});

fn find_runtime(i: &ListInputs, vm: &Value, acc: Option<&Value>, now: f64) -> Option<Value> {
    let map = i.runtime_by_id.as_ref()?;
    let key = claude::account_session_key_for_vm(vm);
    let scoped = claude::scoped_identity(&key)
        .is_some()
        .then_some(json!(key));
    let keys = [
        scoped.as_ref().or_else(|| vm.get("account_uuid")),
        at(acc, "account_id"),
        vm.get("id"),
    ];
    for key in keys.into_iter().filter(|k| truthy(*k)) {
        let Some(state) = map.get(&string(key)) else {
            continue;
        };
        if !truthy(Some(state)) {
            continue;
        }
        let cred = path(Some(state), &["worker_status", "credential"]);
        let err = format!(
            "{}{}",
            string_or_empty(or(&[
                path(Some(state), &["worker_status", "last_error"]),
                state.get("last_error")
            ])),
            string_or_empty(state.get("status"))
        );
        let leftover_key =
            key == vm.get("id") && truthy(vm.get("account_uuid")) && key != vm.get("account_uuid");
        let leftover =
            leftover_key && (!truthy(at(cred, "has_access")) || LEFTOVER_KEY_RE.is_match(&err));
        let live = truthy(vm.get("has_refresh"))
            || truthy(vm.get("has_token"))
            || truthy(vm.get("account_uuid"));
        if leftover && live {
            continue;
        }
        return Some(freshen_runtime_state(state.clone(), vm, now));
    }
    None
}

fn freshen_runtime_state(mut state: Value, vm: &Value, now: f64) -> Value {
    let ex = json!({
        "has_token": truthy(vm.get("has_token")) || truthy(path(Some(vm), &["claude", "has_access"])),
        "has_refresh": truthy(vm.get("has_refresh")) || truthy(path(Some(vm), &["claude", "has_refresh"])),
        "refresh_error": or_null(&[vm.get("refresh_error"), path(Some(vm), &["claude", "refresh_error"])]),
        "schedule_disabled_reason": vm.get("schedule_disabled_reason").cloned(),
    });
    let ex = strip_undefined(ex);
    if is_leftover_grant_revoke_runtime(Some(&state), vm, &ex) {
        if let Value::Object(m) = &mut state {
            m.insert("status".into(), json!("ready"));
            m.insert("cooldown_until".into(), Value::Null);
            m.insert("cooldown_reason".into(), Value::Null);
        }
    }
    let ws = state.get("worker_status").cloned();
    let cred = at(ws.as_ref(), "credential").cloned();
    let last_error = string_or_empty(or(&[
        at(ws.as_ref(), "last_error"),
        at(ws.as_ref(), "error"),
    ]));
    let leftover = LEFTOVER_ERR_RE.is_match(&last_error);
    let w_ms = super::availability::expires_at_to_ms_num(at(cred.as_ref(), "expires_at"));
    let v_ms = super::availability::expires_at_to_ms_num(vm.get("expires_at"));
    let live_ms = w_ms.max(v_ms);
    let access_live =
        live_ms > now && (truthy(at(cred.as_ref(), "has_access")) || truthy(vm.get("has_token")));
    let rebuild_cred = |c: &Value, use_vm_exp: bool| {
        let mut m = super::js::clone_obj(Some(c));
        if use_vm_exp {
            m.insert(
                "expires_at".into(),
                vm.get("expires_at").cloned().unwrap_or(Value::Null),
            );
        }
        m.insert("needs_refresh".into(), json!(false));
        m.insert(
            "has_access".into(),
            json!(truthy(c.get("has_access")) || truthy(vm.get("has_token"))),
        );
        m.insert(
            "has_refresh".into(),
            json!(truthy(c.get("has_refresh")) || truthy(vm.get("has_refresh"))),
        );
        Value::Object(m)
    };
    if access_live && leftover {
        let mut ws_m = super::js::clone_obj(ws.as_ref());
        ws_m.insert("ok".into(), json!(true));
        ws_m.insert("last_error".into(), Value::Null);
        ws_m.insert("last_error_class".into(), Value::Null);
        if let Some(c) = cred.as_ref().filter(|c| truthy(Some(c))) {
            let use_vm = v_ms != 0.0 && v_ms > w_ms;
            let mut nc = rebuild_cred(c, false);
            if !use_vm {
                nc["expires_at"] = c.get("expires_at").cloned().unwrap_or(Value::Null);
            } else {
                nc["expires_at"] = vm.get("expires_at").cloned().unwrap_or(Value::Null);
            }
            ws_m.insert("credential".into(), nc);
        } else {
            ws_m.insert("credential".into(), cred.clone().unwrap_or(Value::Null));
        }
        let mut m = super::js::clone_obj(Some(&state));
        m.insert("refresh_status".into(), json!("fresh"));
        m.insert("worker_status".into(), Value::Object(ws_m));
        return Value::Object(m);
    }
    let Some(c) = cred.filter(|c| truthy(Some(c))) else {
        return state;
    };
    if v_ms == 0.0 || w_ms == 0.0 || v_ms <= w_ms {
        return state;
    }
    let mut ws_m = super::js::clone_obj(ws.as_ref());
    ws_m.insert("ok".into(), json!(true));
    ws_m.insert("last_error".into(), Value::Null);
    ws_m.insert("credential".into(), rebuild_cred(&c, true));
    let mut m = super::js::clone_obj(Some(&state));
    m.insert("refresh_status".into(), json!("fresh"));
    m.insert("worker_status".into(), Value::Object(ws_m));
    Value::Object(m)
}

fn strip_undefined(v: Value) -> Value {
    v
}

fn fable_pool_fields(
    acc: Option<&Value>,
    runtime: Option<&Value>,
    pool: &Value,
    routing: &Value,
    vm: &Value,
    now: f64,
) -> Value {
    let keys = [at(acc, "account_id"), vm.get("account_uuid"), vm.get("id")];
    let mut family = json!({});
    for k in keys.into_iter().filter(|k| truthy(*k)) {
        let f = path(Some(pool), &["inflight_family", &string(k)]);
        if truthy(f) {
            family = f.cloned().unwrap_or_default();
            break;
        }
    }
    let fable_max = number(
        coalesce(&[
            path(Some(routing), &["concurrency", "fable_max_per_account"]),
            pool.get("fable_max_per_account"),
        ])
        .or(Some(&json!(4))),
    );
    let states = at(runtime, "model_states").filter(|v| truthy(Some(v)));
    let fs = or(&[at(states, "fable"), at(states, "claude-fable-5")]).filter(|v| truthy(Some(v)));
    let until = number_or0(at(fs, "cooldown_until"));
    json!({
        "fable_inflight": num(number_or0(family.get("fable"))),
        "fable_max": num(if fable_max.is_finite() && fable_max > 0.0 { fable_max } else { 4.0 }),
        "fable_cooldown_until": if until > now { num(until) } else { Value::Null },
        "fable_cooldown_reason": if until > now { or_null(&[at(fs, "reason")]) } else { Value::Null },
    })
}

fn circuit_view(i: &ListInputs, v: &Value, node_penalty: Option<&Value>, now: f64) -> Value {
    let vid = string(v.get("id"));
    let account_id = i
        .slot_account_uuids
        .get(&vid)
        .cloned()
        .map(Value::String)
        .or_else(|| {
            or(&[v.get("account_uuid"), v.get("id")])
                .filter(|x| truthy(Some(x)))
                .cloned()
        });
    let Some(account_id) = account_id else {
        return Value::Null;
    };
    let until = number_or0(at(node_penalty, "until"));
    if until > now {
        let step = number_or0(at(node_penalty, "ladder_step"));
        return json!({
            "account_id": account_id,
            "state": "open",
            "failures": num(1f64.max(step)),
            "threshold": 1,
            "open_until": num(until),
            "open_ms": num((until - now).max(0.0)),
            "reason": or(&[at(node_penalty, "reason")]).filter(|x| truthy(Some(x))).cloned().unwrap_or(json!("node_cooldown")),
            "source": "rust_scheduler",
        });
    }
    json!({
        "account_id": account_id,
        "state": "closed",
        "failures": 0,
        "threshold": 0,
        "open_until": null,
        "open_ms": 0,
        "source": "rust_scheduler",
    })
}

fn attach_supplier(o: &mut Obj, tag: Option<&Value>) {
    let norm = sanitize_stored_tag(tag);
    o.set("supplier", norm.clone().unwrap_or(Value::Null))
        .set(
            "supplier_id",
            norm.as_ref()
                .and_then(|n| n.get("supplier_id").cloned())
                .unwrap_or(Value::Null),
        )
        .set(
            "supplier_name",
            norm.as_ref()
                .and_then(|n| n.get("supplier_name").cloned())
                .unwrap_or(Value::Null),
        );
}

fn clean_str(v: Option<&Value>, max: usize) -> Option<String> {
    if !present(v) {
        return None;
    }
    let s = trim(&string(v)).to_owned();
    if s.is_empty() {
        return None;
    }
    Some(String::from_utf16_lossy(
        &s.encode_utf16().take(max).collect::<Vec<u16>>(),
    ))
}

pub fn sanitize_stored_tag(raw: Option<&Value>) -> Option<Value> {
    let Some(Value::Object(_)) = raw else {
        return None;
    };
    let id = clean_str(coalesce(&[at(raw, "supplier_id"), at(raw, "id")]), 128)?;
    Some(json!({
        "supplier_id": id,
        "supplier_name": clean_str(coalesce(&[at(raw, "supplier_name"), at(raw, "name")]), 120),
        "supplier_email": clean_str(coalesce(&[at(raw, "supplier_email"), at(raw, "email")]), 254),
        "supplier_tier": clean_str(coalesce(&[at(raw, "supplier_tier"), at(raw, "tier")]), 64),
        "external_source": clean_str(coalesce(&[at(raw, "external_source"), at(raw, "source")]), 64).unwrap_or_else(|| "manual".into()),
        "updated_at": clean_str(at(raw, "updated_at"), 64),
    }))
}

fn migrated_schedule_view(v: &Value) -> Value {
    let mut rec = vm2_slot::jscompat_local::json::JsObject::new();
    if let Value::Object(m) = v {
        for k in [
            "schedulable",
            "schedule_manual",
            "schedule_disabled_reason",
            "schedule_disabled_detail",
            "schedule_updated_at",
            "schedule_off",
            "schedule_off_reason",
            "unschedulable",
            "schedule_hold",
            "status",
        ] {
            if let Some(x) = m.get(k) {
                rec.set(k, from_serde(x));
            }
        }
    }
    vm2_slot::schedule_state::migrate_schedule_record(&mut rec);
    vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(rec))
}

pub fn enrich_vm(raw_v: &Value, i: &ListInputs, role: &str, now: f64) -> Value {
    enrich_vm_with(raw_v, i, role, now, &DetailExtras::default())
}

#[derive(Clone, Debug, Default)]
pub struct DetailExtras {
    pub lifecycle: Option<Value>,
    pub aggregate: Option<Value>,
    pub history: Option<Value>,
    pub supplier_tag: Option<Option<Value>>,
    pub slot_identity: Option<Option<Value>>,
}

pub fn enrich_vm_with(
    raw_v: &Value,
    i: &ListInputs,
    role: &str,
    now: f64,
    ex: &DetailExtras,
) -> Value {
    let routing = &i.routing;
    let mut v = raw_v.clone();
    if is_leftover_quota_schedule_off(&v, None) {
        let fresh = migrated_schedule_view(&v);
        if let (Value::Object(m), Value::Object(f)) = (&mut v, &fresh) {
            for k in ["schedulable", "schedule_manual", "schedule_disabled_reason"] {
                m.insert(k.into(), f.get(k).cloned().unwrap_or(Value::Null));
            }
            for k in [
                "schedule_off",
                "schedule_off_reason",
                "unschedulable",
                "schedule_hold",
            ] {
                match f.get(k) {
                    Some(x) if !x.is_null() => {
                        m.insert(k.into(), x.clone());
                    }
                    _ => {}
                }
            }
        }
    }
    let vid = string(v.get("id"));
    let is_codex = super::summary::is_codex_vm_val(&v);
    let mut open_ai_global =
        super::summary::normalize_openai_quota_policy(path(Some(routing), &["codex", "quota"]));
    open_ai_global["max_concurrency"] = vm2_core::routing::capacity::row(
        routing,
        vm2_core::routing::capacity::openai_key(&v),
    )["max_concurrency"]
        .clone();
    let open_ai_eff = if is_codex {
        Some(super::summary::effective_openai_policy(
            &v,
            Some(&open_ai_global),
        ))
    } else {
        None
    };
    let accs = accounts(i);
    let acc = i
        .account_index
        .get_or_init(|| AccountIndex::new(accs))
        .find(accs, &v);
    let limits = vm2_core::routing::capacity::Capacity::resolve(routing, raw_v, acc, is_codex);
    limits.project(&mut v, is_codex);
    let runtime = find_runtime(i, &v, acc, now);
    let rt = runtime.as_ref();
    let live_owned = live_credential(i, &vid, now);
    let live_cred = live_owned.as_ref();
    let worker_cred = live_cred
        .or_else(|| path(rt, &["worker_status", "credential"]).filter(|x| truthy(Some(x))));
    let quota_override = if is_codex {
        super::summary::codex_window_override(&v)
    } else {
        v.get("quota_override").filter(|x| truthy(Some(x))).cloned()
    };
    let global_quota = path(Some(routing), &["quota"])
        .filter(|x| truthy(Some(x)))
        .cloned()
        .unwrap_or_else(|| i.quota_config.clone());
    let vm_quota_config = apply_vm_quota_config(Some(&global_quota), quota_override.as_ref());
    let mut acc_for_q = super::js::clone_obj(acc);
    acc_for_q.insert(
        "last_used_at".into(),
        or_null(&[at(acc, "last_used_at"), at(rt, "last_used_at")]),
    );
    let q = quota_from_account(Some(&Value::Object(acc_for_q)), Some(&vm_quota_config), now);
    let fable_pool = fable_pool_fields(acc, rt, &i.pool, routing, &v, now);
    let expected_node_type = if is_codex { "codex_vm" } else { "claude_vm" };
    let node_key = if vid.trim().is_empty() {
        String::new()
    } else {
        format!("{expected_node_type}:{}", trim(&vid))
    };
    let seat_row = if is_codex {
        None
    } else {
        path(Some(&i.pool), &["seats", &vid]).filter(|x| truthy(Some(x)))
    };
    let codex_seat_row = if is_codex {
        path(Some(&i.pool), &["codex_seats", &vid]).filter(|x| truthy(Some(x)))
    } else {
        None
    };
    let active_seat_row = if is_codex { codex_seat_row } else { seat_row };
    let live_node = i.live_nodes.get(&node_key).or(active_seat_row);
    let live_reset_7d_ms = at(live_node, "quota_reset_7d_at_ms")
        .and_then(Value::as_f64)
        .filter(|ms| ms.is_finite() && *ms > 0.0);
    let raw_penalty = i.node_penalties.get(&vid);
    let node_penalty = raw_penalty.filter(|p| {
        !truthy(p.get("node_type"))
            || p.get("node_type").and_then(Value::as_str) == Some(expected_node_type)
    });
    let reset_priority = vm2_core::routing::vendors::scheduler(
        routing,
        if is_codex { "openai" } else { "anthropic" },
    )
    .and_then(|p| p.get("reset_priority"))
        != Some(&Value::Bool(false));
    let manual_level_v = coalesce(&[
        v.get("schedule_level_manual"),
        path(Some(&v), &["policy", "priority"]),
    ]);
    let manual_level_out = if is_codex {
        super::quota::codex_manual_schedule_level_of(Some(&v))
    } else {
        super::quota::normalized_manual_level(manual_level_v)
    };
    let (level, level_mode) = if is_codex {
        super::quota::codex_weight(Some(&v), i.openai_degradation.get(&vid), live_node, now)
    } else {
        let vm_reset = {
            let ms = parse_reset_ms(v.get("reset_7d"));
            (ms.is_finite() && ms > now).then_some(ms)
        };
        resolve_credential_schedule_level_with_reset(
            manual_level_v,
            at(acc, "unified").filter(|x| truthy(Some(x))),
            None,
            vm_reset.or(live_reset_7d_ms),
            reset_priority,
            now,
        )
    };
    let codex_q = path(Some(&v), &["codex_usage", "quota"])
        .or_else(|| path(Some(&v), &["codex", "usage", "quota"]));
    let u5 = if is_codex {
        coalesce(&[v.get("utilization_5h"), at(codex_q, "utilization_5h")])
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        q.get("utilization_5h").cloned().unwrap_or(Value::Null)
    };
    let u7 = if is_codex {
        coalesce(&[v.get("utilization_7d"), at(codex_q, "utilization_7d")])
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        q.get("utilization_7d").cloned().unwrap_or(Value::Null)
    };
    let (proxy, proxy_configured, can_import) = merge_vm_proxy(&v, i, role);
    let expires_at = normalize_panel_expires_at(v.get("expires_at"), at(worker_cred, "expires_at"));
    let has_token = if is_codex {
        truthy(v.get("has_token")) || truthy(v.get("has_refresh"))
    } else {
        truthy(v.get("has_token")) || truthy(at(worker_cred, "has_access"))
    };
    let mut tier_vm = Obj::new();
    tier_vm
        .set("has_token", has_token)
        .opt("account_tier", v.get("account_tier").cloned())
        .opt("account_tier_source", v.get("account_tier_source").cloned())
        .opt("rate_limit_tier", v.get("rate_limit_tier").cloned())
        .opt("fable", q.get("fable").cloned())
        .opt("utilization_7d_oi", q.get("utilization_7d_oi").cloned())
        .opt("reset_7d_oi", q.get("reset_7d_oi").cloned())
        .opt("status_7d_oi", q.get("status_7d_oi").cloned())
        .opt("usage_has_fable", q.get("usage_has_fable").cloned());
    let tier_key = if is_codex {
        "codex"
    } else {
        infer_claude_tier(&tier_vm.build(), &q)
    };
    let tiers_src = or(&[routing.get("tiers"), i.tiers.as_ref()]).cloned();
    let mut inherited_policy = resolve_tier_policy(tiers_src.as_ref(), tier_key);
    inherited_policy["max_concurrency"] = limits.defaults["max_concurrency"].clone();
    let mut policy_m = super::js::clone_obj(Some(&apply_vm_quota_policy(
        &inherited_policy,
        quota_override.as_ref(),
    )));
    let g = quota_gate_of(Some(&vm_quota_config));
    policy_m.insert("critical_band".into(), num(g.band));
    policy_m.insert("gate_overshoot".into(), num(g.overshoot));
    policy_m.insert(
        "block_on_5h".into(),
        json!(vm_quota_config.get("block_on_5h") != Some(&Value::Bool(false))),
    );
    policy_m.insert(
        "block_on_7d".into(),
        json!(vm_quota_config.get("block_on_7d") != Some(&Value::Bool(false))),
    );
    let policy = Value::Object(policy_m);
    let safety = number(
        coalesce(&[policy.get("limit_5h"), policy.get("safety_ratio")]).or(Some(&json!(0.85))),
    );
    let weekly_safety = number(
        coalesce(&[policy.get("limit_7d"), policy.get("weekly_safety_ratio")])
            .or(Some(&json!(0.8))),
    );
    let quota_gate = quota_gate_of(Some(&policy));
    let hard_block = hard_block_of(rt, now);
    let has_refresh = truthy(v.get("has_refresh")) || truthy(at(worker_cred, "has_refresh"));
    let worker_last_error = or(&[
        at(worker_cred, "last_error"),
        path(rt, &["worker_status", "last_error"]),
        path(rt, &["worker_status", "error"]),
    ]);
    let refresh_error = if is_codex {
        or(&[
            v.get("refresh_error"),
            path(Some(&v), &["codex", "refresh_error"]),
        ])
    } else {
        or(&[
            at(rt, "refresh_error"),
            v.get("refresh_error"),
            path(Some(&v), &["claude", "refresh_error"]),
        ])
    };
    let refreshed_at = if is_codex {
        or(&[
            v.get("refreshed_at"),
            path(Some(&v), &["codex", "refreshed_at"]),
        ])
    } else {
        or(&[
            v.get("refreshed_at"),
            path(Some(&v), &["claude", "refreshed_at"]),
        ])
    };
    let penalty_reason =
        node_penalty.map(|p| json!(format!("node_cooldown:{}", string(p.get("reason")))));
    let cooldown_until = if is_codex {
        or(&[
            v.get("temp_unschedulable_until"),
            v.get("cooldown_until"),
            at(node_penalty, "until"),
        ])
    } else {
        or(&[
            at(rt, "cooldown_until"),
            path(Some(&v), &["claude", "temp_unschedulable_until"]),
            v.get("temp_unschedulable_until"),
            v.get("cooldown_until"),
            at(node_penalty, "until"),
        ])
    };
    let cooldown_reason_v = if is_codex {
        or(&[
            v.get("temp_unschedulable_reason"),
            v.get("cooldown_reason"),
            penalty_reason.as_ref(),
        ])
    } else {
        or(&[
            at(rt, "cooldown_reason"),
            path(Some(&v), &["claude", "temp_unschedulable_reason"]),
            v.get("temp_unschedulable_reason"),
            v.get("cooldown_reason"),
            penalty_reason.as_ref(),
        ])
    };
    let last_probe = if is_codex {
        None
    } else {
        q.get("last_probe").filter(|x| truthy(Some(x)))
    };
    let empty_obj = json!({});
    let live_codex_reasons = at(live_node, "restrict_reasons")
        .and_then(Value::as_array)
        .filter(|_| is_codex);
    let week_spent =
        live_codex_reasons.is_some_and(|reasons| reasons.iter().any(|r| r == "quota_7d_exhausted"));
    let codex_eval_q = if is_codex {
        // Only the scheduler knows if fresh credits cover a spent plan; keep actual meter when gate lifted.
        let weekly = match live_codex_reasons {
            Some(_) if week_spent => json!(1.0),
            Some(_) if number(Some(&u7)) >= 1.0 => Value::Null,
            _ => u7.clone(),
        };
        let reset = live_reset_7d_ms
            .map(num)
            .or_else(|| coalesce(&[v.get("reset_7d"), at(codex_q, "reset_7d")]).cloned());
        json!({
            "utilization_5h": u5.clone(),
            "utilization_7d": weekly,
            "reset_7d": reset,
            "status_7d": week_spent.then_some("rejected"),
        })
    } else {
        Value::Null
    };
    let codex_safety = if is_codex {
        number(
            coalesce(&[
                at(open_ai_eff.as_ref(), "limit_5h"),
                open_ai_global.get("limit_5h"),
            ])
            .or(Some(&json!(0.85))),
        )
    } else {
        safety
    };
    let codex_weekly_safety = if is_codex {
        number(
            coalesce(&[
                at(open_ai_eff.as_ref(), "limit_7d"),
                open_ai_global.get("limit_7d"),
            ])
            .or(Some(&json!(0.9))),
        )
    } else {
        weekly_safety
    };
    let codex_eval_policy = if is_codex {
        json!({
            "limit_5h": num(codex_safety),
            "limit_7d": num(codex_weekly_safety),
            "critical_band": num(quota_gate.band),
            "gate_overshoot": num(quota_gate.overshoot),
            "block_on_5h": true,
            "block_on_7d": true,
        })
    } else {
        Value::Null
    };
    let eval_cooldown_reason = cooldown_reason_v
        .filter(|x| truthy(Some(x)) && !(is_codex && is_quota_window_reason(Some(x))));
    let mut availability = evaluate_account(&EvalInput {
        vm: &v,
        account: if is_codex {
            &empty_obj
        } else {
            acc.unwrap_or(&empty_obj)
        },
        has_token,
        has_refresh,
        schedulable: v.get("schedulable") != Some(&Value::Bool(false)),
        schedule_disabled_reason: Some(
            v.get("schedule_disabled_reason")
                .filter(|x| truthy(Some(x)))
                .unwrap_or(&Value::Null),
        ),
        last_probe,
        probe_source: if is_codex {
            None
        } else {
            q.get("probe_source")
        },
        worker_last_error: if is_codex {
            None
        } else {
            worker_last_error.filter(|x| truthy(Some(x)))
        },
        refresh_error: refresh_error.filter(|x| truthy(Some(x))),
        expires_at: Some(&expires_at),
        refreshed_at: refreshed_at.filter(|x| truthy(Some(x))),
        worker_credential: if is_codex { None } else { worker_cred },
        quota: if is_codex { &codex_eval_q } else { &q },
        policy: if is_codex {
            &codex_eval_policy
        } else {
            &policy
        },
        hard_block: if is_codex { None } else { hard_block.clone() },
        cooldown_until: if is_codex && eval_cooldown_reason.is_none() {
            None
        } else {
            cooldown_until.filter(|x| truthy(Some(x)))
        },
        cooldown_reason: eval_cooldown_reason,
        now,
    });
    let active_hours = v.get("active_hours").filter(|x| truthy(Some(x))).cloned();
    let (ah_active, ah_until) = match &active_hours {
        Some(ah) => evaluate_active_hours(ah, now, v.get("timezone")),
        None => (true, None),
    };
    if active_hours.is_some()
        && !ah_active
        && availability.get("accept") == Some(&Value::Bool(true))
    {
        if let Value::Object(m) = &mut availability {
            m.insert("key".into(), json!("rest"));
            m.insert("text".into(), json!("休息时段"));
            m.insert("accept".into(), json!(false));
            m.insert("usable".into(), json!(true));
            m.insert("reason".into(), json!("rest_period"));
            m.insert("until".into(), ah_until.map(num).unwrap_or(Value::Null));
        }
    }
    let restriction_until = or_null(&[
        hard_block.as_ref().map(|h| num(h.1)).as_ref(),
        at(rt, "cooldown_until"),
        path(Some(&v), &["claude", "temp_unschedulable_until"]),
        v.get("temp_unschedulable_until"),
        v.get("cooldown_until"),
        at(node_penalty, "until"),
        availability.get("until"),
    ]);
    let kernel_fault = i.kernel_faults.get(&vid);
    let restriction_reason = or_null(&[
        hard_block.as_ref().map(|h| json!(h.0)).as_ref(),
        at(rt, "cooldown_reason"),
        path(Some(&v), &["claude", "temp_unschedulable_reason"]),
        v.get("temp_unschedulable_reason"),
        v.get("cooldown_reason"),
        penalty_reason.as_ref(),
        availability.get("reason"),
    ]);
    let circuit = if is_codex {
        Value::Null
    } else {
        circuit_view(i, &v, node_penalty, now)
    };
    let (lim_primary, lim_sub, _phys, inh_primary, inh_sub) = family_limits(&v, routing);
    let codex_session_cap = if is_codex {
        open_ai_eff
            .as_ref()
            .and_then(|eff| eff.get("max_sessions"))
            .map(|x| number_or0(Some(x)))
            .filter(|n| *n > 0.0)
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let codex_window = codex_session_cap;
    let codex_limit = (codex_session_cap > 0.0).then_some(codex_session_cap);
    let codex_session_cap = [codex_limit, lim_primary]
        .into_iter()
        .flatten()
        .reduce(f64::min)
        .unwrap_or(0.0);
    let lim_primary = lim_primary.or(codex_limit);
    let inh_primary = inh_primary.or(codex_limit);
    let split = codex_seat_row.or(live_node).and_then(|row| {
        Some((
            row.get("online_sessions")?.as_u64()?,
            row.get("held_sessions")?.as_u64()?,
        ))
    });
    let codex_active = match split {
        Some((online, _)) => online as f64,
        None => number_or0(coalesce(&[
            at(codex_seat_row, "seats_used"),
            at(live_node, "active_sessions"),
        ])),
    };
    let codex_open = split.map_or(codex_active, |(online, held)| (online + held) as f64);
    let codex_full = if codex_window > 0.0 && codex_open >= codex_window {
        (codex_open, codex_window)
    } else {
        (codex_active, codex_session_cap)
    };
    let mut codex_session_items: Vec<Value> = if is_codex {
        if let Some(Value::Array(arr)) = at(codex_seat_row, "sessions") {
            arr.clone()
        } else if let Some(Value::Array(arr)) = at(live_node, "sessions") {
            arr.iter()
                .enumerate()
                .map(|(idx, s)| {
                    let inflight = number_or0(s.get("inflight"));
                    let held = number_or0(coalesce(&[s.get("held_until"), s.get("held_until_ms")]));
                    let held = (held > 0.0).then_some(held);
                    let state = s.get("state").and_then(Value::as_str).unwrap_or(
                        if inflight > 0.0 || number_or0(s.get("subagents_running")) > 0.0 {
                            "active"
                        } else if held.is_some() {
                            "held"
                        } else {
                            "occupied"
                        },
                    );
                    json!({
                        "index": idx + 1,
                        "session_id": seat_session_label(s.get("session_id")).unwrap_or_default(),
                        "state": state,
                        "inflight": num(inflight),
                        "is_primary": truthy(s.get("is_primary")),
                        "subagents_running": num(number_or0(s.get("subagents_running"))),
                        "subagents_queued": num(number_or0(s.get("subagents_queued"))),
                        "subagents_max": at(live_node, "max_subagents_per_session"),
                        "parent_session_id": seat_session_label(s.get("parent_session_id")),
                        "held_until": held.map(num).unwrap_or(Value::Null),
                    })
                })
                .collect()
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    if let Some((_, held)) = split {
        codex_session_items.retain(|s| {
            s["state"] == "active"
                || (held > 0 && s["state"] == "held")
                || number_or0(s.get("subagents_queued")) > 0.0
        });
    }
    let seats_max: Option<f64> = if is_codex {
        None
    } else {
        let from_seat = number_or0(at(seat_row, "seats_max"));
        let capacity = if from_seat > 0.0 {
            from_seat
        } else {
            resolve_session_slots(&v, routing)
        };
        Some(capacity.min(lim_primary.unwrap_or(capacity)))
    };
    let is_anthropic = is_anthropic_session_vm(&v);
    let mut daily_vm = v.clone();
    if is_anthropic
        && !truthy(v.get("account_uuid"))
        && truthy(at(acc, "account_id"))
        && at(acc, "account_id") != v.get("id")
    {
        daily_vm["account_uuid"] = at(acc, "account_id").cloned().unwrap_or_default();
    }
    let gate_cfg = path(Some(routing), &["quota", "daily_session_gate"]);
    let inherited_dsl = if is_anthropic {
        inherited_daily_session_limit(&daily_vm, gate_cfg)
    } else {
        0.0
    };
    let daily_sessions = if is_anthropic {
        match &i.daily_sessions {
            Some(map) => map.get(&vid).cloned().unwrap_or(Value::Null),
            None => daily_sessions_fallback(&daily_vm, gate_cfg, now),
        }
    } else if is_codex {
        i.daily_sessions
            .as_ref()
            .and_then(|map| map.get(&vid))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let seats_used: Option<f64> = if is_codex {
        None
    } else {
        Some(number_or0(at(seat_row, "seats_used")))
    };
    let triad = resolve_slot_state(&SlotStateIn {
        vm: &v,
        availability: &availability,
        restriction_until: Some(&restriction_until),
        restriction_reason: Some(&restriction_reason),
        kernel_faulted: kernel_fault.is_some(),
        circuit: if is_codex { None } else { Some(&circuit) },
        seats: seats_used.zip(seats_max),
        sessions: if is_codex { Some(codex_full) } else { None },
        daily_sessions: Some(&daily_sessions),
        now,
    });
    let two = project_two_state_status(&triad, live_node);
    let kernel_ready_slots = at(live_node, "kernel_ready_slots").and_then(Value::as_u64);
    let only_new_kernel_sessions =
        kernel_ready_slots == Some(0) && at(live_node, "kernel_busy") == Some(&Value::Bool(false));
    // A short cooldown retry cannot override a spent weekly reset.
    let weekly_reset = live_reset_7d_ms.filter(|ms| week_spent && *ms > now);
    let eff_restriction_until = match (weekly_reset, triad.get("restriction_until")) {
        (Some(reset), _) => num(reset),
        (_, Some(x)) if !x.is_null() => x.clone(),
        _ => {
            let n = number_or0(at(live_node, "restriction_until_ms"));
            if n > now { num(n) } else { Value::Null }
        }
    };
    let slot_ident = match &ex.slot_identity {
        Some(si) => si.as_ref(),
        None => i.slot_identities.as_ref().and_then(|m| m.get(&vid)),
    };
    let cred_lifecycle: Option<Value> = match &ex.lifecycle {
        Some(lc) => Some(lc.clone()),
        None => i
            .lifecycles
            .as_ref()
            .map(|m| m.get(&vid).cloned().unwrap_or(Value::Null)),
    };
    let resolved_engine = "rust";
    let jv = from_serde(&v);
    let jr = from_serde(routing);
    let persona = vm2_slot::kernel_config::resolve_slot_persona_preset(&jv, &jr);
    let print_persona = match vm2_slot::kernel_config::parse_persona_preset(
        jv.get("persona_preset"),
        Some(""),
        false,
    ) {
        Some(p) if !p.is_empty() => vm2_slot::kernel_config::parse_persona_preset(
            Some(&vm2_slot::jscompat_local::json::JsValue::from(p)),
            Some("official_full"),
            true,
        )
        .unwrap_or("official_full"),
        _ => vm2_slot::kernel_config::resolve_global_unified_preset(&jr),
    };
    let account_tier_source = if [&v, &q].iter().any(|r| {
        r.get("account_tier_source").and_then(Value::as_str) == Some("profile")
            && matches!(
                r.get("account_tier").and_then(Value::as_str),
                Some("pro" | "max")
            )
    }) {
        json!("profile")
    } else if v.get("account_tier_source").and_then(Value::as_str) == Some("usage")
        || q.get("account_tier_source").and_then(Value::as_str) == Some("usage")
    {
        json!("usage")
    } else {
        Value::Null
    };
    let restriction_live = number(Some(&restriction_until)) > now;
    let near_limit = (present(Some(&u5))
        && gate_zone(number(Some(&u5)), codex_safety, quota_gate) != GATE_OPEN)
        || (present(Some(&u7))
            && gate_zone(number(Some(&u7)), codex_weekly_safety, quota_gate) != GATE_OPEN);
    let key = claude::account_session_key_for_vm(&v);
    let quota_observations =
        if acc.is_some_and(|a| a["account_id"] == key || claude::scoped_identity(&key).is_some()) {
            q.get("quota_observations").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };

    let mut o = Obj::new();
    o.set("id", v.get("id").cloned().unwrap_or(Value::Null))
        .opt("display_slot_code", v.get("display_slot_code").cloned())
        .opt("display_slot_seq", v.get("display_slot_seq").cloned())
        .set(
            "slot_code",
            coalesce(&[at(slot_ident, "slot_code"), v.get("slot_code")])
                .cloned()
                .unwrap_or(Value::Null),
        )
        .set(
            "slot_seq",
            if super::js::is_integer(at(slot_ident, "slot_seq")) {
                slot_ident
                    .and_then(|s| s.get("slot_seq"))
                    .cloned()
                    .unwrap_or_default()
            } else {
                coalesce(&[v.get("slot_seq")])
                    .cloned()
                    .unwrap_or(Value::Null)
            },
        )
        .opt("name", v.get("name").cloned())
        .opt("status", v.get("status").cloned())
        .set(
            "active",
            i.active_vm
                .as_deref()
                .is_some_and(|a| v.get("id").and_then(Value::as_str) == Some(a)),
        )
        .set("kernel", or_null(&[v.get("kernel")]))
        .set("runtime_type", super::summary::runtime_kind(&v))
        .set("machine", or_null(&[v.get("machine")]))
        .set("inference_engine", or_null(&[v.get("inference_engine")]))
        .set("persona_preset", or_null(&[v.get("persona_preset")]))
        .set("dataplane", or_null(&[v.get("dataplane")]))
        .set("resolved_inference_engine", resolved_engine)
        .set("resolved_persona_preset", persona)
        .set(
            "resolved_crag_print_persona",
            if is_codex {
                Value::Null
            } else {
                json!(print_persona)
            },
        )
        .set(
            "resolved_dataplane",
            vm2_slot::engine::resolve_kernel_dataplane(&jv, &jr)
                .map(|s| json!(s))
                .unwrap_or(Value::Null),
        )
        .set(
            "crag_kernel_version",
            or_null(&[v.get("crag_kernel_version")]),
        )
        .set(
            "resolved_crag_kernel_version",
            if is_codex {
                Value::Null
            } else {
                vm2_slot::engine::resolve_crag_kernel_version(&jv, &jr)
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null)
            },
        )
        .set("note", or_null(&[v.get("note")]))
        .set("region", or_null(&[v.get("region")]))
        .set("node_id", or_null(&[v.get("node_id")]))
        .set(
            "node_platform",
            if truthy(v.get("node_id")) {
                json!(if i.darwin_nodes.contains(&string(v.get("node_id"))) {
                    "darwin"
                } else {
                    "linux"
                })
            } else {
                Value::Null
            },
        )
        .set("owner_user_id", or_null(&[v.get("owner_user_id")]))
        .set("origin", or_null(&[v.get("origin")]));
    let supplier_tag = match &ex.supplier_tag {
        Some(t) => t
            .as_ref()
            .or_else(|| v.get("supplier").filter(|x| !x.is_null())),
        None => i
            .supplier_tags
            .get(&vid)
            .or_else(|| v.get("supplier").filter(|x| !x.is_null())),
    };
    attach_supplier(&mut o, supplier_tag);
    if can_reveal_cluster_nodes(role) && truthy(v.get("node_id")) {
        o.set(
            "node_name",
            node_name_of(&i.cluster_nodes, &string(v.get("node_id"))),
        );
    }
    o.set("timezone", or_null(&[v.get("timezone")]))
        .set(
            "timezone_source",
            or(&[v.get("timezone_source")])
                .filter(|x| truthy(Some(x)))
                .cloned()
                .unwrap_or(json!("auto")),
        )
        .set("locale", or_null(&[v.get("locale")]))
        .set(
            "platform",
            if is_codex {
                json!("openai")
            } else {
                or(&[v.get("platform")])
                    .filter(|x| truthy(Some(x)))
                    .cloned()
                    .unwrap_or(json!("anthropic"))
            },
        )
        .set("main_pool", if is_codex { "openai" } else { "anthropic" })
        .set(
            "family",
            if is_codex {
                json!("codex")
            } else {
                or(&[v.get("family")])
                    .filter(|x| truthy(Some(x)))
                    .cloned()
                    .unwrap_or(json!("claude"))
            },
        )
        .set("codex_kernel", is_codex)
        .set(
            "email",
            or_null(&[
                v.get("email"),
                at(acc, "email"),
                at(worker_cred, "email"),
                at(slot_ident, "email"),
            ]),
        );
    if let Some(lc) = &cred_lifecycle {
        o.set("credential_lifecycle", lc.clone());
    }
    if let Some(a) = &ex.aggregate {
        o.set("credential_aggregate", a.clone());
    }
    if let Some(h) = &ex.history {
        o.set("credential_history", h.clone());
    }
    if i.billing_restarted.contains_key(&vid) {
        o.set("billing_restarted", true).set(
            "lifetime_usage",
            json!({ "cost": 0, "tokens": 0, "requests": 0 }),
        );
    }
    if let Some(lc) = &cred_lifecycle {
        if truthy(Some(lc)) {
            o.set(
                "lifetime_usage",
                json!({
                    "cost": num(number_or0(lc.get("actual_cost").or_else(|| lc.get("total_cost")))),
                    "tokens": num(number_or0(lc.get("total_tokens"))),
                    "requests": num(number_or0(lc.get("requests"))),
                }),
            );
        }
    }
    o.set("account_uuid", if truthy(v.get("account_uuid")) {
            v["account_uuid"].clone()
        } else if truthy(at(acc, "account_id")) && at(acc, "account_id") != v.get("id") {
            at(acc, "account_id").cloned().unwrap_or_default()
        } else {
            Value::Null
        })
        .set("org_uuid", or_null(&[v.get("org_uuid")]))
        .set("has_token", has_token)
        .set("expires_at", expires_at.clone())
        .set("oauth_source", or_null(&[v.get("oauth_source")]))
        .set("oauth_registration", or_null(&[v.get("oauth_registration")]))
        .set("credential_mode", or(&[v.get("credential_mode"), path(Some(&v), &["claude", "mode"])]).filter(|x| truthy(Some(x))).cloned().unwrap_or(json!("oauth")))
        .set("auth_scheme", or_null(&[v.get("auth_scheme"), path(Some(&v), &["claude", "auth_scheme"])]))
        .set("can_claude_reset", !is_codex && v.get("can_claude_reset") == Some(&Value::Bool(true)))
        .set("has_refresh", has_refresh)
        .set("has_session_key", truthy(v.get("has_session_key")))
        .set("proxy", proxy.clone())
        .set("proxy_id", or_null(&[proxy.get("id"), v.get("proxy_id"), path(Some(&v), &["proxy", "id"])]))
        .set("proxy_configured", proxy_configured)
        .set("can_import_credential", can_import)
        .set("proxy_cli_enabled", truthy(v.get("proxy_cli_enabled")))
        .set("seed_policy", or_null(&[v.get("seed_policy")]))
        .set("max_concurrency", limits.max_concurrency().clone())
        .set(
            "max_rpm",
            if let Some(ref eff) = open_ai_eff {
                eff.get("max_rpm").cloned().unwrap_or(json!(0))
            } else {
                coalesce(&[at(acc, "max_rpm"), v.get("max_rpm")])
                    .cloned()
                    .unwrap_or(json!(0))
            },
        )
        .set(
            "max_sessions",
            if let Some(ref eff) = open_ai_eff {
                eff.get("max_sessions").cloned().unwrap_or(json!(0))
            } else {
                Value::Null
            },
        )
        .set("concurrency_override", limits.concurrency.is_some())
        .set(
            "rpm_override",
            if let Some(ref eff) = open_ai_eff {
                eff.get("rpm_override") == Some(&Value::Bool(true))
            } else {
                truthy(at(acc, "rpm_override")) || truthy(v.get("max_rpm_override"))
            },
        )
        .set(
            "max_sessions_override",
            open_ai_eff
                .as_ref()
                .is_some_and(|eff| eff.get("sessions_override") == Some(&Value::Bool(true))),
        )
        .set(
            "session_slots",
            if is_codex {
                Value::Null
            } else {
                num(resolve_session_slots(&v, routing))
            },
        )
        .set(
            "session_slots_override",
            !is_codex && v.get("session_slots_override") == Some(&Value::Bool(true)),
        )
        .set(
            "max_primary_sessions",
            lim_primary.map(num).unwrap_or(Value::Null),
        )
        .set(
            "max_primary_sessions_override",
            v.get("max_primary_sessions_override") == Some(&Value::Bool(true)),
        )
        .set(
            "max_subagents_per_session",
            lim_sub.map(num).unwrap_or(Value::Null),
        )
        .set(
            "max_subagents_per_session_override",
            v.get("max_subagents_per_session_override") == Some(&Value::Bool(true)),
        )
        .set(
            "scheduling_inherited",
            if is_codex {
                json!({
                    "max_concurrency": open_ai_global["max_concurrency"],
                    "ws_warm_target": v["scheduling_inherited"]["ws_warm_target"],
                    "max_rpm": open_ai_global["max_rpm"],
                    "max_sessions": open_ai_global["max_sessions"],
                    "session_slots": null,
                    "max_primary_sessions": inh_primary.map(num).unwrap_or(Value::Null),
                    "max_subagents_per_session": inh_sub.map(num).unwrap_or(Value::Null),
                })
            } else {
                json!({
                    "max_concurrency": num(number(coalesce(&[inherited_policy.get("max_concurrency")]).or(Some(&json!(2))))),
                    "max_rpm": num(number(coalesce(&[inherited_policy.get("max_rpm")]).or(Some(&json!(0))))),
                    "max_sessions": null,
                    "session_slots": limits.defaults["session_slots"],
                    "max_primary_sessions": inh_primary.map(num).unwrap_or(Value::Null),
                    "max_subagents_per_session": inh_sub.map(num).unwrap_or(Value::Null),
                })
            },
        )
        .set(
            "warmup",
            if is_codex {
                Value::Null
            } else {
                or_null(&[v.get("warmup")])
            },
        )
        .set("quota_override", quota_override.clone().unwrap_or(Value::Null));
    if is_codex {
        for field in [
            "ws_warm_target",
            "ws_warm_target_override",
            "ws_warm_effective",
            "ws_warm_reasons",
        ] {
            o.set(field, v[field].clone());
        }
        let mut inherited = json!({
            "limit_5h": open_ai_global["limit_5h"],
            "limit_7d": open_ai_global["limit_7d"],
        });
        if let Some(limit) = open_ai_global.get("daily_image_limit") {
            inherited["daily_image_limit"] = limit.clone();
        }
        o.set("openai_quota_inherited", inherited);
    }
    o.set(
        "quota_policy",
        if is_codex {
            Value::Null
        } else {
            vm_quota_view(&policy, &vm_quota_config, inherited_dsl)
        },
    )
    .set(
        "quota_inherited",
        if is_codex {
            Value::Null
        } else {
            vm_quota_view(&inherited_policy, &global_quota, inherited_dsl)
        },
    )
    .set("daily_sessions", daily_sessions.clone())
    .set(
        "openai_quota_policy",
        if is_codex {
            or_null(&[v.get("quota_policy")])
        } else {
            Value::Null
        },
    )
    .set(
        "rpm",
        coalesce(&[
            at(live_node, "recent_rpm"),
            at(live_node, "rpm"),
            at(acc, "rpm"),
        ])
        .cloned()
        .unwrap_or(json!(0)),
    )
    .set(
        "allowed_models",
        match v.get("allowed_models") {
            Some(a @ Value::Array(_)) => a.clone(),
            _ => Value::Null,
        },
    )
    .set(
        "prompt_mask_override",
        v.get("prompt_mask_override")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "weight",
        coalesce(&[v.get("weight")]).cloned().unwrap_or(json!(10)),
    )
    .set("schedule_level", num(level))
    .set("schedule_level_mode", level_mode)
    .set(
        "schedule_level_manual",
        manual_level_out.map(num).unwrap_or(Value::Null),
    )
    .set("active_hours", active_hours.clone().unwrap_or(Value::Null))
    .set(
        "active_hours_timezone",
        match &active_hours {
            Some(ah) => json!(active_hours_zone_of(ah, &v)),
            None => Value::Null,
        },
    )
    .set(
        "active_hours_active",
        if active_hours.is_some() {
            json!(ah_active)
        } else {
            Value::Null
        },
    )
    .opt("claude_code_version", v.get("claude_code_version").cloned())
    .set("quota_observations", quota_observations)
    .set("utilization_5h", u5.clone())
    .set("utilization_7d", u7.clone());
    for k in ["utilization_7d_sonnet", "utilization_7d_oi"] {
        o.set(
            k,
            if is_codex {
                Value::Null
            } else {
                q.get(k).cloned().unwrap_or(Value::Null)
            },
        );
    }
    for k in ["reset_5h", "reset_7d"] {
        o.set(
            k,
            if is_codex {
                coalesce(&[v.get(k), at(codex_q, k)])
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                coalesce(&[q.get(k)]).cloned().unwrap_or(Value::Null)
            },
        );
    }
    for k in ["reset_7d_sonnet", "reset_7d_oi"] {
        o.set(
            k,
            if is_codex {
                Value::Null
            } else {
                q.get(k).cloned().unwrap_or(Value::Null)
            },
        );
    }
    for k in ["status_5h", "status_7d"] {
        o.set(
            k,
            if is_codex {
                coalesce(&[v.get(k), at(codex_q, k)])
                    .cloned()
                    .unwrap_or(Value::Null)
            } else {
                coalesce(&[q.get(k)]).cloned().unwrap_or(Value::Null)
            },
        );
    }
    for k in ["status_7d_sonnet", "status_7d_oi"] {
        o.set(
            k,
            if is_codex {
                Value::Null
            } else {
                q.get(k).cloned().unwrap_or(Value::Null)
            },
        );
    }
    o.set("codex_usage", or_null(&[v.get("codex_usage")]))
        .set(
            "reset_credits",
            if is_codex {
                or_null(&[
                    v.get("reset_credits"),
                    path(Some(&v), &["codex", "reset_credits"]),
                ])
            } else {
                Value::Null
            },
        )
        .set(
            "codex_credits",
            if is_codex {
                or_null(&[
                    v.get("codex_credits"),
                    path(Some(&v), &["codex", "credits"]),
                ])
            } else {
                Value::Null
            },
        )
        .set(
            "claude_reset_credits",
            if is_codex {
                Value::Null
            } else {
                or_null(&[v.get("claude_reset_credits")])
            },
        )
        .set(
            "plan_type",
            if is_codex {
                or_null(&[
                    v.get("plan_type"),
                    v.get("chatgpt_plan_type"),
                    path(Some(&v), &["codex", "plan_type"]),
                    path(Some(&v), &["codex", "chatgpt_plan_type"]),
                    path(Some(&v), &["codex_usage", "plan_type"]),
                ])
            } else {
                Value::Null
            },
        )
        .set(
            "chatgpt_plan_type",
            if is_codex {
                or_null(&[
                    v.get("chatgpt_plan_type"),
                    v.get("plan_type"),
                    path(Some(&v), &["codex", "chatgpt_plan_type"]),
                    path(Some(&v), &["codex", "plan_type"]),
                    path(Some(&v), &["codex_usage", "plan_type"]),
                ])
            } else {
                Value::Null
            },
        )
        .set(
            "chatgpt_subscription_active_until",
            if is_codex {
                or_null(&[v.get("chatgpt_subscription_active_until")])
            } else {
                Value::Null
            },
        )
        .set(
            "subscription_expires_at",
            or_null(&[v.get("subscription_expires_at")]),
        )
        .set(
            "subscription_expires_source",
            or_null(&[v.get("subscription_expires_source")]),
        );
    if truthy(q.get("weekly_split")) {
        o.set("weekly_split", q["weekly_split"].clone());
    }
    for k in [
        "fable_inflight",
        "fable_max",
        "fable_cooldown_until",
        "fable_cooldown_reason",
    ] {
        o.set(k, fable_pool.get(k).cloned().unwrap_or(Value::Null));
    }
    for k in [
        "extra_usage",
        "fable",
        "last_probe",
        "last_probe_check",
        "probe_source",
    ] {
        o.set(k, q.get(k).cloned().unwrap_or(Value::Null));
    }
    o.set("refreshed_at", or_null(&[v.get("refreshed_at")]))
        .set("refresh_status", or_null(&[at(live_cred, "credential_state"), at(rt, "refresh_status")]))
        .set("worker_credential", match worker_cred {
            Some(w) if truthy(Some(w)) => json!({
                "has_access": truthy(w.get("has_access")),
                "has_refresh": truthy(w.get("has_refresh")),
                "needs_refresh": truthy(w.get("needs_refresh")),
                "credential_state": or_null(&[w.get("credential_state")]),
                "expires_at": coalesce(&[w.get("expires_at")]).cloned().unwrap_or(Value::Null),
                "ttl_seconds": coalesce(&[w.get("ttl_seconds")]).cloned().unwrap_or(Value::Null),
                "generation": coalesce(&[w.get("generation")]).cloned().unwrap_or(Value::Null),
                "last_error_class": or_null(&[w.get("last_error_class"), path(rt, &["worker_status", "last_error_class"])]),
                "last_error": or_null(&[w.get("last_error"), path(rt, &["worker_status", "last_error"]), path(rt, &["worker_status", "error"])]),
                "source": or(&[w.get("source")]).filter(|x| truthy(Some(x))).cloned().unwrap_or(json!(if live_cred.is_some() { "live" } else { "runtime" })),
                "observed_at": or_null(&[w.get("observed_at")]),
            }),
            _ => Value::Null,
        })
        .set("account_tier", tier_key)
        .set(
            "account_tier_source",
            if is_codex {
                Value::Null
            } else {
                account_tier_source
            },
        )
        .set(
            "verified_subscription",
            if is_codex {
                Value::Null
            } else {
                or_null(&[v.get("verified_subscription")])
            },
        )
        .set(
            "subscription_type",
            if is_codex {
                Value::Null
            } else {
                or_null(&[
                    path(Some(&v), &["verified_subscription", "subscription_type"]),
                    v.get("subscription_type"),
                ])
            },
        )
        .set(
            "rate_limit_tier",
            if is_codex {
                Value::Null
            } else {
                or_null(&[
                    path(Some(&v), &["verified_subscription", "rate_limit_tier"]),
                    v.get("rate_limit_tier"),
                ])
            },
        )
        .set(
            "usage_has_fable",
            if is_codex {
                Value::Null
            } else {
                q.get("usage_has_fable").cloned().unwrap_or(Value::Null)
            },
        )
        .set(
            "fable_credits_required",
            if is_codex {
                Value::Null
            } else {
                or_null(&[q.get("fable_credits_required")])
            },
        )
        .set("fable_requires_max", !is_codex && slot_denies_fable_for_plan(&v, acc, routing))
        .set("availability", availability.clone())
        .set("cred_status", cred_status_from_availability(&availability))
        .set("cooldown_until", if restriction_live { num(number(Some(&restriction_until))) } else { Value::Null })
        .set("cooldown_reason", if restriction_live { restriction_reason.clone() } else { Value::Null })
        .set("node_cooldown", match node_penalty {
            Some(p) => {
                let until = number(p.get("until"));
                json!({ "until": p.get("until").cloned(), "reason": p.get("reason").cloned(), "left_ms": num((until - now).max(0.0)) })
            }
            None => Value::Null,
        });
    for k in [
        "availability_state",
        "restricted",
        "restrict_reasons",
        "unavailable_reasons",
        "schedule_state",
    ] {
        o.set(k, two.get(k).cloned().unwrap_or(Value::Null));
    }
    if let Some(hm) = at(live_node, "health_mode").filter(|x| truthy(Some(x))) {
        o.set("health_mode", hm.clone());
    }
    if let Some(hv) = at(live_node, "health_verdict").filter(|x| truthy(Some(x))) {
        o.set("health_verdict", hv.clone());
    }
    if let Some(Value::Array(cds)) = at(live_node, "model_cooldowns") {
        if !cds.is_empty() {
            o.set("model_cooldowns", Value::Array(cds.clone()));
        }
    }
    let reasons = two
        .get("restrict_reasons")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let kernel_limited = reasons.iter().any(|r| r == "kernel_busy");
    let rr0 = reasons.first().cloned();
    // Scheduler reports generic `new_sessions_blocked`; local triad text distinguishes daily vs hourly limit.
    let triad_text = || {
        triad
            .get("restriction_text")
            .cloned()
            .unwrap_or(Value::Null)
    };
    let triad_names_session_gate = matches!(
        triad.get("restriction_reason").and_then(Value::as_str),
        Some("daily_session_limit" | "hourly_session_limit")
    );
    let restriction_text = match rr0.as_ref().and_then(Value::as_str) {
        Some(_) if week_spent => json!("7 天额度已用尽"),
        Some("new_sessions_blocked") if triad_names_session_gate => triad_text(),
        Some(live_reason) => json!(restriction_text_for(live_reason)),
        None => triad_text(),
    };
    o.set(
        "unavailable_transient",
        two.get("unavailable_transient") == Some(&Value::Bool(true)),
    )
    .set("unavailable_text", or_null(&[two.get("unavailable_text")]))
    .set(
        "restriction_reason",
        if week_spent {
            json!("quota_7d_exhausted")
        } else if kernel_limited {
            or_null(&[rr0.as_ref(), triad.get("restriction_reason")])
        } else {
            or_null(&[triad.get("restriction_reason"), rr0.as_ref()])
        },
    )
    .set("restriction_until", eff_restriction_until)
    .set(
        // Prefer live reason text over potentially stale local triad restriction.
        "restriction_text",
        restriction_text.clone(),
    )
    .set("restriction_label", restriction_text)
    .set(
        // `kernel_busy` includes no-free-process states where resident sessions can still reuse their own process.
        "restriction_scope",
        {
            if week_spent
                || reasons
                    .iter()
                    .any(|r| r == "concurrency_full" || r == "rpm_full")
                || (kernel_limited && !only_new_kernel_sessions)
                || triad.get("restriction_scope").and_then(Value::as_str) == Some("slot")
            {
                json!("slot")
            } else if kernel_limited {
                json!("new_session")
            } else {
                triad
                    .get("restriction_scope")
                    .cloned()
                    .unwrap_or(Value::Null)
            }
        },
    )
    .set(
        "restriction_soft",
        if kernel_limited {
            Value::Bool(false)
        } else {
            triad
                .get("restriction_soft")
                .cloned()
                .unwrap_or(Value::Null)
        },
    )
    .set(
        "unschedulable_reason",
        triad
            .get("unschedulable_reason")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "unschedulable_text",
        triad
            .get("unschedulable_text")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "unschedulable_detail",
        triad
            .get("unschedulable_detail")
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "unschedulable_at",
        or_null(&[path(Some(&v), &["unschedulable", "at"])]),
    )
    .set("circuit", circuit)
    .set(
        "refresh_error",
        if is_codex {
            or_null(&[
                v.get("refresh_error"),
                path(Some(&v), &["codex", "refresh_error"]),
            ])
        } else {
            or_null(&[
                v.get("refresh_error"),
                path(Some(&v), &["claude", "refresh_error"]),
                at(rt, "refresh_error"),
            ])
        },
    )
    .set(
        "refresh_error_at",
        if is_codex {
            or_null(&[
                v.get("refresh_error_at"),
                path(Some(&v), &["codex", "refresh_error_at"]),
            ])
        } else {
            or_null(&[
                v.get("refresh_error_at"),
                path(Some(&v), &["claude", "refresh_error_at"]),
                at(rt, "refresh_error_at"),
                at(worker_cred, "observed_at"),
            ])
        },
    )
    .set(
        "revoked_at",
        or_null(&[v.get("revoked_at"), v.get("invalid_at")]),
    )
    .opt(
        "online_sessions",
        coalesce(&[
            at(active_seat_row, "online_sessions"),
            at(live_node, "online_sessions"),
        ])
        .cloned(),
    )
    .opt(
        "held_sessions",
        coalesce(&[
            at(active_seat_row, "held_sessions"),
            at(live_node, "held_sessions"),
        ])
        .cloned(),
    )
    .set("seats_used", seats_used.map(num).unwrap_or(Value::Null))
    .set("seats_max", seats_max.map(num).unwrap_or(Value::Null))
    .opt(
        "sessions",
        is_codex.then(|| {
            json!({
                "active": num(codex_active),
                "max": num(codex_session_cap),
                "items": codex_session_items,
            })
        }),
    )
    .opt("session_active", is_codex.then(|| num(codex_active)))
    .opt("session_max", is_codex.then(|| num(codex_session_cap)))
    .set("kernel_ready_slots", json!(kernel_ready_slots))
    .opt(
        "effective_max_concurrency",
        at(live_node, "effective_max_concurrency").cloned(),
    )
    .opt("sticky_overflow", at(live_node, "sticky_overflow").cloned())
    .opt(
        "sticky_overflow_usable",
        at(live_node, "sticky_overflow_usable").cloned(),
    )
    .opt(
        "sticky_overflow_limit",
        at(live_node, "sticky_overflow_limit").cloned(),
    )
    .set(
        "seat_sessions",
        if is_codex {
            Value::Null
        } else {
            match at(seat_row, "sessions") {
                Some(a @ Value::Array(_)) => a.clone(),
                _ => json!([]),
            }
        },
    )
    .set(
        "queue_depth",
        num(number_or0(coalesce(&[
            at(active_seat_row, "queue_depth"),
            at(live_node, "session_queue_depth"),
        ]))),
    )
    .set(
        "schedule_rank",
        coalesce(&[at(active_seat_row, "schedule_rank")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "schedule_rank_reason",
        coalesce(&[at(active_seat_row, "schedule_rank_reason")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "inflight",
        num(number_or0(if is_codex {
            coalesce(&[at(codex_seat_row, "inflight"), at(live_node, "in_flight")])
        } else {
            coalesce(&[
                at(seat_row, "inflight"),
                at(live_node, "in_flight"),
                at(acc, "inflight"),
            ])
        })),
    )
    .set(
        "requests",
        coalesce(&[at(acc, "requests"), path(Some(&v), &["stats", "requests"])])
            .cloned()
            .unwrap_or(json!(0)),
    )
    .set(
        "tokens_in",
        coalesce(&[at(acc, "tokens_in")])
            .cloned()
            .unwrap_or(json!(0)),
    )
    .set(
        "tokens_out",
        coalesce(&[at(acc, "tokens_out")])
            .cloned()
            .unwrap_or(json!(0)),
    )
    .set(
        "cache_read_tokens",
        or(&[at(acc, "cache_read_tokens")])
            .filter(|x| truthy(Some(x)))
            .cloned()
            .unwrap_or(json!(0)),
    )
    .set(
        "cache_creation_tokens",
        or(&[at(acc, "cache_creation_tokens")])
            .filter(|x| truthy(Some(x)))
            .cloned()
            .unwrap_or(json!(0)),
    )
    .set("near_limit", near_limit)
    .set("fingerprint", or_null(&[v.get("fingerprint")]))
    .set("physical_features", public_physical_features(&v))
    .set(
        "computer_profile",
        v.get("id")
            .and_then(Value::as_str)
            .and_then(|id| i.codex_computer_profiles.get(id))
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "openai_degradation",
        if is_codex {
            v.get("id")
                .and_then(Value::as_str)
                .and_then(|id| i.openai_degradation.get(id))
                .cloned()
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        },
    )
    .set("runtime", or_null(&[v.get("runtime")]))
    .set(
        "ip",
        or_null(&[v.get("ip"), path(Some(&v), &["runtime", "ip"])]),
    )
    .set(
        "pid",
        or_null(&[v.get("pid"), path(Some(&v), &["runtime", "pid"])]),
    )
    .set(
        "container",
        or_null(&[
            v.get("container"),
            path(Some(&v), &["runtime", "container"]),
        ]),
    )
    .set(
        "schedulable",
        v.get("schedulable") != Some(&Value::Bool(false)),
    )
    .set(
        "schedule_manual",
        v.get("schedule_manual") == Some(&Value::Bool(true)),
    )
    .set(
        "schedule_disabled_reason",
        or_null(&[v.get("schedule_disabled_reason")]),
    )
    .set(
        "schedule_off",
        v.get("schedule_off") == Some(&Value::Bool(true)),
    )
    .set("schedule_hold", or_null(&[v.get("schedule_hold")]))
    .set("created_at", or_null(&[v.get("created_at")]))
    .set("auto_stop", auto_stop_for_role(v.get("auto_stop"), role));
    o.build()
}

fn auto_stop_for_role(a: Option<&Value>, role: &str) -> Value {
    match a {
        Some(Value::Object(m)) => {
            if role != "user" {
                return Value::Object(m.clone());
            }
            let mut m = m.clone();
            m.remove("last_error");
            Value::Object(m)
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests;
