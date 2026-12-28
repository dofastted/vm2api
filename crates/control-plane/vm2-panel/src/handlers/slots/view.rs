//! The slot list / detail view: `enrichVm` (src/lib/admin/panel-api.mjs:2641-3189) and the parts of
//! `buildVmList` (:1126) that shape the response, fed by a [`ListInputs`] snapshot that the service
//! layer fills from its live sources (slot records, account snapshot, runtime states, pool seats,
//! proxy pool, supplier tags, slot identities, credential lifecycles, billing).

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
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use vm2_sched_helpers::claude;
use vm2_slot::json_bridge::from_serde;

/// Everything `buildVmList` / `buildVmDetail` read from live state, gathered once per request.
#[derive(Clone, Debug, Default)]
pub struct ListInputs {
    /// `getActiveVmId(projectRoot)`.
    pub active_vm: Option<String>,
    /// Routing config (`ctx.routingConfig`).
    pub routing: Value,
    /// `accountQuota.snapshot()` (`{ accounts: [...] }`), `None` when unavailable.
    pub account_snapshot: Option<Value>,
    /// `accountQuota.config` (global quota config fallback).
    pub quota_config: Value,
    /// `accountQuota.tiers` / `.concurrency` fallbacks.
    pub tiers: Option<Value>,
    pub concurrency: Option<Value>,
    /// Runtime states by account key (`prefetchRuntimeMapAsync`); `None` = no runtime repo.
    pub runtime_by_id: Option<HashMap<String, Value>>,
    /// Missing runtime data after a failed read cannot prove that the account is unblocked.
    pub runtime_unavailable: bool,
    /// `poolScheduler.snapshot(liveSnap)` (`seats`, `pool_queue`, `inflight_family`, `main_pools`, ...).
    pub pool: Value,
    /// `liveSnap.nodes` keyed by `node_key` (scheduler live snapshot).
    pub live_nodes: HashMap<String, Value>,
    /// `liveSnap.main_pools`.
    pub live_main_pools: Option<Value>,
    /// `poolScheduler.nodePenalties()` by vm id.
    pub node_penalties: HashMap<String, Value>,
    /// `proxyPool.snapshot()` (`proxies`, `totals`, `config`), `None` without a proxy pool.
    pub proxy_pool: Option<Value>,
    /// IPv6 exits allowed (`proxy_pool_config.ipv6_enabled`).
    pub ipv6_enabled: bool,
    /// Raw kernel `/internal/health` answers by vm id (`rustKernelHealth`), projected per build
    /// with [`public_live_credential`] (panel-live-credentials.mjs `collectLivePanelCredentials`).
    pub live_health: HashMap<String, Value>,
    /// Slot `cli-home/.claude/credentials.json` identities (`readSlotCredentialIdentity`) by vm id.
    pub credential_files: HashMap<String, Value>,
    /// Sanitized `data/computers/<id>/computer-profile.json` of Codex slots
    /// (`readSanitizedCodexComputerProfile`) by vm id.
    pub codex_computer_profiles: HashMap<String, Value>,
    /// Persisted `openai-degraded` plugin state per OpenAI/Codex slot id (`plugin_slot_states`).
    pub openai_degradation: HashMap<String, Value>,
    /// `clusterManager.list()`.
    pub cluster_nodes: Vec<Value>,
    /// `supplierTagStore.mapFor('vm')`.
    pub supplier_tags: HashMap<String, Value>,
    /// `slotRegistry.prefetchSlotIdentitiesAsync` (`{ slot_code, slot_seq, email }` by id).
    pub slot_identities: Option<HashMap<String, Value>>,
    /// `lifecycleTracker.prefetchSlotLifecycleSummariesAsync`; `None` = no tracker (field omitted).
    pub lifecycles: Option<HashMap<String, Value>>,
    /// Slots that changed tenants with their account unchanged, and when (ms; `None` = unknown):
    /// only their current lifecycle counts, archived account totals include the previous tenant's
    /// spend.
    pub billing_restarted: HashMap<String, Option<i64>>,
    /// Set when the caller is a tenant and `billing_restarted` has slots of theirs: `{ accounts }`
    /// counted since the change, replacing [`Self::billing`] for those slots (`Null` = unknown).
    pub billing_since_change: Option<Value>,
    /// `dailySessionGate.statusForVm(vm, now)` results by vm id (`None` = no live gate).
    pub daily_sessions: Option<HashMap<String, Value>>,
    /// Kernel watchdog faults (`kernelFaults`) by vm id.
    pub kernel_faults: HashMap<String, Value>,
    /// Slot credential identity (`readSlotCredentialIdentity(cli-home)`) account uuid by vm id.
    pub slot_account_uuids: HashMap<String, String>,
    /// `requestLog.billingStatsAsync(...)` result (`None` = unavailable).
    pub billing: Option<Value>,
    /// Cluster nodes on darwin (`nodePlatform(id) === 'darwin'`).
    pub darwin_nodes: Vec<String>,
    /// PANELPERF: how long each input took to gather (`(phase, ms)` in gathering order), for the
    /// slow-build log only; never part of a response.
    pub phase_ms: Vec<(&'static str, u64)>,
    /// [`AccountIndex`] over `account_snapshot.accounts`, built on the first lookup of a build so
    /// every slot's `find_account` is a hash probe instead of a scan of all accounts.
    pub account_index: std::sync::OnceLock<AccountIndex>,
    /// [`ProxyIndex`] over `proxy_pool.proxies`, built on the first lookup of a build so every
    /// slot's `merge_vm_proxy` is an O(1) hash probe instead of scanning 1000+ proxies twice.
    pub proxy_index: std::sync::OnceLock<ProxyIndex>,
}

fn accounts(i: &ListInputs) -> &[Value] {
    i.account_snapshot
        .as_ref()
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

fn is_leftover_vm_keyed_account(a: &Value, vm: &Value) -> bool {
    let uuid = or(&[
        vm.get("account_uuid"),
        path(Some(vm), &["claude", "account_uuid"]),
    ]);
    if !truthy(uuid) {
        return false;
    }
    a.get("account_id") == vm.get("id") && a.get("account_id") != uuid && !truthy(a.get("email"))
}

fn is_seed_account_row(a: &Value) -> bool {
    let u = a
        .get("unified")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let probe = or(&[a.get("last_probe"), u.get("last_probe")]);
    if truthy(probe)
        && (at(probe, "ok") == Some(&Value::Bool(true))
            || at(probe, "ok") == Some(&Value::Bool(false))
            || truthy(at(probe, "at")))
    {
        return false;
    }
    let e5 = path(Some(&u), &["headers", "5h"]);
    let e7 = path(Some(&u), &["headers", "7d"]);
    if present(at(e5, "utilization"))
        || truthy(at(e5, "status"))
        || truthy(at(e5, "reset"))
        || present(at(e7, "utilization"))
        || truthy(at(e7, "status"))
        || truthy(at(e7, "reset"))
    {
        return false;
    }
    let w5 = or(&[path(Some(&u), &["official", "5h"]), u.get("5h")]);
    let util = number_or0(at(w5, "utilization"));
    let status = string_or_empty(at(w5, "status"));
    let status = if status.is_empty() {
        "active".to_owned()
    } else {
        status.to_lowercase()
    };
    util == 0.0 && (status == "active" || !truthy(at(w5, "status"))) && !truthy(u.get("official"))
}

/// `findAccount(accountQuota, vm, snap)`.
pub fn find_account<'a>(accs: &'a [Value], vm: &Value) -> Option<&'a Value> {
    let key = claude::account_session_key_for_vm(vm);
    if claude::scoped_identity(&key).is_some() {
        return claude::lookup(&key, vm["id"].as_str().unwrap_or_default(), |k| {
            accs.iter().find(|a| a["account_id"] == k)
        });
    }
    let uuid = or(&[
        vm.get("account_uuid"),
        path(Some(vm), &["claude", "account_uuid"]),
    ]);
    let uuid = if truthy(uuid) { uuid } else { None };
    if let Some(u) = uuid {
        if let Some(a) = accs.iter().find(|a| a.get("account_id") == Some(u)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
    }
    accs.iter()
        .find(|a| {
            (a.get("vm_id") == vm.get("id") || a.get("account_id") == vm.get("id"))
                && !is_leftover_vm_keyed_account(a, vm)
                && !is_seed_account_row(a)
        })
        .or_else(|| uuid.and_then(|u| accs.iter().find(|a| a.get("account_id") == Some(u))))
}

/// Positions of the accounts by their string `account_id` / `vm_id`, ascending, so
/// [`AccountIndex::find`] answers exactly what [`find_account`] answers (first match in snapshot
/// order) without scanning every account per slot. Keys that are not strings, or a slice that no
/// longer has the indexed length, take the [`find_account`] scan.
#[derive(Clone, Debug, Default)]
pub struct AccountIndex {
    len: usize,
    by_account: HashMap<String, Vec<usize>>,
    by_vm: HashMap<String, Vec<usize>>,
}

impl AccountIndex {
    pub fn new(accs: &[Value]) -> Self {
        let mut ix = Self {
            len: accs.len(),
            ..Self::default()
        };
        for (n, a) in accs.iter().enumerate() {
            if let Some(Value::String(id)) = a.get("account_id") {
                ix.by_account.entry(id.clone()).or_default().push(n);
            }
            if let Some(Value::String(id)) = a.get("vm_id") {
                ix.by_vm.entry(id.clone()).or_default().push(n);
            }
        }
        ix
    }

    fn first_account<'a>(&self, accs: &'a [Value], id: &str) -> Option<&'a Value> {
        self.by_account
            .get(id)
            .and_then(|v| v.first())
            .map(|&n| &accs[n])
    }

    /// [`find_account`] through the index.
    pub fn find<'a>(&self, accs: &'a [Value], vm: &Value) -> Option<&'a Value> {
        let uuid = or(&[
            vm.get("account_uuid"),
            path(Some(vm), &["claude", "account_uuid"]),
        ]);
        let uuid = if truthy(uuid) { uuid } else { None };
        let (Some(Value::String(id)), None | Some(Value::String(_))) = (vm.get("id"), uuid) else {
            return find_account(accs, vm);
        };
        if accs.len() != self.len {
            return find_account(accs, vm);
        }
        let key = claude::account_session_key_for_vm(vm);
        if claude::scoped_identity(&key).is_some() {
            return claude::lookup(&key, id, |k| self.first_account(accs, k));
        }
        let uuid_s = uuid.and_then(Value::as_str);
        if let Some(a) = uuid_s.and_then(|u| self.first_account(accs, u)) {
            if !is_seed_account_row(a) {
                return Some(a);
            }
        }
        let empty = Vec::new();
        let by_vm = self.by_vm.get(id.as_str()).unwrap_or(&empty);
        let by_acc = self.by_account.get(id.as_str()).unwrap_or(&empty);
        // Walk both ascending position lists merged, i.e. in snapshot order.
        let (mut x, mut y) = (0, 0);
        while x < by_vm.len() || y < by_acc.len() {
            let n = match (by_vm.get(x), by_acc.get(y)) {
                (Some(&p), Some(&q)) if p == q => {
                    x += 1;
                    y += 1;
                    p
                }
                (Some(&p), Some(&q)) if p < q => {
                    x += 1;
                    p
                }
                (Some(&p), None) => {
                    x += 1;
                    p
                }
                (_, Some(&q)) => {
                    y += 1;
                    q
                }
                (None, None) => break,
            };
            let a = &accs[n];
            if !is_leftover_vm_keyed_account(a, vm) && !is_seed_account_row(a) {
                return Some(a);
            }
        }
        uuid_s.and_then(|u| self.first_account(accs, u))
    }
}

static LEFTOVER_KEY_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"refresh_token_missing|invalid_grant|token_revoked|invalidated oauth token|worker_unhealthy").expect("re")
});
static LEFTOVER_ERR_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"(?i)invalid_grant|refresh token not found|oauth_revoked|credential_refresh_failed|token_revoked|invalidated oauth token").expect("re")
});

/// `findRuntime(...)` + `freshenRuntimeState(state, vm)` (panel-api.mjs:3395-3491).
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

/// Remove `null`s that stand for JS `undefined` in a flat argument object.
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

fn expires_at_to_ms_panel(v: Option<&Value>) -> f64 {
    match v {
        None | Some(Value::Null) => 0.0,
        Some(Value::String(s)) if s.is_empty() => 0.0,
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(f64::NAN);
            if f.is_finite() {
                if f < 10_000_000_000.0 { f * 1000.0 } else { f }
            } else {
                0.0
            }
        }
        Some(other) => {
            let s = trim(&string(Some(other))).to_owned();
            if s.is_empty() {
                return 0.0;
            }
            let numeric = {
                let mut parts = s.splitn(2, '.');
                let a = parts.next().unwrap_or("");
                !a.is_empty()
                    && a.bytes().all(|b| b.is_ascii_digit())
                    && parts
                        .next()
                        .is_none_or(|b| !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()))
            };
            if numeric {
                let n = super::js::str_to_number(&s);
                if !n.is_finite() || n <= 0.0 {
                    return 0.0;
                }
                return if n < 10_000_000_000.0 { n * 1000.0 } else { n };
            }
            super::js::date_parse(&s).unwrap_or(0.0)
        }
    }
}

/// `normalizePanelExpiresAt(expiresAt, workerExpiresAt)`.
fn normalize_panel_expires_at(a: Option<&Value>, b: Option<&Value>) -> Value {
    let best = expires_at_to_ms_panel(a).max(expires_at_to_ms_panel(b));
    if best != 0.0 { num(best) } else { Value::Null }
}

fn bound_vm_ids(p: &Value) -> Vec<String> {
    let norm = |vals: &[Value]| -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for v in vals {
            let s = trim(&string_or_empty(Some(v))).to_owned();
            if !s.is_empty() && !out.contains(&s) {
                out.push(s);
            }
        }
        out
    };
    match p.get("bound_vm_ids") {
        Some(Value::Array(a)) if !a.is_empty() => return norm(a),
        _ => {}
    }
    match p.get("bound_vm_id") {
        Some(Value::Array(a)) => norm(a),
        Some(Value::String(s)) if !trim(s).is_empty() => {
            let t = trim(s);
            if t.starts_with('[') {
                serde_json::from_str::<Value>(t)
                    .ok()
                    .and_then(|v| v.as_array().map(|a| norm(a)))
                    .unwrap_or_default()
            } else if t.contains(',') {
                norm(&t.split(',').map(|x| json!(x)).collect::<Vec<_>>())
            } else {
                norm(&[json!(t)])
            }
        }
        Some(Value::Number(_)) => norm(&[p["bound_vm_id"].clone()]),
        _ => Vec::new(),
    }
}

fn is_local_egress_id(id: Option<&Value>) -> bool {
    let s = trim(&string_or_empty(id)).to_owned();
    s == "px-local" || s.starts_with("px-local-")
}

fn is_local_egress_proxy(p: Option<&Value>) -> bool {
    vm2_slot::naming::is_local_egress_proxy(p.map(from_serde).as_ref())
}

fn socks_proxy_family(p: Option<&Value>) -> u8 {
    vm2_slot::socks::socks_proxy_family(p.map(from_serde).as_ref())
}

fn proxy_blocked_reason(p: Option<&Value>, ipv6: bool) -> Option<&'static str> {
    vm2_slot::socks::proxy_blocked_reason(p.map(from_serde).as_ref(), ipv6)
}

fn can_reveal_cluster_nodes(role: &str) -> bool {
    matches!(trim(role).to_lowercase().as_str(), "admin" | "super")
}

fn node_name_of(nodes: &[Value], id: &str) -> Value {
    let node = nodes
        .iter()
        .find(|n| truthy(Some(n)) && string(n.get("id")) == id);
    let label = trim(&string_or_empty(node.and_then(|n| n.get("label")))).to_owned();
    if label.is_empty() {
        Value::Null
    } else {
        json!(label)
    }
}

/// First-seen positions of proxies by bound VM id and string proxy id, so [`merge_vm_proxy`]
/// resolves each slot in O(1) instead of scanning every proxy and rebuilding `bound_vm_ids` per slot.
#[derive(Clone, Debug, Default)]
pub struct ProxyIndex {
    len: usize,
    by_vm: HashMap<String, usize>,
    by_id: HashMap<String, usize>,
}

impl ProxyIndex {
    pub fn new(proxies: &[Value]) -> Self {
        let mut ix = Self {
            len: proxies.len(),
            by_vm: HashMap::with_capacity(proxies.len()),
            by_id: HashMap::with_capacity(proxies.len()),
        };
        for (n, p) in proxies.iter().enumerate() {
            for vid in bound_vm_ids(p) {
                ix.by_vm.entry(vid).or_insert(n);
            }
            if let Some(Value::String(id)) = p.get("id") {
                ix.by_id.entry(id.clone()).or_insert(n);
            }
        }
        ix
    }

    pub fn find<'a>(
        &self,
        proxies: &'a [Value],
        vid: &str,
        id: Option<&Value>,
    ) -> Option<&'a Value> {
        if proxies.len() != self.len {
            return find_proxy_linear(proxies, vid, id);
        }
        if truthy(id) {
            if let Some(Value::String(s)) = id {
                return self.by_id.get(s.as_str()).map(|&n| &proxies[n]);
            }
            return proxies.iter().find(|p| p.get("id") == id);
        }
        self.by_vm.get(vid).map(|&n| &proxies[n])
    }
}

fn find_proxy_linear<'a>(proxies: &'a [Value], vid: &str, id: Option<&Value>) -> Option<&'a Value> {
    if truthy(id) {
        return proxies.iter().find(|p| p.get("id") == id);
    }
    proxies
        .iter()
        .find(|p| !vid.is_empty() && bound_vm_ids(p).contains(&vid.to_owned()))
}

/// `mergeVmProxy(v, poolSnap, { role, nodes })`.
fn merge_vm_proxy(v: &Value, i: &ListInputs, role: &str) -> (Value, bool, bool) {
    let list = i
        .proxy_pool
        .as_ref()
        .and_then(|s| s.get("proxies"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let id = or(&[path(Some(v), &["proxy", "id"]), v.get("proxy_id")]);
    let vid = string(v.get("id"));
    let hit = if list.is_empty() {
        None
    } else {
        i.proxy_index
            .get_or_init(|| ProxyIndex::new(list))
            .find(list, &vid, id)
    };
    let base = v
        .get("proxy")
        .filter(|b| truthy(Some(b)))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let configured = truthy(base.get("host"))
        || truthy(base.get("url"))
        || truthy(base.get("id"))
        || truthy(v.get("proxy_id"))
        || hit.is_some();
    if !configured {
        return (Value::Null, false, false);
    }
    let host_raw = or(&[at(hit, "host"), base.get("host")]);
    let norm_host = vm2_slot::socks::normalize_socks_host(&string_or_empty(host_raw));
    let host = if !norm_host.is_empty() {
        json!(norm_host)
    } else {
        or_null(&[at(hit, "host"), base.get("host")])
    };
    let url_auth = match base.get("url") {
        Some(Value::String(u)) => {
            static AUTH: std::sync::LazyLock<regex::Regex> =
                std::sync::LazyLock::new(|| regex::Regex::new(r"//[^/@]+@").expect("re"));
            AUTH.is_match(u)
        }
        _ => false,
    };
    let scheme = or(&[at(hit, "scheme"), base.get("scheme")])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            json!(
                if is_local_egress_id(at(hit, "id")) || is_local_egress_id(base.get("id")) {
                    "local"
                } else {
                    "socks5"
                }
            )
        });
    let family = match socks_proxy_family(Some(&base)) {
        0 => Value::Null,
        f => json!(f),
    };
    let node_lat = if truthy(v.get("node_id")) {
        path(hit, &["node_latency", &string(v.get("node_id"))]).filter(|x| truthy(Some(x)))
    } else {
        None
    };
    let (lat, scope) = match node_lat {
        Some(n) => (
            coalesce(&[n.get("latency_ms")])
                .cloned()
                .unwrap_or(Value::Null),
            json!("node"),
        ),
        None => (
            coalesce(&[at(hit, "latency_ms")])
                .cloned()
                .unwrap_or(Value::Null),
            if hit.is_some() {
                json!("control")
            } else {
                Value::Null
            },
        ),
    };
    let mut p = Obj::new();
    p.set(
        "id",
        or_null(&[at(hit, "id"), base.get("id"), v.get("proxy_id")]),
    )
    .set("host", host)
    .set(
        "port",
        coalesce(&[at(hit, "port"), base.get("port")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set("label", or_null(&[at(hit, "label")]))
    .set("scheme", scheme)
    .set(
        "has_auth",
        match hit {
            Some(h) if present(h.get("has_auth")) => h["has_auth"].clone(),
            _ => json!(url_auth),
        },
    )
    .set(
        "status",
        coalesce(&[at(hit, "status")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "enabled",
        coalesce(&[at(hit, "enabled")])
            .cloned()
            .unwrap_or(Value::Null),
    )
    .set(
        "blocked_reason",
        match hit {
            Some(h) => or_null(&[h.get("blocked_reason")]),
            None => proxy_blocked_reason(Some(&base), i.ipv6_enabled)
                .map(|s| json!(s))
                .unwrap_or(Value::Null),
        },
    )
    .set(
        "address_family",
        if truthy(at(hit, "address_family")) {
            hit.and_then(|h| h.get("address_family"))
                .cloned()
                .unwrap_or_default()
        } else {
            family
        },
    )
    .set("latency_ms", lat)
    .set("latency_scope", scope)
    .set("last_error", or_null(&[at(hit, "last_error")]))
    .set("last_probe_at", or_null(&[at(hit, "last_probe_at")]))
    .set("geo", or_null(&[at(hit, "geo")]))
    .set("configured", true);
    let pv = p.build();
    if is_local_egress_proxy(Some(&pv))
        || is_local_egress_proxy(hit)
        || is_local_egress_proxy(Some(&base))
    {
        let node_id = trim(&string_or_empty(v.get("node_id"))).to_owned();
        let mut m = match pv {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        m.insert(
            "node_id".into(),
            if node_id.is_empty() {
                Value::Null
            } else {
                json!(node_id)
            },
        );
        if can_reveal_cluster_nodes(role) {
            m.insert(
                "node_name".into(),
                if node_id.is_empty() {
                    Value::Null
                } else {
                    node_name_of(&i.cluster_nodes, &node_id)
                },
            );
        }
        let pv = Value::Object(m);
        let can = can_import_credential(v, hit, &base, i.ipv6_enabled);
        return (pv, true, can);
    }
    let can = can_import_credential(v, hit, &base, i.ipv6_enabled);
    (pv, true, can)
}

fn can_import_credential(v: &Value, hit: Option<&Value>, base: &Value, ipv6: bool) -> bool {
    let blocked = match hit {
        Some(h) => truthy(h.get("blocked_reason")),
        None => proxy_blocked_reason(v.get("proxy"), ipv6).is_some(),
    };
    if blocked {
        return false;
    }
    if let Some(h) = hit {
        let st = h.get("status").and_then(Value::as_str);
        return truthy(h.get("enabled")) && st != Some("dead") && st != Some("fail");
    }
    let scheme = string_or_empty(or(&[base.get("scheme"), base.get("kind")])).to_lowercase();
    let host = string_or_empty(base.get("host")).to_lowercase();
    if is_local_egress_id(base.get("id")) || scheme == "local" || host == "local" {
        return true;
    }
    truthy(base.get("url"))
        || (truthy(base.get("host")) && truthy(base.get("port")))
        || truthy(v.get("proxy_id"))
}

/// Panel-only correlation label. Raw caller identifiers stay on the scheduler wire.
pub fn seat_session_label(value: Option<&Value>) -> Option<String> {
    use sha2::{Digest, Sha256};
    let raw = value?.as_str().filter(|id| !id.is_empty())?;
    Some(hex::encode(&Sha256::digest(raw.as_bytes())[..8]))
}

fn session_limit(v: Option<&Value>, min: f64, max: f64) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= min && *f <= max),
        _ => None,
    }
}

fn normalize_session_slots(v: Option<&Value>, fallback: Option<&Value>) -> f64 {
    vm2_slot::engine::normalize_session_slots(
        v.map(from_serde).as_ref(),
        fallback.map(from_serde).as_ref(),
    )
}

/// `resolveSessionSlots(vm, routing)` on a summary (`policy.sessionSlots ?? session_slots`).
fn resolve_session_slots(v: &Value, routing: &Value) -> f64 {
    normalize_session_slots(
        coalesce(&[
            path(Some(v), &["policy", "sessionSlots"]),
            v.get("session_slots"),
        ]),
        path(Some(routing), &["inference", "session_slots"]),
    )
}

/// `familyLimitsOf(vm, { ...routing.pool, default_session_slots })` on a summary.
fn family_limits(
    v: &Value,
    routing: &Value,
) -> (Option<f64>, Option<f64>, f64, Option<f64>, Option<f64>) {
    let vendor = if super::summary::is_codex_vm_val(v) {
        "openai"
    } else {
        "anthropic"
    };
    let pool = vm2_core::routing::vendors::scheduler(routing, vendor);
    let max = vm2_core::routing::capacity::session_limit_max(vendor) as f64;
    let default_slots = path(Some(routing), &["inference", "session_slots"]);
    let jv = from_serde(v);
    let jr = from_serde(routing);
    let physical =
        resolve_session_slots_with(v, default_slots).min(vm2_slot::capacity::effective_slot_count(
            &jv,
            &jr,
            &vm2_slot::engine::CragOpts::none(),
            &vm2_slot::env::SlotEnv::empty(),
        ));
    let primary_ov = coalesce(&[
        path(Some(v), &["policy", "maxPrimarySessionsOverride"]),
        v.get("max_primary_sessions_override"),
    ]);
    let child_ov = coalesce(&[
        path(Some(v), &["policy", "maxSubagentsPerSessionOverride"]),
        v.get("max_subagents_per_session_override"),
    ]);
    let inherited_primary = session_limit(at(pool, "max_primary_sessions"), 1.0, max)
        .or_else(|| (!super::summary::is_codex_vm_val(v)).then_some(physical));
    let inherited_sub = if super::summary::is_codex_vm_val(v) {
        session_limit(at(pool, "max_subagents_per_session"), 0.0, max)
    } else {
        vm2_core::routing::capacity::row(routing, vm2_core::routing::capacity::claude_key(v, None))
            ["max_subagents_per_session"]
            .as_f64()
    };
    let primary = if truthy(primary_ov) {
        session_limit(
            coalesce(&[
                path(Some(v), &["policy", "maxPrimarySessions"]),
                v.get("max_primary_sessions"),
            ]),
            1.0,
            max,
        )
    } else {
        None
    }
    .or(inherited_primary);
    let subagents = if truthy(child_ov) {
        session_limit(
            coalesce(&[
                path(Some(v), &["policy", "maxSubagentsPerSession"]),
                v.get("max_subagents_per_session"),
            ]),
            0.0,
            max,
        )
    } else {
        None
    }
    .or(inherited_sub);
    (
        primary,
        subagents,
        physical,
        inherited_primary,
        inherited_sub,
    )
}

fn resolve_session_slots_with(v: &Value, fallback: Option<&Value>) -> f64 {
    normalize_session_slots(
        coalesce(&[
            path(Some(v), &["policy", "sessionSlots"]),
            v.get("session_slots"),
        ]),
        fallback,
    )
}

pub(crate) fn warmup_summary(
    policy: &Value,
    schedulable: bool,
    fatal_window_hours: f64,
    now: f64,
) -> Value {
    let w = policy.get("warmup");
    if !truthy(w) || !truthy(at(w, "started_at")) {
        return Value::Null;
    }
    let fatal_ms = fatal_window_hours * 3_600_000.0;
    let fatal_ms = if fatal_ms.is_finite() { fatal_ms } else { 0.0 };
    let phase = if fatal_ms > 0.0 && truthy(at(w, "last_fatal_at")) && {
        let t = super::js::date_parse(&string(at(w, "last_fatal_at")));
        t.is_some_and(|t| now - t < fatal_ms)
    } {
        "abnormal"
    } else if !schedulable {
        "paused"
    } else {
        "warming"
    };
    json!({
        "phase": phase,
        "started_at": at(w, "started_at").cloned(),
        "accumulated_minutes": num(number_or0(at(w, "accumulated_minutes"))),
        "target_rpm": num(number_or0(at(w, "target_rpm"))),
        "last_fatal_at": or_null(&[at(w, "last_fatal_at")]),
    })
}

fn resolve_anthropic_session_tier(vm: &Value) -> &'static str {
    static MAX20: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_max_20x(?:_|$)|(?:^|_)max_20x(?:_|$)|^20x$")
            .expect("re")
    });
    static MAX5: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_max_5x(?:_|$)|(?:^|_)max_5x(?:_|$)|^5x$").expect("re")
    });
    static ENT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_enterprise(?:_|$)").expect("re")
    });
    static TEAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)(?:^|_)claude_team(?:_|$)").expect("re")
    });
    let rlt = trim(&string_or_empty(or(&[
        path(Some(vm), &["claude", "rate_limit_tier"]),
        vm.get("rate_limit_tier"),
    ])))
    .to_owned();
    if !rlt.is_empty() {
        if MAX20.is_match(&rlt) {
            return "max_20x";
        }
        if MAX5.is_match(&rlt) {
            return "max_5x";
        }
        if ENT.is_match(&rlt) {
            return "enterprise";
        }
        if TEAM.is_match(&rlt) {
            return "team";
        }
    }
    let raw_sub = string_or_empty(or(&[
        path(Some(vm), &["claude", "subscription_type"]),
        vm.get("subscription_type"),
    ]));
    let sub = trim(&raw_sub).to_lowercase();
    match sub.as_str() {
        "enterprise" => return "enterprise",
        "team" => return "team",
        "pro" => return "pro",
        "max" => return "max_5x",
        "free" => return "default",
        _ => {}
    }
    if rlt.to_lowercase() == "default_claude_ai" {
        return "pro";
    }
    match trim(&string_or_empty(or(&[
        path(Some(vm), &["claude", "account_tier"]),
        vm.get("account_tier"),
    ])))
    .to_lowercase()
    .as_str()
    {
        "max" => "max_5x",
        "pro" => "pro",
        _ => "default",
    }
}

fn daily_gate(cfg: Option<&Value>) -> (bool, String, Map<String, Value>) {
    let src = match cfg {
        Some(v @ Value::Object(_)) => Some(v),
        _ => None,
    };
    let limits = match at(src, "tier_limits") {
        Some(Value::Object(m)) => m.clone(),
        _ => Map::new(),
    };
    let mut tl = Map::new();
    for t in ["default", "pro", "max_5x", "max_20x", "team", "enterprise"] {
        let v = limits
            .get(t)
            .and_then(Value::as_f64)
            .filter(|f| f.fract() == 0.0 && (0.0..=100_000.0).contains(f))
            .unwrap_or(0.0);
        tl.insert(t.into(), num(v));
    }
    let tz =
        super::summary::valid_timezone(at(src, "reset_timezone")).unwrap_or_else(|| "UTC".into());
    (at(src, "enabled") == Some(&Value::Bool(true)), tz, tl)
}

fn is_anthropic_session_vm(vm: &Value) -> bool {
    for k in ["provider", "platform", "family"] {
        let s = trim(&string_or_empty(vm.get(k))).to_lowercase();
        if !s.is_empty() && s != "anthropic" && s != "claude" {
            return false;
        }
    }
    true
}

/// Build the `daily_sessions` panel view for one Claude or Codex slot given live `(used, pending)`
/// counts from `SchedulerEngine`. Returns `None` when the slot does not participate in a daily
/// session gate (e.g. Codex with `daily_session_limit == 0`).
pub fn build_daily_session_view(
    vm: &Value,
    routing: &Value,
    used: u32,
    pending: u32,
    now: f64,
) -> Option<Value> {
    let gate_cfg = path(Some(routing), &["quota", "daily_session_gate"]);
    let (enabled, tz, limits) = daily_gate(gate_cfg);
    let is_codex = super::summary::is_codex_vm_val(vm);
    let (gate_enabled, active, limit_f, tier, source) = if is_codex {
        let codex_q =
            super::summary::normalize_openai_quota_policy(path(Some(routing), &["codex", "quota"]));
        let lim = number_or0(codex_q.get("daily_session_limit"));
        if lim <= 0.0 {
            return None;
        }
        (true, true, lim, "codex", "codex_quota")
    } else if is_anthropic_session_vm(vm) {
        let tier = resolve_anthropic_session_tier(vm);
        let (active, limit, source) = if !enabled {
            (false, 0.0, "disabled")
        } else {
            let ov = super::quota::vm_quota_override_of(Some(vm));
            match ov
                .as_ref()
                .and_then(|o| o.get("daily_session_limit"))
                .filter(|v| !v.is_null())
            {
                Some(l) => (number(Some(l)) > 0.0, number(Some(l)), "override"),
                None => {
                    let l = number_or0(limits.get(tier));
                    (l > 0.0, l, "tier")
                }
            }
        };
        (enabled, active, limit, tier, source)
    } else {
        return None;
    };
    let z = super::tz::zone(&tz);
    let (y, m, d, _, _, _) = super::tz::zoned_parts(&z, now as i64);
    let day_key = format!("{y:04}-{m:02}-{d:02}");
    let reset_ms = super::tz::zoned_day_start_ms(&tz, now as i64, 1) as f64;
    let total = used.saturating_add(pending);
    let limit_u = limit_f.max(0.0).floor() as u32;
    let remaining = if active {
        num(limit_u.saturating_sub(total) as f64)
    } else {
        Value::Null
    };
    let blocked = active && total >= limit_u;
    Some(json!({
        "enabled": gate_enabled,
        "active": active,
        "used": used,
        "pending": pending,
        "limit": num(limit_f),
        "remaining": remaining,
        "blocked": blocked,
        "day_key": day_key,
        "timezone": tz,
        "reset_at": super::js::iso(reset_ms),
        "reset_at_ms": num(reset_ms),
        "tier_key": tier,
        "source": source,
    }))
}

/// Add the rolling-hour gate (`hourly_*` fields) to a `daily_sessions` view. Claude only; the
/// hourly limit always comes from the tier table (per-VM overrides cover the daily limit only).
pub fn attach_hourly_session_view(
    view: &mut Value,
    vm: &Value,
    routing: &Value,
    hourly_used: u32,
    release_at_ms: u64,
) {
    if super::summary::is_codex_vm_val(vm) || !is_anthropic_session_vm(vm) {
        return;
    }
    let gate_cfg = path(Some(routing), &["quota", "daily_session_gate"]);
    let enabled = at(gate_cfg, "enabled") == Some(&Value::Bool(true));
    let limit = if enabled {
        at(gate_cfg, "hourly_tier_limits")
            .and_then(|m| m.get(resolve_anthropic_session_tier(vm)))
            .and_then(Value::as_f64)
            .filter(|f| f.fract() == 0.0 && (0.0..=100_000.0).contains(f))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let Some(obj) = view.as_object_mut() else {
        return;
    };
    let limit_u = limit as u32;
    let active = limit_u > 0;
    let hourly_blocked = active && hourly_used >= limit_u;
    obj.insert("hourly_active".into(), Value::Bool(active));
    obj.insert("hourly_used".into(), num(hourly_used as f64));
    obj.insert("hourly_limit".into(), num(limit));
    obj.insert(
        "hourly_remaining".into(),
        if active {
            num(limit_u.saturating_sub(hourly_used) as f64)
        } else {
            Value::Null
        },
    );
    obj.insert("hourly_blocked".into(), Value::Bool(hourly_blocked));
    obj.insert(
        "hourly_release_at_ms".into(),
        if hourly_blocked {
            num(release_at_ms as f64)
        } else {
            Value::Null
        },
    );
}

fn daily_sessions_fallback(vm: &Value, gate_cfg: Option<&Value>, now: f64) -> Value {
    let routing = match gate_cfg {
        Some(cfg) => json!({ "quota": { "daily_session_gate": cfg } }),
        None => json!({}),
    };
    build_daily_session_view(vm, &routing, 0, 0, now).unwrap_or(Value::Null)
}

fn inherited_daily_session_limit(vm: &Value, gate_cfg: Option<&Value>) -> f64 {
    if !is_anthropic_session_vm(vm) {
        return 0.0;
    }
    let (enabled, _, limits) = daily_gate(gate_cfg);
    if !enabled {
        return 0.0;
    }
    number_or0(limits.get(resolve_anthropic_session_tier(vm)))
}

fn circuit_view(i: &ListInputs, v: &Value, node_penalty: Option<&Value>, now: f64) -> Value {
    let vid = string(v.get("id"));
    let account_id = i
        .slot_account_uuids
        .get(&vid)
        .cloned()
        .map(Value::String)
        // Node reads the full record (`getVm`): `claude.account_uuid` there is `account_uuid` here.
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

fn present_text(v: Option<&Value>) -> Value {
    if !present(v) {
        return Value::Null;
    }
    let s = trim(&string(v)).to_owned();
    if s.is_empty() { Value::Null } else { json!(s) }
}

fn present_list(v: Option<&Value>) -> Value {
    if let Some(Value::Array(a)) = v {
        let parts: Vec<String> = a
            .iter()
            .filter_map(|x| present_text(Some(x)).as_str().map(str::to_owned))
            .collect();
        return if parts.is_empty() {
            Value::Null
        } else {
            json!(parts.join(", "))
        };
    }
    present_text(v)
}

fn present_int(v: Option<&Value>) -> Value {
    let n = number(v);
    if !n.is_finite() || n < 0.0 {
        Value::Null
    } else {
        num(super::js::round(n))
    }
}

fn first_text(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_text(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

fn first_list(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_list(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

fn first_int(vals: &[Option<&Value>]) -> Value {
    vals.iter()
        .map(|v| present_int(*v))
        .find(|v| !v.is_null())
        .unwrap_or(Value::Null)
}

/// `publicPhysicalFeatures(vm)` (panel-api.mjs:312).
pub fn public_physical_features(vm: &Value) -> Value {
    let obj = |v: Option<&Value>| match v {
        Some(x @ Value::Object(_)) => x.clone(),
        _ => json!({}),
    };
    let fp = obj(vm.get("fingerprint"));
    let mp = obj(vm.get("machine_profile"));
    let mp_hw = obj(mp.get("hardware"));
    let hw = match fp.get("hardware") {
        Some(x @ Value::Object(_)) => x.clone(),
        _ => mp_hw.clone(),
    };
    let machine = obj(vm.get("machine"));
    let runtime = obj(vm.get("runtime"));
    let spec_mib = if truthy(machine.get("memory")) {
        vm2_slot::capacity::memory_mib(&string(machine.get("memory")))
    } else {
        0.0
    };
    let dmi = {
        let nested = obj(hw.get("dmi"));
        let smb = obj(or(&[mp_hw.get("dmi"), machine.get("smbios")]));
        let pick = |k: &str, flat: &str| first_text(&[nested.get(k), hw.get(flat), smb.get(k)]);
        let out = json!({
            "manufacturer": pick("manufacturer", "dmi_manufacturer"),
            "product": pick("product", "dmi_product"),
            "version": pick("version", "dmi_version"),
            "family": pick("family", "dmi_family"),
            "serial": pick("serial", "dmi_serial"),
            "uuid": pick("uuid", "dmi_uuid"),
        });
        if out
            .as_object()
            .is_some_and(|m| m.values().any(|v| truthy(Some(v))))
        {
            out
        } else {
            Value::Null
        }
    };
    let mem = {
        let a = present_int(hw.get("memory_bytes"));
        let b = present_int(mp_hw.get("memory_bytes"));
        if !a.is_null() {
            a
        } else if !b.is_null() {
            b
        } else if spec_mib > 0.0 {
            num(spec_mib * 1024.0 * 1024.0)
        } else {
            Value::Null
        }
    };
    let mut o = Obj::new();
    o.set(
        "observed_at",
        first_text(&[
            hw.get("observed_at"),
            mp_hw.get("observed_at"),
            fp.get("collected_at"),
            runtime.get("identity_collected_at"),
        ]),
    )
    .set(
        "runtime_type",
        or(&[vm.get("runtime_type")])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!(super::summary::runtime_kind(vm))),
    )
    .set(
        "hostname",
        first_text(&[
            fp.get("display_hostname"),
            fp.get("hostname"),
            mp.get("display_hostname"),
            mp.get("hostname"),
        ]),
    )
    .set("os_id", first_text(&[fp.get("os_id"), mp.get("os_id")]))
    .set(
        "os_pretty",
        first_text(&[fp.get("os_pretty"), mp.get("os_pretty")]),
    )
    .set(
        "kernel_release",
        first_text(&[
            fp.get("guest_kernel_release"),
            fp.get("kernel_release"),
            mp.get("kernel_release"),
        ]),
    )
    .set(
        "arch",
        first_text(&[
            fp.get("stainless_arch"),
            fp.get("arch"),
            mp.get("stainless_arch"),
            mp.get("arch"),
        ]),
    )
    .set(
        "machine_id_present",
        !first_text(&[
            fp.get("guest_machine_id"),
            fp.get("machine_id"),
            hw.get("machine_id"),
            mp.get("device_id"),
            mp.get("machine_id"),
        ])
        .is_null(),
    )
    .set(
        "timezone",
        first_text(&[fp.get("timezone"), mp.get("timezone"), vm.get("timezone")]),
    )
    .set(
        "locale",
        first_text(&[fp.get("locale"), mp.get("locale"), vm.get("locale")]),
    )
    .set(
        "cpu_model",
        first_text(&[
            hw.get("cpu_model"),
            mp_hw.get("cpu_model"),
            machine.get("cpu_model"),
        ]),
    )
    .set(
        "cpu_cores",
        first_int(&[
            hw.get("cpu_cores"),
            mp_hw.get("cpu_cores"),
            machine.get("vcpus"),
        ]),
    )
    .set("memory_bytes", mem)
    .set(
        "root_disk",
        first_text(&[
            hw.get("root_disk"),
            mp_hw.get("root_disk"),
            machine.get("disk_serial"),
        ]),
    )
    .set(
        "mac",
        first_text(&[hw.get("mac"), mp_hw.get("mac"), machine.get("mac")]),
    )
    .set("dmi", dmi)
    .set(
        "shell",
        first_list(&[hw.get("shell"), fp.get("shell"), mp.get("shell")]),
    )
    .set(
        "package_managers",
        first_list(&[
            hw.get("package_managers"),
            fp.get("package_managers"),
            mp.get("package_managers"),
        ]),
    )
    .set(
        "runtimes",
        first_list(&[hw.get("runtimes"), fp.get("runtimes"), mp.get("runtimes")]),
    );
    if truthy(mp.get("os_family")) {
        o.set("os_family", present_text(mp.get("os_family")))
            .set("stainless_os", present_text(mp.get("stainless_os")))
            .set("os_version", present_text(mp.get("os_version")))
            .set("machine_home", present_text(mp.get("machine_home")));
    }
    o.build()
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

/// `sanitizeStoredTag(raw)` (afo/supplier-tags.mjs:36); `updated_at` must be stored (it always is).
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

/// `pickScheduleFields(fresh)` + `migrateScheduleRecord` for a leftover quota schedule-off record.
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

/// PANELSLOT 3: `configuredIpv6Enabled()` (vm/proxy-policy.mjs:5) =
/// `settings.proxy_pool_config.ipv6_enabled === true`, read from the pool snapshot the list
/// inputs already carry (`proxyPool.snapshot().config` spreads the stored config, proxy-pool.mjs
/// :1193; vm2-panel `proxy_view::public_config`). Strict `true`: a missing snapshot, a missing key
/// or any other value is off, like Node's `=== true` (and like the closed DB: `isDbOpen() && ...`).
pub fn ipv6_enabled_of(proxy_pool: Option<&Value>) -> bool {
    proxy_pool.and_then(|p| p.pointer("/config/ipv6_enabled")) == Some(&Value::Bool(true))
}

/// `enrichVm(v, accountQuota, active, extras)` for one listed (summarized) slot.
pub fn enrich_vm(raw_v: &Value, i: &ListInputs, role: &str, now: f64) -> Value {
    enrich_vm_with(raw_v, i, role, now, &DetailExtras::default())
}

/// `enrichVm` extras only the detail view passes (`credentialLifecycle` / `credentialAggregate` /
/// `credentialHistory` from `lifecycleTracker.getSlotLifecycleDetailAsync`; `supplierTag` from
/// `supplierTagStore.get`). `Some(...)` overrides the list sources; `None` keeps them.
#[derive(Clone, Debug, Default)]
pub struct DetailExtras {
    pub lifecycle: Option<Value>,
    pub aggregate: Option<Value>,
    pub history: Option<Value>,
    /// `supplierTagStore.get('vm', id)` (detail) instead of the list's `mapFor('vm')`.
    pub supplier_tag: Option<Option<Value>>,
    /// `slotRegistry.resolveSlotIdentity(id)` (detail) instead of the prefetched identity.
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
        // Node migrates the record on disk (`migrateVmSchedule`) and re-reads it; the view is the same.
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
    if is_codex {
        v["schedule_level_manual"] = Value::Null;
    }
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
        // Only the scheduler knows whether fresh credits still cover a spent plan.
        // Keep the actual meter reading for display when the gate has already lifted.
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
    // Idle conversations count only against the conversation window (`max_sessions`).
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
    // The earliest retry of a concurrent short cooldown cannot restore a spent week.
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
    // `resolveInferenceEngine`: every Claude alias and the global fallback normalize to `rust`.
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
    // The scheduler reports every new-session gate as the generic `new_sessions_blocked`; the
    // local triad knows which one (daily / hourly session limit), so its text wins there.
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
        // Prefer the LIVE reason text: the local triad can carry a stale restriction
        // (e.g. an old seats_full from before the saturation split) while the merged
        // `two.restrict_reasons` already name the real cause. Fall back to the triad
        // only when the live side has nothing to say.
        "restriction_text",
        restriction_text.clone(),
    )
    .set("restriction_label", restriction_text)
    .set(
        // `kernel_busy` covers both hard busy and a kernel with no free processes.
        // A resident session can still reuse its own process in the latter case.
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

/// `healthUsable(health)` (panel-live-credentials.mjs:81).
fn health_usable(h: Option<&Value>) -> bool {
    truthy(h)
        && !truthy(at(h, "transportError"))
        && at(h, "code").and_then(Value::as_str) != Some("worker_unavailable")
        && (truthy(at(h, "credential")) || at(h, "ok") == Some(&Value::Bool(true)))
}

/// `publicLiveCredential(health, fileIdentity, now)` (panel-live-credentials.mjs:90).
pub fn public_live_credential(health: Option<&Value>, file: Option<&Value>, now: f64) -> Value {
    let usable = health_usable(health);
    let empty = json!({});
    let cred = if usable {
        at(health, "credential")
            .filter(|c| truthy(Some(c)))
            .unwrap_or(&empty)
    } else {
        &empty
    };
    let file_ms = super::availability::expires_at_to_ms_num(at(file, "expires_at"));
    let health_ms = super::availability::expires_at_to_ms_num(cred.get("expires_at"));
    let exp = file_ms.max(health_ms);
    let has_access = truthy(cred.get("has_access")) || truthy(at(file, "has_access"));
    let has_refresh = truthy(cred.get("has_refresh")) || truthy(at(file, "has_refresh"));
    let ttl = if exp != 0.0 {
        num(super::js::round((exp - now) / 1000.0))
    } else {
        let t = number(cred.get("ttl_seconds"));
        if t.is_finite() { num(t) } else { Value::Null }
    };
    let needs_refresh = if exp != 0.0 {
        exp - now <= 300_000.0
    } else {
        truthy(cred.get("needs_refresh"))
    };
    let state = if has_refresh && !has_access {
        "refreshable"
    } else if exp != 0.0 && exp <= now {
        if has_refresh {
            "expired_refreshable"
        } else {
            "expired"
        }
    } else if needs_refresh && has_access {
        "refresh_window"
    } else if has_access {
        "fresh"
    } else {
        "missing"
    };
    let mut last_error = if usable {
        let e = at(health, "error");
        let from_err = match e {
            Some(Value::String(_)) => e.cloned(),
            _ => at(e, "message").cloned(),
        };
        or(&[at(health, "last_error"), from_err.as_ref()])
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut last_error_class = if usable {
        or_null(&[at(health, "last_error_class")])
    } else {
        Value::Null
    };
    if state == "fresh"
        && super::availability::CREDENTIAL_REFRESH_FAIL
            .is_match(&string_or_empty(Some(&last_error)))
    {
        last_error = Value::Null;
        last_error_class = Value::Null;
    }
    let source = if usable && health_ms >= file_ms {
        json!("worker-health")
    } else if truthy(file) {
        json!("slot-credentials")
    } else {
        Value::Null
    };
    json!({
        "has_access": has_access,
        "has_refresh": has_refresh,
        "needs_refresh": needs_refresh,
        "credential_state": state,
        "expires_at": if exp != 0.0 { num(exp) } else { Value::Null },
        "ttl_seconds": ttl,
        "generation": or_null(&[cred.get("generation"), at(file, "generation")]),
        "last_error_class": last_error_class,
        "last_error": last_error,
        "source": source,
        "observed_at": num(now),
    })
}

/// `probeSingleVmCredential` result for one slot (`null` when nothing is known).
fn live_credential(i: &ListInputs, vid: &str, now: f64) -> Option<Value> {
    let health = i
        .live_health
        .get(vid)
        .cloned()
        .unwrap_or_else(|| json!({ "ok": false, "code": "worker_unavailable" }));
    let file = i.credential_files.get(vid);
    let live = public_live_credential(Some(&health), file, now);
    if !truthy(live.get("has_access"))
        && !truthy(live.get("has_refresh"))
        && !truthy(live.get("expires_at"))
    {
        return None;
    }
    Some(live)
}

#[cfg(test)]
mod codex_computer_profile_tests {
    use super::*;

    #[test]
    fn primary_limit_uses_codex_capacity_and_claude_root_limit() {
        let codex = json!({"id":"cx", "platform":"openai", "codex":{},
            "policy":{"maxSessions":4, "sessionsOverride":true}});
        let out = enrich_vm(&codex, &ListInputs::default(), "admin", 0.0);
        assert_eq!(out["max_primary_sessions"], 4);
        let mut high = json!({"platform":"openai", "codex":{}, "policy":{
            "maxPrimarySessions":100, "maxPrimarySessionsOverride":true}});
        let mut inputs = ListInputs {
            routing: json!({"vendors":{
                "openai":{"scheduler":{"max_primary_sessions":200,"max_subagents_per_session":101}},
                "anthropic":{"scheduler":{}}}}),
            ..Default::default()
        };
        let out = enrich_vm(&high, &inputs, "admin", 0.0);
        assert_eq!(out["max_primary_sessions"], 100);
        assert_eq!(out["max_subagents_per_session"], 101);
        assert_eq!(out["scheduling_inherited"]["max_primary_sessions"], 200);
        // Claude still ignores anything above 20.
        high["platform"] = json!("anthropic");
        high.as_object_mut().unwrap().remove("codex");
        inputs.routing = Value::Null;
        let out = enrich_vm(&high, &inputs, "admin", 0.0);
        assert_ne!(out["max_primary_sessions"], 100);
        let inputs = ListInputs {
            routing: json!({"pool":{"max_primary_sessions":2,"max_subagents_per_session":3}}),
            pool: json!({"seats":{"cc":{"seats_used":2,"seats_max":6}}}),
            ..Default::default()
        };
        let out = enrich_vm(
            &json!({"id":"cc","platform":"anthropic","session_slots":6}),
            &inputs,
            "admin",
            0.0,
        );
        assert_eq!(out["seats_max"], 2);
    }

    #[test]
    fn listed_codex_slot_carries_its_sanitized_computer_profile() {
        let mut i = ListInputs::default();
        let profile = json!({ "provider": "codex", "device": { "hostname": "h-1" } });
        i.codex_computer_profiles
            .insert("vm-c1".into(), profile.clone());
        let codex = json!({ "id": "vm-c1", "platform": "openai", "codex": {} });
        let out = enrich_vm(&codex, &i, "admin", 0.0);
        assert_eq!(out["computer_profile"], profile);
        // A slot without a profile (a Claude slot) keeps `null`.
        let claude = json!({ "id": "vm-a1", "platform": "anthropic" });
        assert_eq!(
            enrich_vm(&claude, &i, "admin", 0.0)["computer_profile"],
            Value::Null
        );
    }

    #[test]
    fn codex_recent_rows_are_not_held_seats() {
        let mut input = ListInputs::default();
        let node = json!({"online_sessions":0,"held_sessions":0,"active_sessions":2,
            "sessions":[{"session_id":"P","held_until_ms":90000},{"session_id":"Q","held_until_ms":90000}]});
        let vm = json!({"id":"c","platform":"openai","codex":{}});
        input.live_nodes.insert("codex_vm:c".into(), node);
        let out = enrich_vm(&vm, &input, "admin", 1000.0);
        assert_eq!(out["sessions"]["items"], json!([]));
        assert_eq!(out["sessions"]["active"], 0);
        input.pool = json!({"codex_seats":{"c":{"seats_used":0,"online_sessions":0,"held_sessions":0,
            "sessions":[{"state":"held","held_until":90000},{"state":"held","held_until":90000}]}}});
        let out = enrich_vm(&vm, &input, "admin", 1000.0);
        assert_eq!(out["sessions"]["items"], json!([]));
    }

    #[test]
    fn codex_session_denominator_uses_tighter_positive_limit() {
        for (total, primary, expected) in [(0, 1, 1), (4, 2, 2), (2, 4, 2)] {
            let vm = json!({"id":"vm-c1","platform":"openai","codex":{},"policy":{
                "maxSessions":total,"sessionsOverride":true,
                "maxPrimarySessions":primary,"maxPrimarySessionsOverride":true
            }});
            let out = enrich_vm(&vm, &ListInputs::default(), "admin", 0.0);
            assert_eq!(out["sessions"]["max"], json!(expected));
            assert_eq!(out["session_max"], json!(expected));
        }
    }

    #[test]
    fn codex_slot_reads_codex_seats_and_keeps_claude_seat_fields_null() {
        let i = ListInputs {
            pool: json!({
                "seats": {},
                "codex_seats": {
                    "vm-c1": {
                        "inflight": 3,
                        "seats_used": 2,
                        "queue_depth": 1,
                        "schedule_rank": 1,
                        "schedule_rank_reason": "eligible"
                    }
                }
            }),
            ..Default::default()
        };
        let codex = json!({
            "id": "vm-c1",
            "platform": "openai",
            "codex": {},
            "policy": { "maxSessions": 6, "sessionsOverride": true }
        });
        let out = enrich_vm(&codex, &i, "admin", 0.0);
        assert_eq!(out["inflight"], json!(3));
        assert_eq!(out["seats_max"], Value::Null);
        assert_eq!(out["seats_used"], Value::Null);
        assert_eq!(out["seat_sessions"], Value::Null);
        assert_eq!(out["queue_depth"], json!(1));
        assert_eq!(out["schedule_rank"], json!(1));
        assert_eq!(out["schedule_rank_reason"], json!("eligible"));
        assert_eq!(out["session_active"], json!(2));
        assert_eq!(out["session_max"], json!(6));
        assert_eq!(out["sessions"]["active"], json!(2));
        assert_eq!(out["sessions"]["max"], json!(6));
        assert_eq!(out["circuit"], Value::Null);
    }

    #[test]
    fn codex_slot_falls_back_to_live_node_inflight_when_codex_seats_absent() {
        let mut i = ListInputs::default();
        i.live_nodes.insert(
            "codex_vm:vm-c2".into(),
            json!({ "in_flight": 4, "availability_state": "available" }),
        );
        let codex = json!({ "id": "vm-c2", "platform": "openai", "codex": {} });
        let out = enrich_vm(&codex, &i, "admin", 0.0);
        assert_eq!(out["inflight"], json!(4));
        assert_eq!(out["seats_max"], Value::Null);
        assert_eq!(out["seat_sessions"], Value::Null);
    }

    #[test]
    fn codex_slot_carries_openai_degradation_and_claude_slot_stays_null() {
        let mut i = ListInputs::default();
        let deg = json!({
            "status": "degraded",
            "consecutive_degraded": 2,
            "last_probe_at": "2026-12-18T12:00:00Z",
            "last_probe_detail": "400/AUDIO_REJECT (120ms)"
        });
        i.openai_degradation.insert("vm-c1".into(), deg.clone());
        i.openai_degradation.insert("vm-a1".into(), deg.clone());
        let codex = json!({ "id": "vm-c1", "platform": "openai", "codex": {} });
        assert_eq!(
            enrich_vm(&codex, &i, "admin", 0.0)["openai_degradation"],
            deg
        );
        let unprobed = json!({ "id": "vm-c9", "platform": "openai", "codex": {} });
        assert_eq!(
            enrich_vm(&unprobed, &i, "admin", 0.0)["openai_degradation"],
            Value::Null
        );
        let claude = json!({ "id": "vm-a1", "platform": "anthropic" });
        assert_eq!(
            enrich_vm(&claude, &i, "admin", 0.0)["openai_degradation"],
            Value::Null
        );
    }

    #[test]
    fn codex_list_and_detail_follow_the_same_verdict_and_clock() {
        use crate::handlers::slots::{detail, list};
        let now = 1_800_000_000_000.0;
        let raw = json!({"id":"cx", "platform":"openai", "codex":{}, "policy":{"priority":9,"weight":17}});
        let mut inputs = ListInputs::default();
        inputs.live_nodes.insert(
            "codex_vm:cx".into(),
            json!({"quota_reset_7d_at_ms":now+36.0*3_600_000.0,"restricted":true}),
        );
        for (status, tier, mode) in [
            ("unknown", 6, "auto"),
            ("degraded", 1, "fixed"),
            ("normal", 6, "auto"),
        ] {
            inputs
                .openai_degradation
                .insert("cx".into(), json!({"status":status,"restricted":false}));
            let list = list::build_vm_list(
                std::slice::from_ref(&raw),
                &inputs,
                crate::acl::PanelRole::Admin,
                None,
                now,
            );
            let detail = detail::build_vm_detail(
                "cx",
                Some(&raw),
                &[],
                &inputs,
                &detail::DetailFacts::default(),
                "admin",
                None,
                false,
                now,
            )
            .unwrap();
            for row in [&list["data"]["items"][0], &detail["data"]["vm"]] {
                assert_eq!(row["schedule_level"], tier);
                assert_eq!(row["schedule_level_mode"], mode);
                assert!(row["schedule_level_manual"].is_null());
                assert_eq!(row["weight"], 17);
            }
        }
    }

    #[test]
    fn codex_auto_schedule_level_uses_codex_reset_7d_and_live_fallback() {
        let now = 1_800_000_000_000.0;
        let reset_2d = super::super::js::iso(now + 2.5 * 86_400_000.0);
        let codex = json!({
            "id": "vm-c-auto",
            "platform": "openai",
            "codex": {},
            "codex_usage": {
                "limits": { "reset_7d_at": reset_2d }
            }
        });
        let mut i = ListInputs {
            routing: json!({ "pool": { "reset_priority": true } }),
            ..ListInputs::default()
        };
        let out = enrich_vm(&codex, &i, "admin", now);
        // 2.5d remaining -> full_days = 2 -> tier = 7 - 2 = 5 (NOT hardcoded 1!).
        assert_eq!(out["schedule_level"], json!(5));
        assert_eq!(out["schedule_level_mode"], json!("auto"));

        // Live node quota_reset_7d_at_ms fallback when summary lacks reset_7d.
        let codex_live_only = json!({ "id": "vm-c-live", "platform": "openai", "codex": {} });
        i.live_nodes.insert(
            "codex_vm:vm-c-live".into(),
            json!({ "quota_reset_7d_at_ms": (now + 12.0 * 3_600_000.0) as u64 }),
        );
        let out_live = enrich_vm(&codex_live_only, &i, "admin", now);
        assert_eq!(out_live["schedule_level"], json!(7));
        assert_eq!(out_live["schedule_level_mode"], json!("auto"));

        // Neither legacy manual settings nor the old switch can disable weekly ranking.
        let codex_manual = json!({
            "id": "vm-c-man",
            "platform": "openai",
            "codex": {},
            "schedule_level_manual": 9,
            "codex_usage": { "limits": { "reset_7d_at": reset_2d } }
        });
        let out_man = enrich_vm(&codex_manual, &i, "admin", now);
        assert_eq!(out_man["schedule_level"], json!(5));
        assert_eq!(out_man["schedule_level_mode"], json!("auto"));
        assert!(out_man["schedule_level_manual"].is_null());

        i.routing = json!({ "pool": { "reset_priority": false } });
        let out_off = enrich_vm(&codex, &i, "admin", now);
        assert_eq!(out_off["schedule_level"], json!(5));
        assert_eq!(out_off["schedule_level_mode"], json!("auto"));
        for restricted in [false, true] {
            i.openai_degradation.insert(
                "vm-c-live".into(),
                json!({"status":"degraded", "restricted":restricted}),
            );
            let fixed = enrich_vm(&codex_live_only, &i, "admin", now);
            assert_eq!(fixed["schedule_level"], 1);
            assert_eq!(fixed["schedule_level_mode"], "fixed");
        }
        i.openai_degradation.insert(
            "vm-c-live".into(),
            json!({"status":"normal","last_probe_result":"degraded"}),
        );
        assert_eq!(
            enrich_vm(&codex_live_only, &i, "admin", now)["schedule_level"],
            7
        );
        i.live_nodes
            .insert("codex_vm:vm-c-live".into(), json!({"weight_tier":7}));
        assert_eq!(
            enrich_vm(&codex_live_only, &i, "admin", now)["schedule_level"],
            1
        );
    }

    #[test]
    fn codex_spent_week_uses_live_gate_and_reset_even_without_a_5h_window() {
        let now = 1_800_000_000_000.0;
        let reset = now + 86_400_000.0;
        let vm = json!({
            "id": "vm-c9", "platform": "openai", "codex": {}, "has_refresh": true,
            "utilization_7d": 1.0, "reset_7d": reset,
        });
        let mut i = ListInputs::default();
        i.live_nodes.insert(
            "codex_vm:vm-c9".into(),
            json!({
                "availability_state": "available", "restricted": true,
                "restrict_reasons": ["quota_gate_reached", "quota_7d_exhausted"],
                "quota_util_7d_pct": 100, "quota_reset_7d_at_ms": reset,
                "restriction_until_ms": now + 30_000.0,
            }),
        );
        let out = enrich_vm(&vm, &i, "admin", now);
        assert_eq!(out["availability"]["accept"], false);
        assert_eq!(out["restriction_text"], "7 天额度已用尽");
        assert_eq!(out["restriction_until"].as_f64(), Some(reset));

        // A fresh credit balance can lift the live gate while stored utilization is still 100%.
        i.live_nodes.insert(
            "codex_vm:vm-c9".into(),
            json!({
                "availability_state": "available", "restricted": false, "restrict_reasons": [],
                "quota_util_7d_pct": 100, "quota_reset_7d_at_ms": reset,
            }),
        );
        let recovered = enrich_vm(&vm, &i, "admin", now);
        assert_eq!(recovered["restricted"], false);
        assert_eq!(recovered["availability"]["accept"], true);
    }

    #[test]
    fn vm_view_projects_health_verdict_mode_model_cooldowns_live_rpm_and_codex_sessions() {
        let now = 1_800_000_000_000.0;
        let mut i = ListInputs {
            routing: json!({"pool":{"max_primary_sessions":2,"max_subagents_per_session":3}}),
            ..Default::default()
        };
        i.live_nodes.insert(
            "codex_vm:vm-c9".into(),
            json!({
                "in_flight": 1,
                "active_sessions": 2,
                "recent_rpm": 19,
                "online_sessions": 1, "held_sessions": 1,
                "effective_max_concurrency": 2,
                "max_subagents_per_session": 3,
                "health_mode": "enforce",
                "health_verdict": {
                    "credential": { "kind": "valid" },
                    "capacity": [],
                    "path": { "kind": "ok" },
                    "schedulability": { "kind": "eligible" },
                    "findings": []
                },
                "model_cooldowns": [{
                    "model_scope": "model:gpt-5.4",
                    "reason": "rate_limit_429",
                    "cooldown_until_ms": (now + 30_000.0) as u64,
                    "cooldown_left_ms": 30_000
                }],
                "sessions": [
                    { "session_id": "sess-1", "inflight": 1, "is_primary": true, "held_until_ms": null, "subagents_running": 2, "subagents_queued": 1 },
                    { "session_id": "sess-2", "inflight": 0, "is_primary": true, "held_until_ms": (now + 240_000.0) as u64 }
                ]
            }),
        );
        let codex = json!({
            "id": "vm-c9",
            "platform": "openai",
            "codex": {},
            "has_refresh": true,
            "warmup": { "phase": "active" },
            "policy": { "maxSessions": 6, "sessionsOverride": true }
        });
        let out = enrich_vm(&codex, &i, "admin", now);
        assert_eq!(out["has_token"], json!(true));
        assert_eq!(out["warmup"], Value::Null);
        assert_eq!(out["rpm"], json!(19));
        assert_eq!(out["inflight"], json!(1));
        assert_eq!(out["effective_max_concurrency"], json!(2));
        // The idle session is listed but takes no seat.
        assert_eq!(out["session_active"], json!(1));
        assert_eq!(out["sessions"]["active"], json!(1));
        // The pool's two primary seats bind before the six total seats.
        assert_eq!(out["sessions"]["max"], json!(2));
        assert_eq!(out["sessions"]["items"].as_array().unwrap().len(), 2);
        assert_eq!(out["sessions"]["items"][0]["state"], json!("active"));
        assert_eq!(out["sessions"]["items"][1]["state"], json!("held"));
        assert_eq!(out["sessions"]["items"][0]["subagents_running"], 2);
        assert_eq!(out["sessions"]["items"][0]["subagents_queued"], 1);
        assert_eq!(out["sessions"]["items"][0]["subagents_max"], 3);
        assert_eq!(out["online_sessions"], 1);
        assert_eq!(out["held_sessions"], 1);
        assert_eq!(out["max_primary_sessions"], 2);
        assert_eq!(out["max_subagents_per_session"], 3);
        assert_eq!(out["health_mode"], json!("enforce"));
        assert_eq!(out["health_verdict"]["credential"]["kind"], json!("valid"));
        assert_eq!(
            out["model_cooldowns"][0]["model_scope"],
            json!("model:gpt-5.4")
        );
    }

    #[test]
    fn codex_view_isolates_claude_refresh_error_prefers_future_reset_and_live_queue_depth() {
        let now = 1_800_000_000_000.0;
        let expired = super::super::js::iso(now - 3_600_000.0);
        let fresh = super::super::js::iso(now + 2.5 * 86_400_000.0);
        let mut i = ListInputs {
            routing: json!({ "pool": { "reset_priority": true } }),
            ..ListInputs::default()
        };
        i.live_nodes.insert(
            "codex_vm:vm-cx-iso".into(),
            json!({ "in_flight": 1, "session_queue_depth": 3 }),
        );
        let codex = json!({
            "id": "vm-cx-iso",
            "platform": "openai",
            "codex": {},
            "claude": { "refresh_error": "credential_required" },
            "reset_7d": expired,
            "codex_usage": { "limits": { "reset_7d_at": fresh } }
        });
        let out = enrich_vm(&codex, &i, "admin", now);
        assert_eq!(out["refresh_error"], Value::Null);
        assert_eq!(out["schedule_level"], json!(5));
        assert_eq!(out["schedule_level_mode"], json!("auto"));
        assert_eq!(out["queue_depth"], json!(3));
    }

    #[test]
    fn codex_weekly_reset_ms_does_not_treat_5h_secondary_as_7d_reset() {
        let now = 1_800_000_000_000.0;
        let reset_2h = super::super::js::iso(now + 2.0 * 3_600_000.0);
        let reset_4d = super::super::js::iso(now + 4.5 * 86_400_000.0);
        let i = ListInputs {
            routing: json!({ "pool": { "reset_priority": true } }),
            ..ListInputs::default()
        };

        // Case A: primary is 7d (10080) with null reset, secondary has omitted minutes (defaults to 5h).
        let codex_5h_secondary = json!({
            "id": "vm-cx-5h-sec",
            "platform": "openai",
            "codex": {
                "extra": {
                    "codex_primary_window_minutes": 10080,
                    "codex_primary_reset_at": null,
                    "codex_secondary_window_minutes": null,
                    "codex_secondary_reset_at": reset_2h
                }
            }
        });
        assert_eq!(
            super::super::quota::codex_weekly_reset_ms(&codex_5h_secondary, now),
            None
        );
        let out_a = enrich_vm(&codex_5h_secondary, &i, "admin", now);
        assert_eq!(out_a["schedule_level"], json!(1));
        assert_eq!(out_a["schedule_level_mode"], json!("auto"));

        // Case B: both primary and secondary explicitly 300m (5h) -> must not be treated as 7d.
        let codex_both_5h = json!({
            "id": "vm-cx-both-5h",
            "platform": "openai",
            "codex": {
                "extra": {
                    "codex_primary_window_minutes": 300,
                    "codex_secondary_window_minutes": 300,
                    "codex_secondary_reset_at": reset_2h
                }
            }
        });
        assert_eq!(
            super::super::quota::codex_weekly_reset_ms(&codex_both_5h, now),
            None
        );

        // Case C: primary is 5h (300) and secondary has omitted minutes -> secondary IS 7d.
        let codex_inferred_7d = json!({
            "id": "vm-cx-inf-7d",
            "platform": "openai",
            "codex": {
                "extra": {
                    "codex_primary_window_minutes": 300,
                    "codex_primary_reset_at": reset_2h,
                    "codex_secondary_reset_at": reset_4d
                }
            }
        });
        assert_eq!(
            super::super::quota::codex_weekly_reset_ms(&codex_inferred_7d, now),
            Some(now + 4.5 * 86_400_000.0)
        );
        let out_c = enrich_vm(&codex_inferred_7d, &i, "admin", now);
        // 4.5d -> full_days = 4 -> tier = 7 - 4 = 3
        assert_eq!(out_c["schedule_level"], json!(3));
    }

    #[test]
    fn account_index_answers_exactly_what_the_account_scan_answers() {
        let probed = json!({ "last_probe": { "ok": true } });
        let seed = json!({});
        let row = |id: Value, vm: Value, email: Option<&str>, probe: &Value| {
            let mut a = json!({ "account_id": id, "vm_id": vm, "unified": probe });
            if let Some(e) = email {
                a["email"] = json!(e);
            }
            a
        };
        let accs = vec![
            // vm-1: a seed row first, then a leftover vm-keyed row, then the real account.
            row(json!("acct-seed"), json!("vm-1"), None, &seed),
            row(json!("vm-1"), Value::Null, None, &probed),
            row(json!("acct-1"), json!("vm-1"), Some("a@x"), &probed),
            row(json!("acct-1"), json!("vm-9"), Some("dup@x"), &probed),
            // vm-2 only matches by account_id == vm id.
            row(json!("vm-2"), json!("vm-x"), Some("b@x"), &probed),
            // A seed row reachable only through the uuid fallback.
            row(json!("acct-3"), Value::Null, None, &seed),
            // Non-string keys take the scan.
            row(json!(7), json!(7), Some("n@x"), &probed),
            row(json!("acct-4"), json!("vm-4"), Some("c@x"), &seed),
            row(json!("vm-4"), json!("vm-4"), Some("d@x"), &probed),
            // vm-5: a vm_id match ahead of an account_id match, both usable.
            row(json!("acct-5"), json!("vm-5"), Some("e@x"), &probed),
            row(json!("vm-5"), Value::Null, Some("f@x"), &probed),
        ];
        let vms = [
            json!({ "id": "vm-1" }),
            json!({ "id": "vm-1", "account_uuid": "acct-1" }),
            json!({ "id": "vm-1", "claude": { "account_uuid": "acct-1" } }),
            json!({ "id": "vm-1", "account_uuid": "acct-other" }),
            json!({ "id": "vm-2" }),
            json!({ "id": "vm-3", "account_uuid": "acct-3" }),
            json!({ "id": "vm-4" }),
            json!({ "id": "vm-4", "account_uuid": "acct-4" }),
            json!({ "id": "vm-5" }),
            json!({ "id": "vm-none", "account_uuid": "" }),
            json!({ "id": 7 }),
            json!({ "id": "vm-1", "account_uuid": 7 }),
            json!({}),
        ];
        let ix = AccountIndex::new(&accs);
        for vm in &vms {
            let scan = find_account(&accs, vm).map(|a| a as *const Value);
            let hit = ix.find(&accs, vm).map(|a| a as *const Value);
            assert_eq!(hit, scan, "vm {vm}");
        }
        // With an unknown uuid the real account wins over the seed and leftover rows ahead of it.
        assert_eq!(ix.find(&accs, &vms[3]), Some(&accs[2]));
        // Without a uuid the vm-keyed row is not a leftover and is the first match.
        assert_eq!(ix.find(&accs, &vms[0]), Some(&accs[1]));
        // A slice that is not the indexed one falls back to the scan.
        assert_eq!(
            ix.find(&accs[..2], &vms[0]),
            find_account(&accs[..2], &vms[0])
        );
        // The list build memoizes the index over the snapshot.
        let i = ListInputs {
            account_snapshot: Some(json!({ "accounts": accs.clone() })),
            ..Default::default()
        };
        let out = enrich_vm(
            &json!({ "id": "vm-2", "platform": "anthropic" }),
            &i,
            "admin",
            0.0,
        );
        assert!(i.account_index.get().is_some());
        assert_eq!(out["id"], "vm-2");
    }

    #[test]
    fn proxy_index_matches_linear_lookup_for_bound_vm_and_proxy_id() {
        let proxies = vec![
            json!({ "id": "px-1", "bound_vm_id": "vm-1", "host": "1.1.1.1" }),
            json!({ "id": "px-2", "bound_vm_ids": ["vm-2", "vm-3"], "host": "2.2.2.2" }),
            json!({ "id": "px-2", "bound_vm_id": "vm-2", "host": "2.2.2.9" }),
            json!({ "id": "px-free", "host": "3.3.3.3" }),
            json!({ "id": 99, "host": "4.4.4.4" }),
        ];
        let ix = ProxyIndex::new(&proxies);
        let cases: &[(&str, Option<Value>)] = &[
            ("vm-1", None),
            ("vm-2", Some(json!("px-free"))),
            ("vm-3", None),
            ("vm-unbound", Some(json!("px-free"))),
            ("vm-dup-id", Some(json!("px-2"))),
            ("vm-num-id", Some(json!(99))),
            ("vm-miss", Some(json!("px-missing"))),
            ("", Some(json!("px-1"))),
            ("", None),
        ];
        for (vid, pid) in cases {
            let scan = find_proxy_linear(&proxies, vid, pid.as_ref()).map(|p| p as *const Value);
            let hit = ix
                .find(&proxies, vid, pid.as_ref())
                .map(|p| p as *const Value);
            assert_eq!(hit, scan, "vid={vid:?} pid={pid:?}");
        }
        // Length mismatch falls back safely to linear lookup.
        assert_eq!(
            ix.find(&proxies[..2], "vm-2", None),
            find_proxy_linear(&proxies[..2], "vm-2", None)
        );
        // Enriching a VM memoizes proxy_index on ListInputs.
        let i = ListInputs {
            proxy_pool: Some(json!({ "proxies": proxies })),
            ..Default::default()
        };
        let out = enrich_vm(
            &json!({ "id": "vm-3", "platform": "anthropic" }),
            &i,
            "admin",
            0.0,
        );
        assert!(i.proxy_index.get().is_some());
        assert_eq!(out["proxy"]["host"], "2.2.2.2");
        // A leftover reverse listing must not replace the slot's current or deleted exit.
        for id in ["px-free", "px-missing"] {
            let vm = json!({"id":"vm-2", "proxy_id":"px-2", "proxy":{"id":id}});
            let out = enrich_vm(&vm, &i, "admin", 0.0);
            assert_eq!(out["proxy_id"], id);
            assert_ne!(out["proxy"]["host"], "2.2.2.2");
            assert_eq!(ix.find(&proxies[..2], "vm-2", Some(&json!(id))), None);
        }
    }
}
