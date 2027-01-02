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
use super::{js, quota, summary};
use serde_json::{Map, Value, json};
use vm2_store::repos::credential_window_summaries::{
    WINDOW_STATUS_CLOSED, WindowSummaryRecord, same_cycle_end,
};

mod windows;

use windows::build_account_billing;
pub use windows::{detail_billing_scope, last_closed_window};

#[derive(Clone, Debug, Default)]
pub struct DetailFacts {
    pub lifecycle_detail: Option<Value>,
    pub supplier_tag: Option<Value>,
    pub slot_identity: Option<Value>,
    pub kernel_health: Option<Value>,
    pub process_status: Value,
    pub official_cc: Value,
    pub cost_by_model: Vec<Value>,
    pub usage_stats: Value,
    pub prev_window_costs: Map<String, Value>,
    pub persisted_window_summaries: Vec<WindowSummaryRecord>,
}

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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClosedWindowMeta {
    pub key: &'static str,
    pub start: String,
    pub end: String,
    pub used_ratio: f64,
    pub coverage_complete: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BillingScope {
    pub vm_id: Option<Value>,
    pub account_id: Option<Value>,
    pub credential_key: Option<String>,
    pub provider: String,
    pub owner_user_id: Option<String>,
    pub lifecycle_id: Option<String>,
    /// Clamps raw `usage_logs` reads on reused slots so a new credential never absorbs prior traffic.
    pub credential_loaded_at_ms: Option<i64>,
    pub caller_role: String,
    pub closed_windows: Vec<(&'static str, Value, f64)>,
    pub closed_window_meta: Vec<ClosedWindowMeta>,
    pub open_windows: Vec<OpenWindowSnapshot>,
    pub has_cost: bool,
    pub owner_change: Option<Option<i64>>,
    pub now: f64,
}

impl BillingScope {
    pub fn reads_beyond_by_model(&self, by_model: &[Value]) -> bool {
        self.has_cost || !by_model.is_empty()
    }

    pub fn reads_window_summaries(&self) -> bool {
        !self.closed_windows.is_empty() || self.credential_key.is_some()
    }
}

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

/// Returns `None` for unbound slots (`has_token == false`) so empty slots never inherit prior window history.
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

pub fn last_segment(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or("")
}
