//! `GET /api/panel/vms/:id` (panel-routes.mjs:6416-6441 + panel-api.mjs:1229-1432 `buildVmDetail`):
//! the drawer view of one slot — the list projection plus account, billing detail, official-CC
//! status and kernel health. Live facts come from [`DetailFacts`] (slot data source).

use super::billing::{
    apply_cost_fields, apply_lifetime_usage, clear_account_counters, cost_since_change,
    estimate_window, index_billing_accounts, index_lifetime_accounts, lookup_billing,
    scoped_billing_uuid,
};
use super::js::{Obj, at, num, number_or0, or_null, string, truthy};
use super::quota::{
    WINDOW_5H_MS, WINDOW_7D_MS, parse_reset_ms, quota_from_account, to_percent_used,
};
use super::summary::normalize_owner;
use super::view::{DetailExtras, ListInputs, enrich_vm_with, find_account};
use serde_json::{Map, Value, json};
use vm2_store::repos::credential_window_summaries::{
    WINDOW_STATUS_CLOSED, WindowSummaryRecord, same_cycle_end,
};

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
    /// Persisted statistical-result-only cycle summaries for the active `(slot_id, credential_key)`.
    pub persisted_window_summaries: Vec<WindowSummaryRecord>,
}

/// Live snapshot of an active open 5H or 7D cycle for monotonic persistence into
/// `credential_window_summaries`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OpenWindowSnapshot {
    pub key: &'static str,
    pub start: String,
    pub end: String,
    pub used_ratio: f64,
    pub period: Value,
    pub unpriced: i64,
    pub coverage_complete: bool,
}

/// Closed window metadata for persisting a sealed cycle summary.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClosedWindowMeta {
    pub key: &'static str,
    pub start: String,
    pub end: String,
    pub used_ratio: f64,
    pub coverage_complete: bool,
}

/// PANELSLOT: what `buildAccountBilling` hands `requestLog` (panel-api.mjs:1340-1347 → :3787):
/// `vmId: summary.id`, `accountId: acc?.account_id || summary.account_uuid` and the closed 5h / 7d
/// windows of `acc?.window_history` (`closedWindowView` :3768 asks `costBetween` over
/// `[win.start, Date.parse(win.end) - 1]`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillingScope {
    pub vm_id: Option<Value>,
    pub account_id: Option<Value>,
    /// Canonical single-credential identity key (strictly `None` when unbound).
    pub credential_key: Option<String>,
    /// Provider name (`"anthropic"` | `"openai"` | `"gemini"`).
    pub provider: String,
    /// Active owner_user_id on the slot (for tenant scoping of persisted window summaries).
    pub owner_user_id: Option<String>,
    /// Active credential lifecycle id when present.
    pub lifecycle_id: Option<String>,
    /// Epoch milliseconds when the active credential was loaded onto this slot, if known.
    /// Used to clamp raw `usage_logs` reads on reused slots so a newly bound credential never
    /// absorbs a prior credential's traffic into its own `credential_window_summaries`.
    pub credential_loaded_at_ms: Option<i64>,
    /// Role of caller (`"admin"`, `"super"`, `"user"`).
    pub caller_role: String,
    /// `(key, start, until_ms)` for `5h` / `7d` (only windows `lastClosedWindow` finds).
    pub closed_windows: Vec<(&'static str, Value, f64)>,
    /// Structured metadata for closed windows (used to seal summaries monotonically).
    pub closed_window_meta: Vec<ClosedWindowMeta>,
    /// Active open 5h / 7d cycles (used to persist monotonic statistical snapshots).
    pub open_windows: Vec<OpenWindowSnapshot>,
    /// The billing aggregate has a cost row for the slot (`lookupBilling(...)` truthy).
    pub has_cost: bool,
    /// The caller is a tenant and the slot changed tenants: when (ms; `Some(None)` = unknown).
    pub owner_change: Option<Option<i64>>,
    /// The drawer's clock (`Date.now()` of the build; `vmUsageStats` reads the Shanghai day
    /// start from it, the closed windows were picked with it).
    pub now: f64,
}

impl BillingScope {
    /// True when the drawer should query `vmUsageStats` beyond `costByModel`.
    pub fn reads_beyond_by_model(&self, by_model: &[Value]) -> bool {
        self.has_cost || !by_model.is_empty()
    }

    /// True when closed-window reads / summary persistence should run even if current-period logs
    /// are empty (e.g. right after a cycle rollover or raw `usage_logs` retention pruning).
    pub fn reads_window_summaries(&self) -> bool {
        !self.closed_windows.is_empty() || self.credential_key.is_some()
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

/// Resolves the canonical per-credential isolation key for window summaries.
/// Returns `None` for unbound slots (`has_token == false`) so a cleared/empty slot never
/// inherits a previous credential's window comparison history.
fn resolve_credential_key(summary: &Value, lc: Option<&Value>) -> Option<String> {
    if summary.get("has_token") == Some(&Value::Bool(false)) {
        return None;
    }
    if let Some(key) = lc
        .and_then(|d| d.get("credential_lifecycle"))
        .and_then(|l| l.get("credential_key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(key.to_owned());
    }
    if let Some(key) = summary
        .pointer("/credential_lifecycle/credential_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(key.to_owned());
    }
    let has_bound = truthy(summary.get("has_token"))
        || truthy(summary.get("account_uuid"))
        || truthy(summary.get("org_uuid"))
        || truthy(summary.get("email"));
    if !has_bound {
        return None;
    }
    let is_codex = super::summary::is_codex_vm_val(summary);
    let prefix = if is_codex { "openai" } else { "anthropic" };
    if is_codex {
        if let Some(org) = summary
            .get("org_uuid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(format!("{prefix}:{org}"));
        }
    } else if let Some(acct) = summary
        .get("account_uuid")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let base = vm2_sched_helpers::claude::scoped_identity(acct)
            .map(|(u, _)| u)
            .unwrap_or(acct);
        return Some(format!("{prefix}:{base}"));
    }
    if let Some(email) = summary
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(format!("{prefix}:email:{}", email.to_ascii_lowercase()));
    }
    summary
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| format!("{prefix}:slot:{id}"))
}

/// Resolves `window_history` for both Claude (`accounts.window_history`) and Codex
/// (`codex_slot_runtime` merged onto `raw.codex.window_history`). Returns `None` for explicitly
/// unbound slots (`has_token == false`) so a cleared slot never inherits a prior credential's
/// closed windows.
fn resolve_window_history<'a>(
    raw: &'a Value,
    summary: &'a Value,
    acc: Option<&'a Value>,
) -> Option<&'a Value> {
    if summary.get("has_token") == Some(&Value::Bool(false)) {
        return None;
    }
    if super::summary::is_codex_vm_val(summary) {
        raw.pointer("/codex/window_history")
            .filter(|v| truthy(Some(v)))
            .or_else(|| {
                summary
                    .pointer("/codex/window_history")
                    .filter(|v| truthy(Some(v)))
            })
            .or_else(|| at(acc, "window_history").filter(|v| truthy(Some(v))))
    } else {
        at(acc, "window_history").filter(|v| truthy(Some(v)))
    }
}

fn resolve_loaded_at_ms(summary: &Value, lc: Option<&Value>) -> Option<i64> {
    lc.and_then(|d| d.get("credential_lifecycle"))
        .and_then(|l| l.get("loaded_at"))
        .or_else(|| summary.pointer("/credential_lifecycle/loaded_at"))
        .and_then(Value::as_str)
        .and_then(super::js::date_parse)
        .filter(|ms| ms.is_finite())
        .map(|ms| ms.trunc() as i64)
}

fn window_span_ms(key: &str) -> f64 {
    if key == "5h" {
        WINDOW_5H_MS
    } else {
        WINDOW_7D_MS
    }
}

/// Per-credential window start: prefers this account's own billing row start, then derives
/// `reset - span` from this slot's own active reset clock, and only falls back to fleet-level
/// `billing.window_*_start` as a last resort.
fn resolve_window_start(
    key: &str,
    cost: Option<&Value>,
    billing: Option<&Value>,
    reset: Option<&Value>,
    now: f64,
) -> Value {
    let field = if key == "5h" {
        "window_5h_start"
    } else {
        "window_7d_start"
    };
    if let Some(s) = at(cost, field).filter(|v| truthy(Some(v))) {
        return s.clone();
    }
    let reset_ms = parse_reset_ms(reset);
    if reset_ms.is_finite() {
        let start_ms = if reset_ms > now {
            reset_ms - window_span_ms(key)
        } else {
            reset_ms
        };
        return json!(super::js::iso(start_ms));
    }
    or_null(&[at(billing, field)])
}

fn coverage_covers_start(covered: Option<&Value>, start_iso: &str) -> bool {
    let start = super::js::date_parse(start_iso).unwrap_or(f64::NAN);
    let cov = super::js::date_parse(&super::js::string_or_empty(covered)).unwrap_or(f64::NAN);
    start.is_finite() && cov.is_finite() && cov <= start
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
    let (lc, summary, acc) =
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
    let billing = inputs.billing.as_ref().filter(|b| truthy(Some(b)));
    let since_change = cost_since_change(inputs, &summary);
    let owner_change = since_change
        .as_ref()
        .and_then(|_| inputs.billing_restarted.get(&string(summary.get("id"))))
        .copied();
    let (cost_row, covered) = match &since_change {
        Some((c, cov)) => (c.clone(), cov.clone()),
        None => (
            billing.and_then(|b| {
                let idx = index_billing_accounts(b);
                lookup_billing(&idx, &summary).cloned()
            }),
            billing.and_then(|b| b.get("log_coverage_start")).cloned(),
        ),
    };
    let credential_loaded_at_ms = resolve_loaded_at_ms(&summary, lc.as_ref());
    let history = resolve_window_history(raw, &summary, acc.as_ref());
    let mut closed_windows = Vec::new();
    let mut closed_window_meta = Vec::new();
    for key in ["5h", "7d"] {
        if let Some(w) = last_closed_window(history, key, now) {
            let start_str = super::js::string_or_empty(w.get("start"));
            let end_str = super::js::string_or_empty(w.get("end"));
            let start_ms = super::js::date_parse(&start_str)
                .filter(|ms| ms.is_finite())
                .map(|ms| ms.trunc() as i64);
            let end = super::js::date_parse(&end_str).unwrap_or(f64::NAN);
            let until_ms = end.is_finite().then(|| (end - 1.0).trunc() as i64);
            if let (Some(loaded_ms), Some(u)) = (credential_loaded_at_ms, until_ms)
                && loaded_ms > u
            {
                continue;
            }
            let clamped_by_loaded_at = credential_loaded_at_ms
                .is_some_and(|loaded_ms| start_ms.is_some_and(|s| loaded_ms > s));
            closed_windows.push((
                key,
                w.get("start").cloned().unwrap_or(Value::Null),
                end - 1.0,
            ));
            if !start_str.is_empty() && !end_str.is_empty() {
                closed_window_meta.push(ClosedWindowMeta {
                    key,
                    coverage_complete: !clamped_by_loaded_at
                        && coverage_covers_start(covered.as_ref(), &start_str),
                    start: start_str,
                    end: end_str,
                    used_ratio: super::js::number(w.get("used_ratio")).clamp(0.0, 1.0),
                });
            }
        }
    }
    let mut open_windows = Vec::new();
    for (key, util_key, reset_key, period_key, unpriced_key) in [
        (
            "5h",
            "utilization_5h",
            "reset_5h",
            "window_5h",
            "window_5h_unpriced",
        ),
        (
            "7d",
            "utilization_7d",
            "reset_7d",
            "window_7d",
            "window_7d_unpriced",
        ),
    ] {
        let reset_val = summary.get(reset_key);
        let reset_ms = parse_reset_ms(reset_val);
        if !reset_ms.is_finite() || reset_ms <= now {
            continue;
        }
        let end_iso = super::js::iso(reset_ms);
        let start_val = resolve_window_start(key, cost_row.as_ref(), billing, reset_val, now);
        let start_iso = super::js::string_or_empty(Some(&start_val));
        if start_iso.is_empty() {
            continue;
        }
        let start_ms = super::js::date_parse(&start_iso)
            .filter(|ms| ms.is_finite())
            .map(|ms| ms.trunc() as i64);
        let clamped_by_loaded_at = credential_loaded_at_ms
            .is_some_and(|loaded_ms| start_ms.is_some_and(|s| loaded_ms > s));
        let ratio = to_percent_used(summary.get(util_key))
            .map(|p| (p / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let period = period_view(at(cost_row.as_ref(), period_key))
            .unwrap_or_else(|| flat_period(cost_row.as_ref(), period_key, key == "5h"));
        let unpriced = number_or0(at(cost_row.as_ref(), unpriced_key)).max(0.0) as i64;
        open_windows.push(OpenWindowSnapshot {
            key,
            coverage_complete: !clamped_by_loaded_at
                && coverage_covers_start(covered.as_ref(), &start_iso),
            start: start_iso,
            end: end_iso,
            used_ratio: ratio,
            period,
            unpriced,
        });
    }
    let credential_key = resolve_credential_key(&summary, lc.as_ref());
    let provider = if super::summary::is_codex_vm_val(&summary) {
        "openai".to_owned()
    } else {
        "anthropic".to_owned()
    };
    let lifecycle_id = lc
        .as_ref()
        .and_then(|d| d.get("credential_lifecycle"))
        .and_then(|l| l.get("lifecycle_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let slot_owner = normalize_owner(raw.get("owner_user_id"))
        .or_else(|| normalize_owner(owner_user_id.map(|s| json!(s)).as_ref()));
    BillingScope {
        vm_id: summary.get("id").filter(|v| truthy(Some(v))).cloned(),
        account_id,
        credential_key,
        provider,
        owner_user_id: slot_owner,
        lifecycle_id,
        credential_loaded_at_ms,
        caller_role: role.to_owned(),
        closed_windows,
        closed_window_meta,
        open_windows,
        has_cost: cost_row.is_some(),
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

fn summary_period_view(rec: &WindowSummaryRecord) -> Value {
    json!({
        "requests": num(rec.requests as f64),
        "input_tokens": num(rec.input_tokens as f64),
        "output_tokens": num(rec.output_tokens as f64),
        "cache_read_tokens": num(rec.cache_read_tokens as f64),
        "cache_creation_tokens": num(rec.cache_creation_tokens as f64),
        "input_cost": num(rec.input_cost),
        "output_cost": num(rec.output_cost),
        "cache_read_cost": num(rec.cache_read_cost),
        "cache_creation_cost": num(rec.cache_creation_cost),
        "cache_cost": num(rec.cache_read_cost + rec.cache_creation_cost),
        "total_cost": num(rec.total_cost),
    })
}

fn merge_period_monotonic(live: &Value, persisted: Option<&WindowSummaryRecord>) -> Value {
    let Some(p) = persisted else {
        return live.clone();
    };
    let max_i = |k: &str, pv: i64| num(number_or0(live.get(k)).max(pv as f64));
    let max_f = |k: &str, pv: f64| num(number_or0(live.get(k)).max(pv));
    let cr = number_or0(live.get("cache_read_cost")).max(p.cache_read_cost);
    let cc = number_or0(live.get("cache_creation_cost")).max(p.cache_creation_cost);
    let cache_cost = number_or0(live.get("cache_cost")).max(cr + cc);
    json!({
        "requests": max_i("requests", p.requests),
        "input_tokens": max_i("input_tokens", p.input_tokens),
        "output_tokens": max_i("output_tokens", p.output_tokens),
        "cache_read_tokens": max_i("cache_read_tokens", p.cache_read_tokens),
        "cache_creation_tokens": max_i("cache_creation_tokens", p.cache_creation_tokens),
        "input_cost": max_f("input_cost", p.input_cost),
        "output_cost": max_f("output_cost", p.output_cost),
        "cache_read_cost": num(cr),
        "cache_creation_cost": num(cc),
        "cache_cost": num(cache_cost),
        "total_cost": max_f("total_cost", p.total_cost),
    })
}

fn find_persisted_open<'a>(
    summaries: &'a [WindowSummaryRecord],
    key: &str,
    reset_val: Option<&Value>,
    now: f64,
) -> Option<&'a WindowSummaryRecord> {
    let reset_ms = parse_reset_ms(reset_val);
    if !reset_ms.is_finite() || reset_ms <= now {
        return None;
    }
    let end_iso = super::js::iso(reset_ms);
    summaries
        .iter()
        .find(|r| r.window_kind == key && same_cycle_end(key, &r.window_end, &end_iso))
}

fn find_persisted_closed<'a>(
    summaries: &'a [WindowSummaryRecord],
    key: &str,
    win: Option<&Value>,
    current_reset: Option<&Value>,
    now: f64,
) -> Option<&'a WindowSummaryRecord> {
    if let Some(w) = win {
        let end_iso = super::js::string_or_empty(w.get("end"));
        if !end_iso.is_empty() {
            if let Some(hit) = summaries
                .iter()
                .find(|r| r.window_kind == key && same_cycle_end(key, &r.window_end, &end_iso))
            {
                return Some(hit);
            }
        }
    }
    let cur_reset_ms = parse_reset_ms(current_reset);
    let cur_end_iso =
        (cur_reset_ms.is_finite() && cur_reset_ms > now).then(|| super::js::iso(cur_reset_ms));
    summaries.iter().find(|r| {
        if r.window_kind != key {
            return false;
        }
        if let Some(cur) = cur_end_iso.as_deref()
            && same_cycle_end(key, &r.window_end, cur)
        {
            return false;
        }
        r.status == WINDOW_STATUS_CLOSED
            || super::js::date_parse(&r.window_end).is_some_and(|ms| ms <= now)
    })
}

fn estimate_capacity_usd(used_ratio: f64, total_cost: f64, unpriced: f64, covered: bool) -> Value {
    if !covered
        || !used_ratio.is_finite()
        || used_ratio < 0.05
        || unpriced > 0.0
        || total_cost.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
    {
        return Value::Null;
    }
    let total = total_cost / used_ratio.min(1.0);
    if total.is_finite() {
        num(super::js::round(total * 1e6) / 1e6)
    } else {
        Value::Null
    }
}

fn closed_window_view(
    history: Option<&Value>,
    key: &str,
    current_reset: Option<&Value>,
    covered: Option<&Value>,
    credential_loaded_at_ms: Option<i64>,
    facts: &DetailFacts,
    now: f64,
) -> Value {
    let win = last_closed_window(history, key, now).filter(|w| {
        let Some(loaded_ms) = credential_loaded_at_ms else {
            return true;
        };
        let end_str = super::js::string_or_empty(w.get("end"));
        let end_ms = super::js::date_parse(&end_str)
            .filter(|ms| ms.is_finite())
            .map(|ms| ms.trunc() as i64);
        // Ignore a closed window from `window_history` that ended before the active credential was
        // loaded onto this reused slot so a prior credential's cycle never leaks onto the new one.
        end_ms.is_none_or(|e| loaded_ms <= e.saturating_sub(1))
    });
    let persisted = find_persisted_closed(
        &facts.persisted_window_summaries,
        key,
        win.as_ref(),
        current_reset,
        now,
    );
    if win.is_none() && persisted.is_none() {
        return Value::Null;
    }
    let row = facts.prev_window_costs.get(key).filter(|v| truthy(Some(v)));
    let (start_iso, end_iso, base_ratio) = match (&win, persisted) {
        (Some(w), Some(p)) => (
            super::js::string_or_empty(w.get("start")),
            super::js::string_or_empty(w.get("end")),
            super::js::number(w.get("used_ratio"))
                .max(p.used_ratio)
                .clamp(0.0, 1.0),
        ),
        (Some(w), None) => (
            super::js::string_or_empty(w.get("start")),
            super::js::string_or_empty(w.get("end")),
            super::js::number(w.get("used_ratio")).clamp(0.0, 1.0),
        ),
        (None, Some(p)) => (
            p.window_start.clone(),
            p.window_end.clone(),
            p.used_ratio.clamp(0.0, 1.0),
        ),
        (None, None) => return Value::Null,
    };
    let live_period =
        period_view(row).unwrap_or_else(|| period_view(Some(&json!({}))).unwrap_or_default());
    let merged_period = match (row, persisted) {
        (Some(_), Some(p)) => merge_period_monotonic(&live_period, Some(p)),
        (None, Some(p)) => summary_period_view(p),
        _ => live_period,
    };
    let tokens = token_total(Some(&merged_period))
        .max(persisted.map(|p| p.total_tokens as f64).unwrap_or(0.0));
    let unpriced =
        number_or0(at(row, "unpriced")).max(persisted.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let row_partial = at(row, "partial_rollup_gap") == Some(&Value::Bool(true));
    let loaded_mid_window = credential_loaded_at_ms.is_some_and(|loaded_ms| {
        super::js::date_parse(&start_iso)
            .filter(|ms| ms.is_finite())
            .is_some_and(|s| loaded_ms > s.trunc() as i64)
    });
    let coverage_complete =
        (!row_partial && !loaded_mid_window && coverage_covers_start(covered, &start_iso))
            || persisted.is_some_and(|p| p.coverage_complete);
    let total_cost = number_or0(merged_period.get("total_cost"));
    let estimated_total_usd = if unpriced > 0.0 {
        Value::Null
    } else {
        let computed = estimate_capacity_usd(base_ratio, total_cost, unpriced, coverage_complete);
        if !computed.is_null() {
            computed
        } else {
            persisted
                .and_then(|p| p.estimated_total_usd)
                .map(num)
                .filter(|v| !v.is_null())
                .unwrap_or(Value::Null)
        }
    };
    let source = match (row.is_some(), persisted.is_some()) {
        (true, true) => "merged",
        (false, true) => "persisted",
        _ => "logs",
    };
    let mut o = Obj::new();
    o.set("start", start_iso)
        .set("end", end_iso)
        .set("used_ratio", num(base_ratio));
    o.spread(Some(&merged_period));
    o.set("tokens", num(tokens))
        .set("unpriced", num(unpriced))
        .set("coverage_complete", coverage_complete)
        .set("estimated_total_usd", estimated_total_usd)
        .set("source", source);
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
    let persisted_covered = closed.get("coverage_complete") == Some(&Value::Bool(true));
    if !persisted_covered {
        let start = super::js::date_parse(&super::js::string_or_empty(closed.get("start")))
            .unwrap_or(f64::NAN);
        let cov = super::js::date_parse(&super::js::string_or_empty(covered)).unwrap_or(f64::NAN);
        if !start.is_finite() || !cov.is_finite() || cov > start {
            return none;
        }
    }
    let total = closed
        .get("estimated_total_usd")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or_else(|| cost / ratio.min(1.0));
    let r6 = |v: f64| super::js::round(v * 1e6) / 1e6;
    json!({
        "source": "previous",
        "total_usd": num(r6(total)),
        "remaining_usd": num(r6((total - number_or0(spent)).max(0.0))),
    })
}

fn build_cycle_delta(current: &Value, previous: &Value) -> Value {
    if !truthy(Some(previous)) {
        return Value::Null;
    }
    let cur_cost = number_or0(current.get("total_cost"));
    let prev_cost = number_or0(previous.get("total_cost"));
    let cost_diff = super::js::round((cur_cost - prev_cost) * 1e6) / 1e6;
    let cost_diff_pct = if prev_cost > 0.0 {
        num(super::js::round(((cur_cost - prev_cost) / prev_cost) * 1000.0) / 10.0)
    } else {
        Value::Null
    };
    let cur_tok = number_or0(current.get("tokens"));
    let prev_tok = number_or0(previous.get("tokens"));
    let cur_req = number_or0(current.get("requests"));
    let prev_req = number_or0(previous.get("requests"));
    let used_ratio_diff = match (
        current.get("used_ratio").and_then(Value::as_f64),
        previous.get("used_ratio").and_then(Value::as_f64),
    ) {
        (Some(c), Some(p)) if c.is_finite() && p.is_finite() => {
            num(super::js::round((c - p) * 10000.0) / 10000.0)
        }
        _ => Value::Null,
    };
    let estimated_total_diff_usd = match (
        current.get("estimated_total_usd").and_then(Value::as_f64),
        previous.get("estimated_total_usd").and_then(Value::as_f64),
    ) {
        (Some(c), Some(p)) if c.is_finite() && p.is_finite() => {
            num(super::js::round((c - p) * 1e6) / 1e6)
        }
        _ => Value::Null,
    };
    json!({
        "cost_diff_usd": num(cost_diff),
        "cost_diff_pct": cost_diff_pct,
        "tokens_diff": num(cur_tok - prev_tok),
        "requests_diff": num(cur_req - prev_req),
        "used_ratio_diff": used_ratio_diff,
        "estimated_total_diff_usd": estimated_total_diff_usd,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_cycle_entry(
    start: &Value,
    reset: Option<&Value>,
    used_ratio: Option<f64>,
    period: &Value,
    unpriced: f64,
    estimate: Option<&Value>,
    projection: &Value,
    previous: &Value,
    coverage_complete: bool,
) -> Value {
    let reset_ms = parse_reset_ms(reset);
    let end = if reset_ms.is_finite() {
        json!(super::js::iso(reset_ms))
    } else {
        Value::Null
    };
    let current = json!({
        "start": start.clone(),
        "end": end,
        "used_ratio": used_ratio.map(num).unwrap_or(Value::Null),
        "requests": period.get("requests").cloned().unwrap_or(json!(0)),
        "input_tokens": period.get("input_tokens").cloned().unwrap_or(json!(0)),
        "output_tokens": period.get("output_tokens").cloned().unwrap_or(json!(0)),
        "cache_read_tokens": period.get("cache_read_tokens").cloned().unwrap_or(json!(0)),
        "cache_creation_tokens": period.get("cache_creation_tokens").cloned().unwrap_or(json!(0)),
        "tokens": num(token_total(Some(period))),
        "total_cost": period.get("total_cost").cloned().unwrap_or(json!(0)),
        "unpriced": num(unpriced),
        "estimated_total_usd": at(estimate, "total_usd").filter(|v| !v.is_null()).cloned()
            .or_else(|| projection.get("total_usd").filter(|v| !v.is_null()).cloned())
            .unwrap_or(Value::Null),
        "remaining_usd": projection.get("remaining_usd").cloned().unwrap_or(Value::Null),
        "estimate_status": at(estimate, "status").cloned().unwrap_or(Value::Null),
        "coverage_complete": coverage_complete,
    });
    let delta = build_cycle_delta(&current, previous);
    json!({
        "current": current,
        "previous": previous.clone(),
        "projection": projection.clone(),
        "delta": delta,
    })
}

/// Projects persisted archived statistical cycle summaries (newest-first, up to 12, zero raw logs)
/// for a single credential and window kind (`"5h"` / `"7d"`), excluding the currently active open
/// cycle.
fn build_recent_cycles(
    summaries: &[WindowSummaryRecord],
    kind: &str,
    current_reset: Option<&Value>,
    now: f64,
) -> Vec<Value> {
    let cur_reset_ms = parse_reset_ms(current_reset);
    let cur_end_iso =
        (cur_reset_ms.is_finite() && cur_reset_ms > now).then(|| super::js::iso(cur_reset_ms));
    let mut rows: Vec<&WindowSummaryRecord> = summaries
        .iter()
        .filter(|r| {
            if r.window_kind != kind {
                return false;
            }
            let is_archived = r.status == WINDOW_STATUS_CLOSED
                || super::js::date_parse(&r.window_end).is_some_and(|ms| ms <= now);
            if !is_archived {
                return false;
            }
            if let Some(cur) = cur_end_iso.as_deref()
                && r.status != WINDOW_STATUS_CLOSED
                && same_cycle_end(kind, &r.window_end, cur)
            {
                return false;
            }
            true
        })
        .collect();
    rows.sort_by(|a, b| {
        let end_cmp = match (
            super::js::date_parse(&b.window_end),
            super::js::date_parse(&a.window_end),
        ) {
            (Some(be), Some(ae)) => be.total_cmp(&ae),
            _ => b.window_end.cmp(&a.window_end),
        };
        end_cmp.then_with(|| {
            match (
                super::js::date_parse(&b.window_start),
                super::js::date_parse(&a.window_start),
            ) {
                (Some(bs), Some(as_)) => bs.total_cmp(&as_),
                _ => b.window_start.cmp(&a.window_start),
            }
        })
    });
    let mut kept: Vec<&WindowSummaryRecord> = Vec::new();
    for r in rows {
        if kept.iter().any(|k| {
            k.window_start == r.window_start || same_cycle_end(kind, &k.window_end, &r.window_end)
        }) {
            continue;
        }
        kept.push(r);
        if kept.len() >= 12 {
            break;
        }
    }
    kept.into_iter()
        .map(|r| {
            let est = if r.unpriced > 0 {
                Value::Null
            } else {
                r.compute_estimated_total_usd()
                    .or(r.estimated_total_usd)
                    .map(num)
                    .unwrap_or(Value::Null)
            };
            json!({
                "start": r.window_start,
                "end": r.window_end,
                "status": r.status,
                "used_ratio": num(r.used_ratio.clamp(0.0, 1.0)),
                "requests": num(r.requests as f64),
                "tokens": num(r.total_tokens as f64),
                "total_cost": num(r.total_cost),
                "unpriced": num(r.unpriced as f64),
                "estimated_total_usd": est,
                "coverage_complete": r.coverage_complete,
                "closed_at": r.closed_at.as_ref().map(|s| json!(s)).unwrap_or(Value::Null),
            })
        })
        .collect()
}

/// `buildAccountBilling(cost, billing, {...})`.
#[allow(clippy::too_many_arguments)]
fn build_account_billing(
    cost: Option<&Value>,
    billing: Option<&Value>,
    summary: &Value,
    account_id: Option<&Value>,
    credential_key: Option<&str>,
    credential_loaded_at_ms: Option<i64>,
    history: Option<&Value>,
    covered: Option<&Value>,
    facts: &DetailFacts,
    now: f64,
) -> (Value, Option<Value>, Option<Value>) {
    let vm_id = summary.get("id");
    if cost.is_none()
        && !truthy(vm_id)
        && !truthy(account_id)
        && facts.persisted_window_summaries.is_empty()
    {
        return (Value::Null, None, None);
    }
    let today = period_view(at(cost, "today")).unwrap_or_else(|| flat_period(cost, "today", true));
    let raw_w5 =
        period_view(at(cost, "window_5h")).unwrap_or_else(|| flat_period(cost, "window_5h", true));
    let raw_w7 =
        period_view(at(cost, "window_7d")).unwrap_or_else(|| flat_period(cost, "window_7d", false));
    let persisted_open_5 = find_persisted_open(
        &facts.persisted_window_summaries,
        "5h",
        summary.get("reset_5h"),
        now,
    );
    let persisted_open_7 = find_persisted_open(
        &facts.persisted_window_summaries,
        "7d",
        summary.get("reset_7d"),
        now,
    );
    let w5 = merge_period_monotonic(&raw_w5, persisted_open_5);
    let w7 = merge_period_monotonic(&raw_w7, persisted_open_7);
    let total = period_view(cost);
    let prev5 = closed_window_view(
        history,
        "5h",
        summary.get("reset_5h"),
        covered,
        credential_loaded_at_ms,
        facts,
        now,
    );
    let prev7 = closed_window_view(
        history,
        "7d",
        summary.get("reset_7d"),
        covered,
        credential_loaded_at_ms,
        facts,
        now,
    );
    let has_any_summary = !prev5.is_null()
        || !prev7.is_null()
        || persisted_open_5.is_some()
        || persisted_open_7.is_some();
    if cost.is_none() && facts.cost_by_model.is_empty() && !has_any_summary {
        return (Value::Null, None, None);
    }
    let is_weekly_only_codex = super::summary::is_codex_vm_val(summary)
        && (summary
            .pointer("/codex_usage/quota/window_mode")
            .and_then(Value::as_str)
            == Some("weekly_only")
            || summary.get("codex_window_mode").and_then(Value::as_str) == Some("weekly_only"));
    let w5_start = if is_weekly_only_codex && !truthy(summary.get("reset_5h")) {
        Value::Null
    } else {
        resolve_window_start("5h", cost, billing, summary.get("reset_5h"), now)
    };
    let w7_start = resolve_window_start("7d", cost, billing, summary.get("reset_7d"), now);
    let w5_start_str = super::js::string_or_empty(Some(&w5_start));
    let w7_start_str = super::js::string_or_empty(Some(&w7_start));
    let cov5_complete = coverage_covers_start(covered, &w5_start_str)
        || persisted_open_5.is_some_and(|p| p.coverage_complete);
    let cov7_complete = coverage_covers_start(covered, &w7_start_str)
        || persisted_open_7.is_some_and(|p| p.coverage_complete);
    let unpriced5 = number_or0(at(cost, "window_5h_unpriced"))
        .max(persisted_open_5.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let unpriced7 = number_or0(at(cost, "window_7d_unpriced"))
        .max(persisted_open_7.map(|p| p.unpriced as f64).unwrap_or(0.0));
    let merge_open_ratio =
        |live: Option<f64>, persisted: Option<&WindowSummaryRecord>| -> Option<f64> {
            let p_ratio = persisted
                .map(|p| p.used_ratio)
                .filter(|r| r.is_finite() && *r > 0.0);
            match (live, p_ratio) {
                (Some(l), Some(p)) => Some(l.max(p).clamp(0.0, 1.0)),
                (Some(l), None) => Some(l.clamp(0.0, 1.0)),
                (None, Some(p)) => Some(p.clamp(0.0, 1.0)),
                (None, None) => None,
            }
        };
    let ratio5 = merge_open_ratio(
        to_percent_used(summary.get("utilization_5h")).map(|p| p / 100.0),
        persisted_open_5,
    );
    let ratio7 = merge_open_ratio(
        to_percent_used(summary.get("utilization_7d")).map(|p| p / 100.0),
        persisted_open_7,
    );
    let effective_cov5 = if cov5_complete && !w5_start_str.is_empty() {
        Some(w5_start.clone())
    } else {
        covered.cloned()
    };
    let effective_cov7 = if cov7_complete && !w7_start_str.is_empty() {
        Some(w7_start.clone())
    } else {
        covered.cloned()
    };
    let upgraded_est5 = persisted_open_5.map(|_| {
        let tok5 = num(token_total(Some(&w5)));
        let unp5 = num(unpriced5);
        estimate_window(
            w5.get("total_cost"),
            Some(&tok5),
            ratio5,
            summary.get("reset_5h"),
            Some(&w5_start),
            effective_cov5.as_ref(),
            Some(&unp5),
            now,
        )
    });
    let upgraded_est7 = persisted_open_7.map(|_| {
        let tok7 = num(token_total(Some(&w7)));
        let unp7 = num(unpriced7);
        estimate_window(
            w7.get("total_cost"),
            Some(&tok7),
            ratio7,
            summary.get("reset_7d"),
            Some(&w7_start),
            effective_cov7.as_ref(),
            Some(&unp7),
            now,
        )
    });
    let est5_eff = upgraded_est5
        .as_ref()
        .or_else(|| summary.get("estimate_5h"));
    let est7_eff = upgraded_est7
        .as_ref()
        .or_else(|| summary.get("estimate_7d"));
    let proj5 = project_window_remaining(est5_eff, &prev5, w5.get("total_cost"), covered);
    let proj7 = project_window_remaining(est7_eff, &prev7, w7.get("total_cost"), covered);
    let recent_cycles_5h = if is_weekly_only_codex {
        Vec::new()
    } else {
        build_recent_cycles(
            &facts.persisted_window_summaries,
            "5h",
            summary.get("reset_5h"),
            now,
        )
    };
    let recent_cycles_7d = build_recent_cycles(
        &facts.persisted_window_summaries,
        "7d",
        summary.get("reset_7d"),
        now,
    );
    let cycle_comparison = json!({
        "credential_key": credential_key.map(|k| json!(k)).unwrap_or(Value::Null),
        "storage": "summary_only",
        "window_5h": build_cycle_entry(
            &w5_start,
            summary.get("reset_5h"),
            ratio5,
            &w5,
            unpriced5,
            est5_eff,
            &proj5,
            &prev5,
            cov5_complete,
        ),
        "window_7d": build_cycle_entry(
            &w7_start,
            summary.get("reset_7d"),
            ratio7,
            &w7,
            unpriced7,
            est7_eff,
            &proj7,
            &prev7,
            cov7_complete,
        ),
        "recent_cycles_5h": recent_cycles_5h,
        "recent_cycles_7d": recent_cycles_7d,
    });
    let t = |k: &str| {
        total
            .as_ref()
            .and_then(|x| x.get(k))
            .cloned()
            .filter(|v| truthy(Some(v)))
            .unwrap_or(json!(0))
    };
    let billing_val = json!({
        "source": super::js::or(&[at(billing, "source")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("anthropic-official")),
        "currency": super::js::or(&[at(billing, "currency")]).filter(|v| truthy(Some(v))).cloned().unwrap_or(json!("USD")),
        "today_start": or_null(&[at(billing, "today_start")]),
        "window_5h_start": w5_start,
        "window_7d_start": w7_start,
        "today": today,
        "window_5h": w5,
        "window_7d": w7,
        "prev_window_5h": prev5,
        "prev_window_7d": prev7,
        "window_5h_projection": proj5,
        "window_7d_projection": proj7,
        "cycle_comparison": cycle_comparison,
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
    });
    (billing_val, upgraded_est5, upgraded_est7)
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
    let credential_key = resolve_credential_key(&summary, lc.as_ref());
    let credential_loaded_at_ms = resolve_loaded_at_ms(&summary, lc.as_ref());
    let history = resolve_window_history(raw, &summary, acc.as_ref());
    let (detail, upgraded_est5, upgraded_est7) = build_account_billing(
        cost.as_ref(),
        billing,
        &summary,
        account_id.as_ref(),
        credential_key.as_deref(),
        credential_loaded_at_ms,
        history,
        covered.as_ref(),
        facts,
        now,
    );
    if let Value::Object(m) = &mut summary {
        if let Some(e5) = upgraded_est5 {
            m.insert("estimate_5h".into(), e5);
        }
        if let Some(e7) = upgraded_est7 {
            m.insert("estimate_7d".into(), e7);
        }
        if let Some(w5_cost) = detail.get("window_5h_cost").filter(|v| truthy(Some(v)))
            && number_or0(Some(w5_cost)) > number_or0(m.get("window_5h_cost"))
        {
            m.insert("window_5h_cost".into(), w5_cost.clone());
        }
        if let Some(w7_cost) = detail.get("window_7d_cost").filter(|v| truthy(Some(v)))
            && number_or0(Some(w7_cost)) > number_or0(m.get("window_7d_cost"))
        {
            m.insert("window_7d_cost".into(), w7_cost.clone());
        }
        if let Some(w5_tok) = detail.pointer("/cycle_comparison/window_5h/current/tokens")
            && number_or0(Some(w5_tok)) > number_or0(m.get("window_5h_tokens"))
        {
            m.insert("window_5h_tokens".into(), w5_tok.clone());
        }
        if let Some(w7_tok) = detail.pointer("/cycle_comparison/window_7d/current/tokens")
            && number_or0(Some(w7_tok)) > number_or0(m.get("window_7d_tokens"))
        {
            m.insert("window_7d_tokens".into(), w7_tok.clone());
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_store::repos::credential_window_summaries::{
        WINDOW_STATUS_CLOSED, WINDOW_STATUS_OPEN, WindowSummaryRecord,
    };

    #[allow(clippy::too_many_arguments)]
    fn persisted_row(
        slot: &str,
        cred: &str,
        kind: &str,
        start: &str,
        end: &str,
        status: &str,
        used_ratio: f64,
        total_cost: f64,
        coverage_complete: bool,
    ) -> WindowSummaryRecord {
        let mut r = WindowSummaryRecord {
            slot_id: slot.into(),
            credential_key: cred.into(),
            window_kind: kind.into(),
            window_start: start.into(),
            window_end: end.into(),
            provider: "anthropic".into(),
            owner_user_id: None,
            lifecycle_id: None,
            status: status.into(),
            used_ratio,
            requests: 40,
            success_requests: 39,
            error_requests: 1,
            input_tokens: 1_000_000,
            output_tokens: 200_000,
            cache_read_tokens: 3_000_000,
            cache_creation_tokens: 100_000,
            total_tokens: 4_300_000,
            input_cost: total_cost * 0.3,
            output_cost: total_cost * 0.5,
            cache_read_cost: total_cost * 0.1,
            cache_creation_cost: total_cost * 0.1,
            total_cost,
            unpriced: 0,
            estimated_total_usd: None,
            coverage_complete,
            closed_at: (status == WINDOW_STATUS_CLOSED).then(|| end.into()),
            updated_at: end.into(),
        };
        r.estimated_total_usd = r.compute_estimated_total_usd();
        r
    }

    #[test]
    fn detail_prefers_per_account_window_starts_over_fleet_min_and_computes_7d_projection() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw = json!({
            "id": "vm-01",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-a", "email": "a@example.com" }
        });
        let inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "acct-a",
                    "vm_id": "vm-01",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.5, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                            "7d": { "utilization": 0.02, "reset": "2026-12-26T00:00:00.000Z", "status": "allowed" }
                        }
                    },
                    "window_history": {
                        "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.8 } },
                        "7d": { "prev": { "start": "2026-12-12T00:00:00.000Z", "end": "2026-12-19T00:00:00.000Z", "used_ratio": 0.5 } }
                    }
                }]
            })),
            billing: Some(json!({
                "log_coverage_start": "2026-12-10T00:00:00.000Z",
                // Fleet-wide min is much earlier than acct-a's own windows.
                "window_5h_start": "2026-12-20T07:00:00.000Z",
                "window_7d_start": "2026-12-13T00:00:00.000Z",
                "accounts": [{
                    "account_id": "acct-a",
                    "vm_id": "vm-01",
                    "window_5h_start": "2026-12-20T10:00:00.000Z",
                    "window_7d_start": "2026-12-19T00:00:00.000Z",
                    "window_5h_cost": 12.0,
                    "window_5h_tokens": 500000,
                    "window_5h": { "requests": 10, "total_cost": 12.0, "input_tokens": 500000 },
                    "window_7d_cost": 5.0,
                    "window_7d_tokens": 200000,
                    "window_7d": { "requests": 4, "total_cost": 5.0, "input_tokens": 200000 },
                    "total_cost": 100.0
                }]
            })),
            ..Default::default()
        };
        let mut facts = DetailFacts::default();
        facts.prev_window_costs.insert(
            "7d".into(),
            json!({ "requests": 120, "total_cost": 100.0, "input_tokens": 2000000, "unpriced": 0 }),
        );
        let detail = build_vm_detail(
            "vm-01",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        let billing = &detail["data"]["billing"];
        assert_eq!(
            billing["window_5h_start"],
            json!("2026-12-20T10:00:00.000Z")
        );
        assert_eq!(
            billing["window_7d_start"],
            json!("2026-12-19T00:00:00.000Z")
        );
        // 5h projection comes from current (12 / 0.5 = 24, rem = 12).
        assert_eq!(billing["window_5h_projection"]["source"], json!("current"));
        assert_eq!(billing["window_5h_projection"]["total_usd"], json!(24));
        assert_eq!(billing["window_5h_projection"]["remaining_usd"], json!(12));
        // 7d current usage is 2% (<5%), so 7d projection falls back to previous closed 7d (100 / 0.5 = 200, rem = 195).
        assert_eq!(billing["window_7d_projection"]["source"], json!("previous"));
        assert_eq!(billing["window_7d_projection"]["total_usd"], json!(200));
        assert_eq!(billing["window_7d_projection"]["remaining_usd"], json!(195));
        assert_eq!(
            billing["cycle_comparison"]["storage"],
            json!("summary_only")
        );
        assert_eq!(
            billing["cycle_comparison"]["window_7d"]["delta"]["cost_diff_usd"],
            json!(-95)
        );
    }

    #[test]
    fn persisted_summaries_survive_empty_logs_and_short_retention_without_log_gap() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw = json!({
            "id": "vm-02",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-b", "email": "b@example.com" }
        });
        // Short retention: raw usage_logs pruned up to 2 hours ago, AND current billing has no rows!
        let inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "acct-b",
                    "vm_id": "vm-02",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.4, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                            "7d": { "utilization": 0.5, "reset": "2026-12-25T00:00:00.000Z", "status": "allowed" }
                        }
                    }
                }]
            })),
            billing: Some(json!({
                "log_coverage_start": "2026-12-20T10:30:00.000Z",
                "accounts": []
            })),
            ..Default::default()
        };
        let facts = DetailFacts {
            persisted_window_summaries: vec![
                persisted_row(
                    "vm-02",
                    "anthropic:acct-b",
                    "5h",
                    "2026-12-20T10:00:00.000Z",
                    "2026-12-20T15:00:00.000Z",
                    WINDOW_STATUS_OPEN,
                    0.4,
                    8.0,
                    true,
                ),
                persisted_row(
                    "vm-02",
                    "anthropic:acct-b",
                    "5h",
                    "2026-12-20T05:00:00.000Z",
                    "2026-12-20T10:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.8,
                    16.0,
                    true,
                ),
                persisted_row(
                    "vm-02",
                    "anthropic:acct-b",
                    "7d",
                    "2026-12-18T00:00:00.000Z",
                    "2026-12-25T00:00:00.000Z",
                    WINDOW_STATUS_OPEN,
                    0.5,
                    120.0,
                    true,
                ),
                persisted_row(
                    "vm-02",
                    "anthropic:acct-b",
                    "7d",
                    "2026-12-11T00:00:00.000Z",
                    "2026-12-18T00:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.9,
                    180.0,
                    true,
                ),
            ],
            ..Default::default()
        };
        let scope = detail_billing_scope(&raw, &inputs, &facts, "admin", None, false, now);
        assert!(scope.reads_window_summaries());
        assert_eq!(scope.credential_key.as_deref(), Some("anthropic:acct-b"));

        let detail = build_vm_detail(
            "vm-02",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        let vm = &detail["data"]["vm"];
        let billing = &detail["data"]["billing"];
        // Billing MUST NOT be null despite empty cost/by_model!
        assert!(billing.is_object());
        // Short retention did NOT cause log_gap because persisted open summaries had coverage_complete=true.
        assert_eq!(vm["estimate_5h"]["status"], json!("ok"));
        assert_eq!(vm["estimate_5h"]["total_usd"], json!(20));
        assert_eq!(vm["estimate_7d"]["status"], json!("ok"));
        assert_eq!(vm["estimate_7d"]["total_usd"], json!(240));
        assert_eq!(billing["prev_window_5h"]["total_cost"], json!(16));
        assert_eq!(billing["prev_window_5h"]["source"], json!("persisted"));
        assert_eq!(billing["prev_window_7d"]["total_cost"], json!(180));
        assert_eq!(billing["window_7d_projection"]["total_usd"], json!(240));
        assert_eq!(billing["window_7d_projection"]["remaining_usd"], json!(120));
    }

    #[test]
    fn codex_detail_reads_window_history_from_codex_runtime_and_unbound_slot_has_no_cred_key() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw_codex = json!({
            "id": "vm-cx-1",
            "platform": "openai",
            "codex": {
                "has_access": true,
                "chatgpt_account_id": "org-1",
                "email": "cx@example.com",
                "window_history": {
                    "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.75 } },
                    "7d": { "prev": { "start": "2026-12-13T00:00:00.000Z", "end": "2026-12-20T00:00:00.000Z", "used_ratio": 0.6 } }
                }
            }
        });
        let scope = detail_billing_scope(
            &raw_codex,
            &ListInputs::default(),
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(scope.closed_windows.len(), 2);
        assert_eq!(scope.credential_key.as_deref(), Some("openai:org-1"));

        let unbound = json!({
            "id": "vm-empty",
            "platform": "anthropic",
            "claude": { "has_access": false }
        });
        let unbound_scope = detail_billing_scope(
            &unbound,
            &ListInputs::default(),
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(unbound_scope.credential_key, None);
    }

    #[test]
    fn closed_window_recomputes_estimate_on_cost_growth_and_invalidates_on_unpriced() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let history = json!({
            "5h": {
                "prev": {
                    "start": "2026-12-20T05:00:00.000Z",
                    "end": "2026-12-20T10:00:00.000Z",
                    "used_ratio": 0.5
                }
            }
        });
        let persisted = persisted_row(
            "vm-01",
            "anthropic:acct-a",
            "5h",
            "2026-12-20T05:00:00.000Z",
            "2026-12-20T10:00:00.000Z",
            WINDOW_STATUS_CLOSED,
            0.5,
            10.0,
            true,
        );
        assert_eq!(persisted.estimated_total_usd, Some(20.0));

        // 1. Live log flush raised total_cost to 15.0 -> estimate MUST update to 30.0 (not stay stale 20.0).
        let mut prev_costs = Map::new();
        prev_costs.insert(
            "5h".into(),
            json!({ "requests": 50, "total_cost": 15.0, "unpriced": 0 }),
        );
        let facts_grown = DetailFacts {
            prev_window_costs: prev_costs,
            persisted_window_summaries: vec![persisted.clone()],
            ..Default::default()
        };
        let v_grown = closed_window_view(
            Some(&history),
            "5h",
            Some(&json!("2026-12-20T15:00:00.000Z")),
            None,
            None,
            &facts_grown,
            now,
        );
        assert_eq!(v_grown["total_cost"], json!(15));
        assert_eq!(v_grown["estimated_total_usd"], json!(30));

        // 2. Unpriced request arrives -> estimate MUST become null (never keep stale persisted estimate).
        let mut prev_costs_unp = Map::new();
        prev_costs_unp.insert(
            "5h".into(),
            json!({ "requests": 51, "total_cost": 15.0, "unpriced": 1 }),
        );
        let facts_unp = DetailFacts {
            prev_window_costs: prev_costs_unp,
            persisted_window_summaries: vec![persisted],
            ..Default::default()
        };
        let v_unp = closed_window_view(
            Some(&history),
            "5h",
            Some(&json!("2026-12-20T15:00:00.000Z")),
            None,
            None,
            &facts_unp,
            now,
        );
        assert_eq!(v_unp["unpriced"], json!(1));
        assert_eq!(v_unp["estimated_total_usd"], Value::Null);
    }

    #[test]
    fn open_cycle_preserves_persisted_ratio_when_live_utilization_is_transiently_null() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw = json!({
            "id": "vm-03",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-c", "email": "c@example.com" }
        });
        let inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "acct-c",
                    "vm_id": "vm-03",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": null, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" }
                        }
                    }
                }]
            })),
            ..Default::default()
        };
        let facts = DetailFacts {
            persisted_window_summaries: vec![persisted_row(
                "vm-03",
                "anthropic:acct-c",
                "5h",
                "2026-12-20T10:00:00.000Z",
                "2026-12-20T15:00:00.000Z",
                WINDOW_STATUS_OPEN,
                0.4,
                8.0,
                true,
            )],
            ..Default::default()
        };
        let detail = build_vm_detail(
            "vm-03",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        assert_eq!(detail["data"]["vm"]["estimate_5h"]["status"], json!("ok"));
        assert_eq!(detail["data"]["vm"]["estimate_5h"]["total_usd"], json!(20));
        assert_eq!(
            detail["data"]["billing"]["cycle_comparison"]["window_5h"]["current"]["used_ratio"],
            json!(0.4)
        );
    }

    #[test]
    fn recent_cycles_and_partial_rollup_gap_and_loaded_at_scope_work() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let raw = json!({
            "id": "vm-04",
            "platform": "anthropic",
            "claude": { "has_access": true, "account_uuid": "acct-d", "email": "d@example.com" }
        });
        let inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "acct-d",
                    "vm_id": "vm-04",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.25, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" },
                            "7d": { "utilization": 0.30, "reset": "2026-12-27T00:00:00.000Z", "status": "allowed" }
                        }
                    },
                    "window_history": {
                        "5h": { "prev": { "start": "2026-12-20T05:23:00.000Z", "end": "2026-12-20T10:23:00.000Z", "used_ratio": 0.5 } }
                    }
                }]
            })),
            billing: Some(json!({
                "log_coverage_start": "2026-12-01T00:00:00.000Z",
                "accounts": []
            })),
            ..Default::default()
        };
        let mut prev_costs = Map::new();
        prev_costs.insert(
            "5h".into(),
            json!({ "requests": 10, "total_cost": 12.0, "unpriced": 0, "partial_rollup_gap": true }),
        );
        let facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-d",
                    "credential_key": "anthropic:acct-d",
                    "loaded_at": "2026-12-20T08:00:00.000Z"
                }
            })),
            prev_window_costs: prev_costs,
            persisted_window_summaries: vec![
                // Active open 5h cycle -> must be excluded from recent_cycles_5h
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "5h",
                    "2026-12-20T10:00:00.000Z",
                    "2026-12-20T15:00:00.000Z",
                    WINDOW_STATUS_OPEN,
                    0.25,
                    5.0,
                    true,
                ),
                // Two archived 7d cycles -> both included newest-first
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "7d",
                    "2026-12-06T00:00:00.000Z",
                    "2026-12-13T00:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.7,
                    140.0,
                    true,
                ),
                persisted_row(
                    "vm-04",
                    "anthropic:acct-d",
                    "7d",
                    "2026-12-13T00:00:00.000Z",
                    "2026-12-20T00:00:00.000Z",
                    WINDOW_STATUS_CLOSED,
                    0.8,
                    160.0,
                    true,
                ),
            ],
            ..Default::default()
        };
        let scope = detail_billing_scope(&raw, &inputs, &facts, "admin", None, true, now);
        assert_eq!(
            scope.credential_loaded_at_ms,
            Some(super::super::js::date_parse("2026-12-20T08:00:00.000Z").unwrap() as i64)
        );
        let detail = build_vm_detail(
            "vm-04",
            Some(&raw),
            &[],
            &inputs,
            &facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        let billing = &detail["data"]["billing"];
        // partial_rollup_gap prevents claiming coverage_complete=true or projecting capacity from partial data.
        assert_eq!(billing["prev_window_5h"]["coverage_complete"], json!(false));
        assert_eq!(
            billing["prev_window_5h"]["estimated_total_usd"],
            Value::Null
        );
        // Active open 5h cycle is excluded from recent_cycles_5h.
        assert_eq!(billing["cycle_comparison"]["recent_cycles_5h"], json!([]));
        // Archived 7d cycles are sorted newest-first and contain only statistical fields.
        let r7 = billing["cycle_comparison"]["recent_cycles_7d"]
            .as_array()
            .expect("recent_cycles_7d array");
        assert_eq!(r7.len(), 2);
        assert_eq!(r7[0]["start"], json!("2026-12-13T00:00:00.000Z"));
        assert_eq!(r7[0]["total_cost"], json!(160));
        assert_eq!(r7[0]["estimated_total_usd"], json!(200));
        assert_eq!(r7[1]["start"], json!("2026-12-06T00:00:00.000Z"));
        assert_eq!(r7[1]["total_cost"], json!(140));
    }

    #[test]
    fn reused_and_unbound_slots_never_leak_prior_window_history_or_mismatched_scoped_key() {
        let now = super::super::js::date_parse("2026-12-20T12:00:00.000Z").unwrap();
        let stale_history = json!({
            "5h": { "prev": { "start": "2026-12-20T05:00:00.000Z", "end": "2026-12-20T10:00:00.000Z", "used_ratio": 0.65 } }
        });

        // 1. Unbound slot with leftover account window_history MUST yield empty closed_windows and null billing.
        let unbound = json!({
            "id": "vm-unbound",
            "platform": "anthropic",
            "claude": { "has_access": false }
        });
        let unbound_inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{ "account_id": "vm-unbound", "vm_id": "vm-unbound", "window_history": stale_history }]
            })),
            ..Default::default()
        };
        let unbound_scope = detail_billing_scope(
            &unbound,
            &unbound_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(unbound_scope.credential_key, None);
        assert!(unbound_scope.closed_windows.is_empty());
        let unbound_detail = build_vm_detail(
            "vm-unbound",
            Some(&unbound),
            &[],
            &unbound_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        )
        .unwrap();
        assert_eq!(unbound_detail["data"]["billing"], Value::Null);

        // 2. Reused slot where new credential loaded at 10:30Z (AFTER [05:00, 10:00) ended) MUST NOT
        //    project the prior credential's closed 5H window even when window_history still holds it.
        let reused = json!({
            "id": "vm-reused",
            "platform": "openai",
            "codex": {
                "has_access": true,
                "chatgpt_account_id": "org-team-1",
                "email": "member-c@example.com",
                "window_history": stale_history
            }
        });
        let reused_facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-c",
                    "credential_key": "openai:org-team-1:member-c@example.com",
                    "loaded_at": "2026-12-20T10:30:00.000Z"
                }
            })),
            ..Default::default()
        };
        let reused_inputs = ListInputs {
            billing: Some(
                json!({ "log_coverage_start": "2026-12-01T00:00:00.000Z", "accounts": [] }),
            ),
            ..Default::default()
        };
        let reused_scope = detail_billing_scope(
            &reused,
            &reused_inputs,
            &reused_facts,
            "admin",
            None,
            true,
            now,
        );
        assert!(
            reused_scope.closed_windows.is_empty(),
            "prior credential's closed window must be skipped when loaded_at > end"
        );
        let reused_detail = build_vm_detail(
            "vm-reused",
            Some(&reused),
            &[],
            &reused_inputs,
            &reused_facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        assert_eq!(reused_detail["data"]["billing"], Value::Null);

        // 3. Reused slot loaded MID-WINDOW (08:00Z inside [05:00, 10:00)) MUST keep coverage_complete = false
        //    even if prev_window_costs did not carry partial_rollup_gap.
        let mid_facts = DetailFacts {
            lifecycle_detail: Some(json!({
                "credential_lifecycle": {
                    "lifecycle_id": "lc-b",
                    "credential_key": "openai:org-team-1:member-b@example.com",
                    "loaded_at": "2026-12-20T08:00:00.000Z"
                }
            })),
            prev_window_costs: {
                let mut m = Map::new();
                m.insert(
                    "5h".into(),
                    json!({ "requests": 4, "total_cost": 12.0, "unpriced": 0 }),
                );
                m
            },
            ..Default::default()
        };
        let mid_detail = build_vm_detail(
            "vm-reused",
            Some(&reused),
            &[],
            &reused_inputs,
            &mid_facts,
            "admin",
            None,
            true,
            now,
        )
        .unwrap();
        assert_eq!(
            mid_detail["data"]["billing"]["prev_window_5h"]["coverage_complete"],
            json!(false)
        );
        assert_eq!(
            mid_detail["data"]["billing"]["prev_window_5h"]["estimated_total_usd"],
            Value::Null
        );

        // 4. Scoped Claude account (`claude:<uuid>:<org>`) without lifecycle unwraps to base UUID fallback key.
        let scoped_raw = json!({
            "id": "vm-scoped",
            "platform": "anthropic",
            "claude": { "has_access": true }
        });
        let scoped_inputs = ListInputs {
            account_snapshot: Some(json!({
                "accounts": [{
                    "account_id": "claude:11111111-1111-4111-8111-222222222222:org-alpha",
                    "vm_id": "vm-scoped",
                    "unified": {
                        "headers": {
                            "5h": { "utilization": 0.25, "reset": "2026-12-20T15:00:00.000Z", "status": "allowed" }
                        }
                    }
                }]
            })),
            ..Default::default()
        };
        let scoped_scope = detail_billing_scope(
            &scoped_raw,
            &scoped_inputs,
            &DetailFacts::default(),
            "admin",
            None,
            false,
            now,
        );
        assert_eq!(
            scoped_scope.credential_key.as_deref(),
            Some("anthropic:11111111-1111-4111-8111-222222222222")
        );
    }
}
