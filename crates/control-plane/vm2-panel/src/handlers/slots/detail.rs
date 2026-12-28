//! `GET /api/panel/vms/:id` (panel-routes.mjs:6416-6441 + panel-api.mjs:1229-1432 `buildVmDetail`):
//! the drawer view of one slot — the list projection plus account, billing detail, official-CC
//! status and kernel health. Live facts come from [`DetailFacts`] (slot data source).

use super::billing::{
    apply_cost_fields, apply_lifetime_usage, clear_account_counters, cost_since_change,
    index_billing_accounts, index_lifetime_accounts, lookup_billing, scoped_billing_uuid,
};
use super::js::{Obj, at, num, number_or0, or_null, string, truthy};
use super::quota::quota_from_account;
use super::summary::normalize_owner;
use super::view::{DetailExtras, ListInputs, enrich_vm_with, find_account};
use serde_json::{Map, Value, json};

/// Live facts only the detail view reads (besides the list inputs).
#[derive(Clone, Debug, Default)]
pub struct DetailFacts {
    /// `lifecycleTracker.getSlotLifecycleDetailAsync(id)` (`None` = no tracker; `Some(Null)` = failed).
    pub lifecycle_detail: Option<Value>,
    /// `supplierTagStore.get('vm', id)`.
    pub supplier_tag: Option<Value>,
    /// `slotRegistry.resolveSlotIdentity(id)`.
    pub slot_identity: Option<Value>,
    /// Raw `rustKernelHealth` of the slot kernel (`None` = no health callback).
    pub kernel_health: Option<Value>,
    /// `readSlotProcessStatus(...)` result (`{ telemetry, process_topology }`).
    pub process_status: Value,
    /// `readOfficialCcStatus(cli-home)`.
    pub official_cc: Value,
    /// `requestLog.costByModel({ vmId, accountId })`.
    pub cost_by_model: Vec<Value>,
    /// `requestLog.vmUsageStats({ vmId, days: 30 })`.
    pub usage_stats: Value,
    /// `requestLog.costBetween(...)` rows for the last closed 5h / 7d windows.
    pub prev_window_costs: Map<String, Value>,
}

/// PANELSLOT: what `buildAccountBilling` hands `requestLog` (panel-api.mjs:1340-1347 → :3787):
/// `vmId: summary.id`, `accountId: acc?.account_id || summary.account_uuid` and the closed 5h / 7d
/// windows of `acc?.window_history` (`closedWindowView` :3768 asks `costBetween` over
/// `[win.start, Date.parse(win.end) - 1]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillingScope {
    pub vm_id: Option<Value>,
    pub account_id: Option<Value>,
    /// `(key, start, until_ms)` for `5h` / `7d` (only windows `lastClosedWindow` finds).
    pub closed_windows: Vec<(&'static str, Value, f64)>,
    /// The billing aggregate has a cost row for the slot (`lookupBilling(...)` truthy).
    pub has_cost: bool,
    /// The caller is a tenant and the slot changed tenants: when (ms; `Some(None)` = unknown).
    pub owner_change: Option<Option<i64>>,
    /// The drawer's clock (`Date.now()` of the build; `vmUsageStats` reads the Shanghai day
    /// start from it, the closed windows were picked with it).
    pub now: f64,
}

impl BillingScope {
    /// `if (!cost && !byModel.length) return null` (panel-api.mjs:1840): Node asks
    /// `vmUsageStats` and `costBetween` only after `costByModel` found rows or the slot has a
    /// cost row; a slot without usage costs one read, not four.
    pub fn reads_beyond_by_model(&self, by_model: &[Value]) -> bool {
        self.has_cost || !by_model.is_empty()
    }
}

/// The drawer's summary + matched account row (`summarizeVm` → `enrichVm` → `findAccount`), the
/// same path [`build_vm_detail`] takes.
fn detail_summary(
    raw: &Value,
    inputs: &ListInputs,
    facts: &DetailFacts,
    role: &str,
    owner_user_id: Option<&str>,
    has_tracker: bool,
    now: f64,
) -> (Option<Value>, Value, Option<Value>) {
    let lc = facts
        .lifecycle_detail
        .as_ref()
        .filter(|v| truthy(Some(v)))
        .map(|d| scope_lifecycle_detail_for_role(d, role, owner_user_id, raw.get("owner_user_id")));
    let summary_raw = super::summary::summarize_vm_with_routing(raw, now, Some(&inputs.routing));
    let ex = DetailExtras {
        lifecycle: match &lc {
            Some(d) => Some(
                d.get("credential_lifecycle")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            None if has_tracker => Some(Value::Null),
            None => None,
        },
        aggregate: match &lc {
            Some(d) => Some(
                d.get("credential_aggregate")
                    .cloned()
                    .unwrap_or(Value::Null),
            ),
            None if has_tracker => Some(Value::Null),
            None => None,
        },
        history: match &lc {
            Some(d) => Some(d.get("credential_history").cloned().unwrap_or(Value::Null)),
            None if has_tracker => Some(json!([])),
            None => None,
        },
        supplier_tag: Some(facts.supplier_tag.clone().filter(|v| truthy(Some(v)))),
        slot_identity: Some(facts.slot_identity.clone().filter(|v| truthy(Some(v)))),
    };
    let summary = enrich_vm_with(&summary_raw, inputs, role, now, &ex);
    let accounts = inputs
        .account_snapshot
        .as_ref()
        .and_then(|s| s.get("accounts"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let acc = find_account(accounts, &summary).cloned();
    (lc, summary, acc)
}

/// [`BillingScope`] of one slot (the inputs of the drawer's usage-log reads).
pub fn detail_billing_scope(
    raw: &Value,
    inputs: &ListInputs,
    facts: &DetailFacts,
    role: &str,
    owner_user_id: Option<&str>,
    has_tracker: bool,
    now: f64,
) -> BillingScope {
    let (_, summary, acc) =
        detail_summary(raw, inputs, facts, role, owner_user_id, has_tracker, now);
    let codex_org = super::summary::is_codex_vm_val(&summary)
        .then(|| summary.get("org_uuid"))
        .flatten();
    let account_id = super::js::or(&[
        scoped_billing_uuid(&summary),
        at(acc.as_ref(), "account_id"),
        summary.get("account_uuid"),
        codex_org,
    ])
    .filter(|v| truthy(Some(v)))
    .cloned();
    let history = at(acc.as_ref(), "window_history");
    let mut closed_windows = Vec::new();
    for key in ["5h", "7d"] {
        if let Some(w) = last_closed_window(history, key, now) {
            let end = super::js::date_parse(&super::js::string_or_empty(w.get("end")))
                .unwrap_or(f64::NAN);
            closed_windows.push((
                key,
                w.get("start").cloned().unwrap_or(Value::Null),
                end - 1.0,
            ));
        }
    }
    let since_change = cost_since_change(inputs, &summary);
    let owner_change = since_change
        .as_ref()
        .and_then(|_| inputs.billing_restarted.get(&string(summary.get("id"))))
        .copied();
    // Legacy VM-keyed snapshots lack the Codex organization carried by the list summary.
    let has_shared_cost = inputs
        .billing
        .as_ref()
        .filter(|b| truthy(Some(b)))
        .is_some_and(|b| {
            let idx = index_billing_accounts(b);
            lookup_billing(&idx, &summary).is_some()
        });
    BillingScope {
        vm_id: summary.get("id").filter(|v| truthy(Some(v))).cloned(),
        account_id,
        closed_windows,
        has_cost: since_change.map_or(has_shared_cost, |(cost, _)| cost.is_some()),
        owner_change,
        now,
    }
}

/// `scopeLifecycleDetailForRole(detail, { role, ownerUserId, vmOwnerUserId })` (panel-api.mjs:3198).
pub fn scope_lifecycle_detail_for_role(
    detail: &Value,
    role: &str,
    owner: Option<&str>,
    vm_owner: Option<&Value>,
) -> Value {
    if !truthy(Some(detail)) || role != "user" {
        return detail.clone();
    }
    let owner = normalize_owner(owner.map(|s| json!(s)).as_ref());
    let slot_mine = owner.is_some() && normalize_owner(vm_owner) == owner;
    let own_current = |row: &Value| {
        if !truthy(Some(row)) || owner.is_none() {
            return false;
        }
        match normalize_owner(row.get("owner_user_id")) {
            None => slot_mine,
            Some(r) => Some(r) == owner,
        }
    };
    let own_history = |row: &Value| {
        truthy(Some(row)) && owner.is_some() && normalize_owner(row.get("owner_user_id")) == owner
    };
    let strip = |row: &Value| {
        let mut m = super::js::clone_obj(Some(row));
        m.insert("actor".into(), Value::Null);
        Value::Object(m)
    };
    let mut out = super::js::clone_obj(Some(detail));
    let cur = detail
        .get("credential_lifecycle")
        .cloned()
        .unwrap_or(Value::Null);
    out.insert(
        "credential_lifecycle".into(),
        if own_current(&cur) {
            strip(&cur)
        } else {
            Value::Null
        },
    );
    out.insert("credential_aggregate".into(), Value::Null);
    let hist: Vec<Value> = detail
        .get("credential_history")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|r| own_history(r)).map(strip).collect())
        .unwrap_or_default();
    out.insert("credential_history".into(), Value::Array(hist));
    Value::Object(out)
}

fn finite_number(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        _ => {
            let n = super::js::number(v);
            if n.is_finite() { num(n) } else { Value::Null }
        }
    }
}

fn telemetry_iso(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) if super::js::date_parse(s).is_some() => json!(s),
        _ => Value::Null,
    }
}

fn telemetry_error(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s))
            if !s.is_empty()
                && s.len() <= 64
                && s.as_bytes()[0].is_ascii_lowercase()
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') =>
        {
            json!(s)
        }
        _ => Value::Null,
    }
}

fn telemetry_count(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.fract() == 0.0 && *f >= 0.0 && *f <= 9_007_199_254_740_991.0),
        _ => None,
    }
}

fn public_telemetry_state(v: Option<&Value>) -> Value {
    let Some(t) = v else { return Value::Null };
    if !matches!(t.get("enabled"), Some(Value::Bool(_))) {
        return Value::Null;
    }
    let st = t.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(
        st,
        "disabled" | "idle" | "waiting_credentials" | "waiting_egress" | "uploading" | "error"
    ) {
        return Value::Null;
    }
    let pending = finite_number(t.get("pending_events"));
    let Some(p) = pending.as_f64().filter(|f| f.fract() == 0.0 && *f >= 0.0) else {
        return Value::Null;
    };
    json!({
        "enabled": t["enabled"],
        "state": st,
        "pending_events": num(p),
        "last_upload_at": telemetry_iso(t.get("last_upload_at")),
        "last_error": telemetry_error(t.get("last_error")),
    })
}

pub fn named_kernel(h: Option<&Value>) -> &'static str {
    let Some(Value::Object(_)) = h else { return "" };
    let variant =
        super::js::trim(&super::js::string_or_empty(at(h, "runtime_variant"))).to_lowercase();
    if variant == "crag-v2" {
        return "crag-v2";
    }
    if !variant.is_empty() {
        return "cli-node";
    }
    let plane = vm2_slot::engine::normalize_kernel_dataplane(
        at(h, "dataplane")
            .map(vm2_slot::json_bridge::from_serde)
            .as_ref(),
        true,
    );
    if plane.is_empty() {
        return "";
    }
    let ver_src = super::js::coalesce(&[at(h, "kernel_version"), at(h, "crag_kernel_version")]);
    let ver = vm2_slot::engine::normalize_crag_kernel_version(
        ver_src.map(vm2_slot::json_bridge::from_serde).as_ref(),
        true,
    );
    if plane == "crag" && ver == Some("v2") {
        "crag-v2"
    } else {
        "cli-node"
    }
}

/// `toPublicKernelHealth(health, 'rust')` (transport/rust-kernel-client.mjs:1140).
pub fn to_public_kernel_health(h: Option<&Value>) -> Value {
    let process_up = truthy(at(h, "ok"))
        || super::js::number(at(h, "status")) == 200.0
        || at(h, "engine").and_then(Value::as_str) == Some("rust")
        || truthy(at(h, "worker_version"));
    let process_up = truthy(h) && process_up;
    let cli_ready = if at(h, "ready") == Some(&Value::Bool(false))
        || at(h, "license_valid") == Some(&Value::Bool(false))
    {
        false
    } else if !super::js::present(at(h, "ready_slots")) {
        true
    } else {
        let n = super::js::number(at(h, "ready_slots"));
        n.is_finite() && n > 0.0
    };
    let reachable = process_up
        && at(h, "healthy") != Some(&Value::Bool(false))
        && at(h, "recovering") != Some(&Value::Bool(true))
        && cli_ready;
    let crag = if named_kernel(h) == "crag-v2" {
        crag_telemetry_status(at(h, "telemetry"))
    } else {
        Value::Null
    };
    let mut o = Obj::new();
    o.set("reachable", reachable)
        .set("process_up", process_up)
        .set("status", super::js::coalesce_null(&[at(h, "status")]))
        .set(
            "worker_version",
            or_null(&[at(h, "worker_version"), at(h, "version")]),
        )
        .set(
            "engine",
            super::js::or(&[at(h, "engine")])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("rust")),
        )
        .set("provider", super::js::coalesce_null(&[at(h, "provider")]))
        .set("ready_slots", finite_number(at(h, "ready_slots")))
        .set("closed_slots", finite_number(at(h, "closed_slots")))
        .set("cli_restarts", finite_number(at(h, "cli_restarts")))
        .set(
            "recovering",
            at(h, "recovering") == Some(&Value::Bool(true)),
        )
        .set("healthy", at(h, "healthy") != Some(&Value::Bool(false)))
        .set("unhealthy_reason", or_null(&[at(h, "unhealthy_reason")]))
        .set("cli_pid", finite_number(at(h, "cli_pid")))
        .set(
            "vm_telemetry",
            at(h, "vm_telemetry") == Some(&Value::Bool(true)),
        )
        .set(
            "telemetry_ready",
            at(h, "telemetry_ready") == Some(&Value::Bool(true)),
        )
        .set("telemetry", public_telemetry_state(at(h, "telemetry")));
    if !crag.is_null() {
        o.set("crag_telemetry", crag);
    }
    o.set(
        "error_code",
        if reachable {
            Value::Null
        } else {
            super::js::or(&[at(h, "code")])
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or(json!("rust_worker_unavailable"))
        },
    );
    o.build()
}

/// `sanitizeCragTelemetryStatus(raw)`.
pub fn crag_telemetry_status(raw: Option<&Value>) -> Value {
    let Some(Value::Object(_)) = raw else {
        return Value::Null;
    };
    if !matches!(at(raw, "enabled"), Some(Value::Bool(_)))
        || !matches!(at(raw, "upload_confirmed"), Some(Value::Bool(_)))
    {
        return Value::Null;
    }
    json!({
        "enabled": at(raw, "enabled"),
        "opted_out": at(raw, "opted_out") == Some(&Value::Bool(true)),
        "upload_confirmed": at(raw, "upload_confirmed"),
        "last_upload_at": telemetry_iso(at(raw, "last_upload_at")),
        "last_attempt_at": telemetry_iso(at(raw, "last_attempt_at")),
        "last_error": telemetry_error(at(raw, "last_error")),
        "audit_write_error": telemetry_error(at(raw, "audit_write_error")),
        "pending_events": num(telemetry_count(at(raw, "pending_events")).unwrap_or(0.0)),
        "sent_events_total": num(telemetry_count(at(raw, "sent_events_total")).unwrap_or(0.0)),
        "failed_batches_total": num(telemetry_count(at(raw, "failed_batches_total")).unwrap_or(0.0)),
    })
}

fn period_view(row: Option<&Value>) -> Option<Value> {
    let Some(r @ Value::Object(_)) = row else {
        return None;
    };
    let n = |k: &str| num(number_or0(r.get(k)));
    Some(json!({
        "requests": n("requests"),
        "input_tokens": n("input_tokens"),
        "output_tokens": n("output_tokens"),
        "cache_read_tokens": n("cache_read_tokens"),
        "cache_creation_tokens": n("cache_creation_tokens"),
        "input_cost": n("input_cost"),
        "output_cost": n("output_cost"),
        "cache_read_cost": n("cache_read_cost"),
        "cache_creation_cost": n("cache_creation_cost"),
        "cache_cost": num(number_or0(r.get("cache_read_cost")) + number_or0(r.get("cache_creation_cost"))),
        "total_cost": n("total_cost"),
    }))
}

fn token_total(r: Option<&Value>) -> f64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .map(|k| number_or0(at(r, k)))
    .sum()
}

fn flat_period(cost: Option<&Value>, prefix: &str, with_split: bool) -> Value {
    let n = |k: &str| num(number_or0(at(cost, &format!("{prefix}_{k}"))));
    if !with_split {
        return json!({
            "requests": n("requests"), "input_tokens": 0, "output_tokens": 0, "cache_read_tokens": 0,
            "cache_creation_tokens": 0, "input_cost": 0, "output_cost": 0, "cache_cost": 0,
            "cache_read_cost": 0, "cache_creation_cost": 0, "total_cost": n("cost"),
        });
    }
    json!({
        "requests": n("requests"),
        "input_tokens": n("input_tokens"),
        "output_tokens": n("output_tokens"),
        "cache_read_tokens": n("cache_read_tokens"),
        "cache_creation_tokens": n("cache_creation_tokens"),
        "input_cost": n("input_cost"),
        "output_cost": n("output_cost"),
        "cache_cost": n("cache_cost"),
        "cache_read_cost": 0,
        "cache_creation_cost": 0,
        "total_cost": n("cost"),
    })
}

pub fn last_closed_window(history: Option<&Value>, key: &str, now: f64) -> Option<Value> {
    let slot = at(history, key);
    let cur = at(slot, "current");
    let cur_ms = super::quota::parse_reset_ms(at(cur, "reset"));
    if truthy(cur) && cur_ms.is_finite() && cur_ms <= now {
        let span = if key == "5h" {
            5.0 * 3_600_000.0
        } else {
            7.0 * 86_400_000.0
        };
        return Some(json!({
            "start": super::js::iso(cur_ms - span),
            "end": super::js::iso(cur_ms),
            "used_ratio": num(super::js::number(at(cur, "used_ratio"))),
        }));
    }
    at(slot, "prev").filter(|v| truthy(Some(v))).cloned()
}

fn closed_window_view(history: Option<&Value>, key: &str, facts: &DetailFacts, now: f64) -> Value {
    let Some(win) = last_closed_window(history, key, now) else {
        return Value::Null;
    };
    let row = facts.prev_window_costs.get(key).filter(|v| truthy(Some(v)));
    let mut o = Obj::new();
    o.set("start", win["start"].clone())
        .set("end", win["end"].clone())
        .set("used_ratio", win["used_ratio"].clone());
    o.spread(Some(&period_view(row).unwrap_or_else(|| {
        period_view(Some(&json!({}))).unwrap_or_default()
    })));
    o.set("tokens", num(token_total(row)))
        .set("unpriced", num(number_or0(at(row, "unpriced"))));
    o.build()
}

fn project_window_remaining(
    live: Option<&Value>,
    closed: &Value,
    spent: Option<&Value>,
    covered: Option<&Value>,
) -> Value {
    if at(live, "status").and_then(Value::as_str) == Some("ok")
        && super::js::present(at(live, "total_usd"))
    {
        return json!({ "source": "current", "total_usd": at(live, "total_usd"), "remaining_usd": at(live, "remaining_usd") });
    }
    let none = json!({ "source": null, "total_usd": null, "remaining_usd": null });
    let ratio = super::js::number(closed.get("used_ratio"));
    let cost = super::js::number(closed.get("total_cost"));
    // `cost > 0` is false for NaN too (Node `!(cost > 0)`).
    if !ratio.is_finite()
        || ratio < 0.05
        || cost.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
    {
        return none;
    }
    if super::js::number(closed.get("unpriced")) > 0.0 {
        return none;
    }
    let start =
        super::js::date_parse(&super::js::string_or_empty(closed.get("start"))).unwrap_or(f64::NAN);
    let cov = super::js::date_parse(&super::js::string_or_empty(covered)).unwrap_or(f64::NAN);
    if !start.is_finite() || !cov.is_finite() || cov > start {
        return none;
    }
    let total = cost / ratio.min(1.0);
    let r6 = |v: f64| super::js::round(v * 1e6) / 1e6;
    json!({
        "source": "previous",
        "total_usd": num(r6(total)),
        "remaining_usd": num(r6((total - number_or0(spent)).max(0.0))),
    })
}

/// `buildAccountBilling(cost, billing, {...})`.
#[allow(clippy::too_many_arguments)]
fn build_account_billing(
    cost: Option<&Value>,
    billing: Option<&Value>,
    vm_id: Option<&Value>,
    account_id: Option<&Value>,
    history: Option<&Value>,
    estimate5h: Option<&Value>,
    covered: Option<&Value>,
    facts: &DetailFacts,
    now: f64,
) -> Value {
    if cost.is_none() && !truthy(vm_id) && !truthy(account_id) {
        return Value::Null;
    }
    let today = period_view(at(cost, "today")).unwrap_or_else(|| flat_period(cost, "today", true));
    let w5 =
        period_view(at(cost, "window_5h")).unwrap_or_else(|| flat_period(cost, "window_5h", true));
    let w7 =
        period_view(at(cost, "window_7d")).unwrap_or_else(|| flat_period(cost, "window_7d", false));
    let total = period_view(cost);
    if cost.is_none() && facts.cost_by_model.is_empty() {
        return Value::Null;
    }
    let prev5 = closed_window_view(history, "5h", facts, now);
    let prev7 = closed_window_view(history, "7d", facts, now);
    let t = |k: &str| {
        total
            .as_ref()
            .and_then(|x| x.get(k))
            .cloned()
            .filter(|v| truthy(Some(v)))
            .unwrap_or(json!(0))
    };
    json!({
        "source": super::js::or(&[at(billing, "source")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("anthropic-official")),
        "currency": super::js::or(&[at(billing, "currency")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("USD")),
        "today_start": or_null(&[at(billing, "today_start")]),
        "window_5h_start": or_null(&[at(billing, "window_5h_start")]),
        "window_7d_start": or_null(&[at(billing, "window_7d_start")]),
        "today": today,
        "window_5h": w5,
        "window_7d": w7,
        "prev_window_5h": prev5,
        "prev_window_7d": prev7,
        "window_5h_projection": project_window_remaining(estimate5h, &prev5, w5.get("total_cost"), covered),
        "total": total.clone().unwrap_or(Value::Null),
        "by_model": facts.cost_by_model,
        "usage_stats": if truthy(vm_id) { facts.usage_stats.clone() } else { Value::Null },
        "today_cost": super::js::or(&[today.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "total_cost": t("total_cost"),
        "window_5h_cost": super::js::or(&[w5.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "window_7d_cost": super::js::or(&[w7.get("total_cost")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "today_requests": super::js::or(&[today.get("requests")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!(0)),
        "requests": t("requests"),
        "input_cost": t("input_cost"),
        "output_cost": t("output_cost"),
        "cache_cost": t("cache_cost"),
    })
}

/// `buildVmDetail({...})` → `Ok(payload)` / `Err((status, body))`.
// One argument per Node input of buildVmDetail.
#[allow(clippy::too_many_arguments)]
pub fn build_vm_detail(
    id: &str,
    raw: Option<&Value>,
    fleet: &[Value],
    inputs: &ListInputs,
    facts: &DetailFacts,
    role: &str,
    owner_user_id: Option<&str>,
    has_tracker: bool,
    now: f64,
) -> Result<Value, (u16, Value)> {
    let Some(raw) = raw else {
        return Err((
            404,
            json!({ "ok": false, "error": { "type": "not_found_error", "code": "vm_not_found", "message": format!("VM '{id}' not found") } }),
        ));
    };
    let (lc, mut summary, mut acc) =
        detail_summary(raw, inputs, facts, role, owner_user_id, has_tracker, now);
    let billing = inputs.billing.as_ref().filter(|b| truthy(Some(b)));
    let (cost, covered) = match cost_since_change(inputs, &summary) {
        Some(since_change) => {
            for v in [Some(&mut summary), acc.as_mut()].into_iter().flatten() {
                if let Value::Object(m) = v {
                    clear_account_counters(m);
                }
            }
            since_change
        }
        None => (
            billing.and_then(|b| {
                let idx = index_billing_accounts(b);
                lookup_billing(&idx, &summary).cloned()
            }),
            billing.and_then(|b| b.get("log_coverage_start")).cloned(),
        ),
    };
    if let Value::Object(m) = &mut summary {
        apply_cost_fields(m, cost.as_ref(), covered.as_ref(), now);
        if let Some(lifetime) = billing.and_then(index_lifetime_accounts) {
            apply_lifetime_usage(m, &lifetime);
        }
    }
    let _ = fleet;
    let codex_org = super::summary::is_codex_vm_val(&summary)
        .then(|| summary.get("org_uuid"))
        .flatten();
    let account_id = super::js::or(&[
        scoped_billing_uuid(&summary),
        at(acc.as_ref(), "account_id"),
        summary.get("account_uuid"),
        codex_org,
    ])
    .filter(|v| truthy(Some(v)))
    .cloned();
    let detail = build_account_billing(
        cost.as_ref(),
        billing,
        summary.get("id"),
        account_id.as_ref(),
        at(acc.as_ref(), "window_history"),
        summary.get("estimate_5h"),
        covered.as_ref(),
        facts,
        now,
    );
    let resolved_engine = summary
        .get("resolved_inference_engine")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(json!("rust"));
    let rust_health = facts
        .kernel_health
        .as_ref()
        .map(|h| to_public_kernel_health(Some(h)));
    let active_engine = if rust_health
        .as_ref()
        .is_some_and(|h| truthy(h.get("reachable")))
    {
        json!("rust")
    } else {
        Value::Null
    };
    let account = acc.as_ref().map(|a| {
        let q = quota_from_account(Some(a), Some(&inputs.quota_config), now);
        let mut o = Obj::new();
        o.set(
            "account_id",
            a.get("account_id").cloned().unwrap_or(Value::Null),
        );
        o.spread(Some(&q));
        if super::summary::is_codex_vm_val(&summary) {
            for key in [
                "utilization_5h",
                "utilization_7d",
                "reset_5h",
                "reset_7d",
                "status_5h",
                "status_7d",
                "codex_usage",
            ] {
                o.set(key, summary[key].clone());
            }
        }
        o.opt("inflight", a.get("inflight").cloned())
            .opt("max_concurrency", a.get("max_concurrency").cloned())
            .set(
                "rpm",
                super::js::or(&[a.get("rpm")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "max_rpm",
                super::js::coalesce(&[a.get("max_rpm")])
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .opt("requests", a.get("requests").cloned())
            .opt("tokens_in", a.get("tokens_in").cloned())
            .opt("tokens_out", a.get("tokens_out").cloned())
            .set(
                "cache_read_tokens",
                super::js::or(&[a.get("cache_read_tokens")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "cache_creation_tokens",
                super::js::or(&[a.get("cache_creation_tokens")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "today_cost",
                super::js::or(&[at(cost.as_ref(), "today_cost")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "total_cost",
                super::js::or(&[at(cost.as_ref(), "total_cost")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "window_5h_cost",
                super::js::or(&[at(cost.as_ref(), "window_5h_cost")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .set(
                "window_7d_cost",
                super::js::or(&[at(cost.as_ref(), "window_7d_cost")])
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or(json!(0)),
            )
            .opt("last_blocked", a.get("last_blocked").cloned())
            .set(
                "recent",
                match a.get("recent_allocations") {
                    Some(Value::Array(r)) => {
                        Value::Array(r.iter().rev().take(10).rev().cloned().collect())
                    }
                    _ => json!([]),
                },
            )
            .set(
                "runtime_window",
                runtime_window(inputs, a.get("account_id")),
            );
        o.build()
    });
    let mut kernel = Obj::new();
    kernel.spread(Some(&facts.process_status));
    kernel
        .set("credential_owner", "go")
        .set(
            "configured_engine",
            or_null(&[summary.get("inference_engine")]),
        )
        .set("resolved_engine", resolved_engine)
        .set("active_engine", active_engine)
        .set("go_health", Value::Null)
        .set("rust_health", rust_health.unwrap_or(Value::Null));
    let mut data = Obj::new();
    data.set("vm", summary.clone());
    if let Some(d) = &lc {
        data.set(
            "credential_lifecycle",
            d.get("credential_lifecycle")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .set(
            "credential_aggregate",
            d.get("credential_aggregate")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .set(
            "credential_history",
            d.get("credential_history").cloned().unwrap_or(Value::Null),
        );
    }
    data.set("proxy", or_null(&[summary.get("proxy")]))
        .set(
            "proxy_pool",
            super::list::summarize_proxy_pool(inputs.proxy_pool.as_ref()),
        )
        .set("billing", detail)
        .set("account", account.unwrap_or(Value::Null))
        .set("official_cc", facts.official_cc.clone())
        .set("kernel", kernel.build());
    Ok(json!({ "ok": true, "data": data.build() }))
}

fn runtime_window(inputs: &ListInputs, account_id: Option<&Value>) -> Value {
    let Some(map) = inputs.runtime_by_id.as_ref() else {
        return Value::Null;
    };
    let Some(state) = map.get(&string(account_id)).filter(|v| truthy(Some(v))) else {
        return Value::Null;
    };
    let mut o = Obj::new();
    for k in [
        "rate_limited_at",
        "rate_limit_reset_at",
        "overload_until",
        "session_window_start",
        "session_window_end",
        "session_window_status",
    ] {
        o.opt(k, state.get(k).cloned());
    }
    o.build()
}

/// `path.split('/').pop()` → the raw `:id` segment.
pub fn last_segment(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or("")
}
