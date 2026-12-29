//! The four scheduling states and their record mutators — port of
//! `pool/schedule-state.mjs:1-325` (`stateOfReason`, `deriveScheduleFields`,
//! `applyScheduleOff`, `applyUnschedulable`, `applyClearUnschedulable`,
//! `applyHold`, `applyClearHold`, `migrateScheduleRecord`, `pickScheduleFields`).
//!
//! Priority `off` > `unschedulable` > `restricted` > `on`. vm.json owns
//! `schedule_off`, `schedule_off_reason`, `unschedulable{reason,detail,at}`,
//! `schedule_hold{reason,detail,at}`; `schedulable`, `schedule_manual`,
//! `schedule_disabled_reason` are re-derived on every write for old readers.
//! Every mutator stamps `schedule_updated_at` and `updated_at` with the same ISO
//! time, in that key order — the bytes of vm.json depend on it.

use std::sync::OnceLock;

use regex::Regex;

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::jscompat_local::time::iso_from_ms;
use crate::kind::str_or_empty;

/// Deterministic failures (不可调度) and their panel text.
pub const UNSCHEDULABLE_REASONS: &[(&str, &str)] = &[
    ("no_credential", "无凭证"),
    ("account_missing", "账号不存在"),
    ("account_disabled", "账号已禁用"),
    ("oauth_revoked", "凭证吊销"),
    ("oauth_invalid_grant", "凭证失效"),
    ("oauth_no_refresh", "无刷新令牌"),
    ("oauth_cleared", "凭证已清空"),
    ("oauth_expired", "凭证过期"),
    ("credential_refresh_failed", "刷新失败"),
    ("credential_blocked", "凭证不可用"),
    ("organization_disabled", "组织禁用"),
    ("upstream_billing_required", "禁第三方"),
    ("license_crag_host_over_quota", "CRAG 超额"),
    ("account_verification", "需账号验证"),
    ("proxy_required", "未绑代理"),
    ("proxy_desynced", "代理失配"),
    ("runtime_start_failed", "启动失败"),
    ("maintenance_failed", "自动维护失败"),
    ("circuit_escalated", "熔断升级"),
    ("legacy_unknown", "待确认"),
    ("vm_stopped", "已关机"),
    ("vm_dead", "进程已退出"),
    ("vm_error", "槽位错误"),
    ("vm_disabled", "已禁用"),
    ("quarantined", "已隔离"),
];

pub const HOLD_MAINTENANCE: &str = "maintenance";
pub const HOLD_PROXY: &str = "proxy_cooldown";
const HOLD_REASONS: &[(&str, &str)] = &[(HOLD_MAINTENANCE, "维护中"), (HOLD_PROXY, "代理异常")];

/// Panel tags are caller-chosen and reusable, including across overlapping drains.
pub fn panel_hold_id(hold: &JsValue) -> Option<&str> {
    if hold.get("reason")?.as_str()? != HOLD_MAINTENANCE {
        return None;
    }
    hold.get("detail")?.get("panel_hold_id")?.as_str()
}

pub fn runtime_hold_tag(hold: &JsValue) -> Option<&str> {
    if hold.get("reason")?.as_str()? != HOLD_MAINTENANCE || panel_hold_id(hold).is_some() {
        return None;
    }
    hold.get("detail")?
        .get("tag")?
        .as_str()
        .filter(|tag| tag.starts_with("slot-runtime:"))
}

/// Also used when an orphaned runtime hold is reaped after a restart.
pub(crate) fn take_suspended_panel_hold(vm: &mut JsObject) -> Option<JsValue> {
    let runtime = runtime_hold_tag(vm.get("schedule_hold")?)?;
    let saved = vm.get("suspended_panel_hold")?;
    if saved.get("runtime_tag")?.as_str()? != runtime {
        return None;
    }
    let hold = saved.get("hold")?.clone();
    panel_hold_id(&hold)?;
    vm.remove("suspended_panel_hold");
    Some(hold)
}

/// Who may lift 不可调度.
pub const CLEAR_BY: &[&str] = &[
    "lifecycle",
    "operator",
    "credential_import",
    "proxy_rebind",
    "recover_ok",
    "credential_present",
    "runtime_recovered",
];
const NO_TICKET_REASONS: &[&str] = &["no_credential", "oauth_cleared"];

/// Scope of a 受限 reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scope {
    Slot,
    NewSession,
    None,
}

/// `stateOfReason(reason)` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReasonState {
    pub state: &'static str,
    pub scope: Scope,
    pub soft: bool,
    pub text: String,
}

struct Rules {
    restricted_slot: Vec<(Regex, &'static str)>,
    quota_any: Regex,
    new_session: Vec<(Regex, &'static str, bool)>,
    stateless: Vec<Regex>,
}

fn rules() -> &'static Rules {
    static R: OnceLock<Rules> = OnceLock::new();
    R.get_or_init(|| {
        let re = |p: &str| Regex::new(p).expect("static regex");
        Rules {
            restricted_slot: vec![
                (re(r"^quota_5h"), "5h 限制"),
                (re(r"^quota_7d"), "7d 限制"),
                (re(r"^quota_(\d+[mhd])"), ""), // text derived from the match
                (re(r"^(account_quota_exhausted|rate_limited|rate_limited_unknown|rpm_limited)$"), "限流中"),
                (re(r"^[a-z]+_rate_limited$"), "限流中"),
                (re(r"^(weekly_split_|fable_split|regular_split|fable_quota)"), "周额度切分"),
                (
                    re(r"^(auth_cooldown|authentication_failed_after_refresh|permission_denied|oauth_refresh_required)$"),
                    "鉴权冷却",
                ),
                (re(r"^circuit_(open|probe)$"), "熔断中"),
                (re(r"^(overloaded|provider_overloaded)$"), "过载冷却"),
                (
                    re(r"^(proxy_cooldown|proxy_transport_failure|proxy_or_edge_forbidden|egress_down|proxy_probe_failed|worker_proxy_missing)$"),
                    "代理异常",
                ),
                (re(r"^node_offline$"), "节点离线"),
                (re(r"^kernel_faulted$"), "内核故障"),
                (re(r"^license_crag_host_over_quota$"), "宿主订阅满额"),
                (re(r"^worker_unhealthy$"), "槽服务异常"),
                (re(r"^maintenance$"), "维护中"),
                (re(r"^rest_period$"), "休息时段"),
                (re(r"^openai_degraded$"), "模型降级"),
                (re(r"^(cooldown|account_cooldown|restricted)$"), "冷却中"),
            ],
            quota_any: re(r"^quota_(\d+[mhd])"),
            new_session: vec![
                (re(r"^gate_(5h|7d)_draining$"), "临近闸线", true),
                (re(r"^seats_full$"), "席位满", false),
                (re(r"^sessions_full$"), "对话窗口满", false),
                (re(r"^daily_session_limit$"), "今日新会话上限", false),
            ],
            stateless: [
                r"^(distill_blocked|policy_blocked|crag_policy_blocked|crag_opaque_429|refusal_guard|hard_regex.*|jev.*|decision_model.*)$",
                r"^(sensitive_population|sensitive_capture)$",
                r"^(content_filter_refusal|content_policy_refusal|usage_policy_refusal|third_party_client|invalid_request|invalid_request_schema|thinking_incompatible|entitlement_required|http_\d+)$",
                r"_repairable$",
                r"^(concurrency_limit|concurrency_disabled|rpm_limit|slot_busy|quota_band_inflight|refresh_pending)$",
                r"^(model_cooldown|fable_cooldown|fable_concurrency|fable_timeout|fable_plan_denied|fable_credits_required|fable_rate_limited|fable_requires_max|model_not_allowed|platform_mismatch|codex_vm)$",
                r"^(quota_guard_request_too_large|no_eligible_accounts|pool_overload_cooldown|pool_rate_limited|rate_limited_request|vm_unschedulable|runtime_missing)$",
                r"^(wrap_connection_error|worker_transport_failure|worker_timeout|worker_process_exit|upstream_network_error|stream_interrupted|empty_response|incomplete_assistant|downstream_committed_or_incomplete|provider_timeout|client_cancelled|oauth_unconfirmed)$",
                r"^(pre_reset_generation|pre_reset_started_at|pre_reset_probed_at|missing_reset_timing)$",
                r"^(license_invalid|crag_prompt_replace_empty_unsupported|principal_identity_drift)$",
                r"^sticky$",
            ]
            .iter()
            .map(|p| re(p))
            .collect(),
        }
    })
}

fn lookup(table: &[(&str, &'static str)], key: &str) -> Option<&'static str> {
    table.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// `stateOfReason(reason)`; `None` = unknown code.
pub fn state_of_reason(reason: &str) -> Option<ReasonState> {
    let code = crate::jscompat_local::json::js_trim(reason);
    if code.is_empty() {
        return None;
    }
    if let Some(text) = lookup(UNSCHEDULABLE_REASONS, code) {
        return Some(ReasonState {
            state: "unschedulable",
            scope: Scope::Slot,
            soft: false,
            text: text.into(),
        });
    }
    if let Some(text) = lookup(HOLD_REASONS, code) {
        return Some(ReasonState {
            state: "restricted",
            scope: Scope::Slot,
            soft: false,
            text: text.into(),
        });
    }
    let r = rules();
    for (re, text) in &r.restricted_slot {
        if re.is_match(code) {
            let text = if text.is_empty() {
                let m = r
                    .quota_any
                    .captures(code)
                    .and_then(|c| c.get(1))
                    .map_or("", |m| m.as_str());
                format!("{m} 限制")
            } else {
                (*text).to_string()
            };
            return Some(ReasonState {
                state: "restricted",
                scope: Scope::Slot,
                soft: false,
                text,
            });
        }
    }
    for (re, text, soft) in &r.new_session {
        if re.is_match(code) {
            return Some(ReasonState {
                state: "restricted",
                scope: Scope::NewSession,
                soft: *soft,
                text: (*text).into(),
            });
        }
    }
    if r.stateless.iter().any(|re| re.is_match(code)) {
        return Some(ReasonState {
            state: "on",
            scope: Scope::None,
            soft: false,
            text: String::new(),
        });
    }
    None
}

pub fn is_unschedulable_reason(reason: &str) -> bool {
    state_of_reason(reason).is_some_and(|s| s.state == "unschedulable")
}

/// Errors of the mutators (Node throws).
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ScheduleError {
    #[error("not an unschedulable reason: {0}")]
    NotUnschedulable(String),
    #[error("clearUnschedulable not allowed by: {0}")]
    ClearNotAllowed(String),
    #[error("not a hold reason: {0}")]
    NotHold(String),
}

/// `String(x).slice(0, n)` on UTF-16 code units (a split surrogate pair becomes U+FFFD).
pub fn js_slice_prefix(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            if units < n {
                out.push('\u{FFFD}');
            }
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

fn stamp(vm: &mut JsObject, now_ms: i64) {
    let iso = iso_from_ms(now_ms);
    vm.set("schedule_updated_at", iso.clone());
    vm.set("updated_at", iso);
}

fn is_true(v: Option<&JsValue>) -> bool {
    v == Some(&JsValue::Bool(true))
}

fn reason_of(v: Option<&JsValue>) -> Option<JsValue> {
    v.and_then(|x| x.get("reason"))
        .filter(|r| r.truthy())
        .cloned()
}

/// `deriveScheduleFields(vm, { preserveStatus })`.
pub fn derive_schedule_fields(vm: &mut JsObject, preserve_status: bool) {
    let off = is_true(vm.get("schedule_off"));
    let bad = reason_of(vm.get("unschedulable"));
    let hold = reason_of(vm.get("schedule_hold"));
    let schedulable = !off && bad.is_none() && hold.is_none();
    vm.set("schedulable", schedulable);
    vm.set("schedule_manual", off);
    let disabled = match bad {
        Some(b) => b,
        None if off => match vm.get("schedule_off_reason") {
            Some(r) if r.truthy() => r.clone(),
            _ => JsValue::from("disabled"),
        },
        None => hold.unwrap_or(JsValue::Null),
    };
    vm.set("schedule_disabled_reason", disabled);
    let status = str_or_empty(vm.get("status")).to_lowercase();
    if schedulable && status == "paused" {
        vm.set("status", "running");
    }
    if !preserve_status && !schedulable && status == "running" {
        vm.set("status", "paused");
    }
}

/// True when the slot is in `lifecycle.state == "retiring"`.
pub fn is_retiring(vm: &JsObject) -> bool {
    vm.get("lifecycle")
        .and_then(|l| l.get("state"))
        .and_then(JsValue::as_str)
        == Some("retiring")
}

/// True when the slot is in `lifecycle.state == "quarantined"`.
pub fn is_quarantined(vm: &JsObject) -> bool {
    vm.get("lifecycle")
        .and_then(|l| l.get("state"))
        .and_then(JsValue::as_str)
        == Some("quarantined")
}

/// A quarantined or retiring slot keeps its `unschedulable` against every path except the
/// lifecycle judge itself (`by = "lifecycle"`) and an operator credential import
/// (`by = "credential_import"`).
pub fn lifecycle_locked(vm: &JsObject, by: Option<&str>) -> bool {
    match vm
        .get("lifecycle")
        .and_then(|l| l.get("state"))
        .and_then(JsValue::as_str)
    {
        Some("retiring") => true,
        Some("quarantined") => !matches!(by, Some("lifecycle" | "credential_import")),
        _ => false,
    }
}

/// A fresh credential imported by an operator ends a quarantine (`schedule-state.mjs:endQuarantineOnImport`).
fn end_quarantine_on_import(vm: &mut JsObject, now_ms: i64) -> bool {
    if !is_quarantined(vm) {
        return false;
    }
    let evidence = vm
        .get("lifecycle")
        .and_then(|l| l.get("evidence"))
        .cloned()
        .unwrap_or_else(|| JsValue::Array(Vec::new()));
    let mut lc = JsObject::new();
    lc.set("state", "active");
    lc.set("since", iso_from_ms(now_ms));
    lc.set("reason", "reimported");
    lc.set("evidence", evidence);
    vm.set("lifecycle", lc);
    true
}

/// `applyScheduleOff(vm, off, { reason, now, preserveStatus })`.
pub fn apply_schedule_off(
    vm: &mut JsObject,
    off: bool,
    reason: Option<&str>,
    now_ms: i64,
    preserve_status: bool,
) {
    if off {
        vm.set("schedule_off", true);
        match reason {
            Some(r) if !r.is_empty() && r != "disabled" => {
                vm.set("schedule_off_reason", js_slice_prefix(r, 64))
            }
            _ => {
                vm.remove("schedule_off_reason");
            }
        }
    } else {
        vm.remove("schedule_off");
        vm.remove("schedule_off_reason");
        // SAFEFIX M1 (DIFFERENCES D20) + lifecycle lock: switching scheduling on does not wash out
        // `exit_released:` or a quarantined/retiring slot's `unschedulable`.
        if !keeps_exit_released_marker(vm) && !lifecycle_locked(vm, None) {
            remove_unschedulable(vm, now_ms);
            clear_pending_auto_stop(vm);
        }
    }
    stamp(vm, now_ms);
    derive_schedule_fields(vm, preserve_status);
}

/// `unschedulable` is `proxy_required` with an `exit_released:<id>` detail and the record has no
/// exit: the operator released the exit; the slot stays 不可调度 until an explicit rebind.
pub fn keeps_exit_released_marker(vm: &JsObject) -> bool {
    !crate::naming::has_bound_exit(vm.get("proxy"))
        && vm.get("unschedulable").is_some_and(|u| {
            str_or_empty(u.get("reason")) == "proxy_required"
                && str_or_empty(u.get("detail"))
                    .starts_with(crate::exit_control::EXIT_RELEASED_PREFIX)
        })
}

/// Drop `unschedulable`. A SIWC slot has no Codex credential to serve with, so whatever marker is
/// lifted (start failure, missing exit, operator switch) it falls back to `no_credential`.
fn remove_unschedulable(vm: &mut JsObject, now_ms: i64) {
    let kept = str_or_empty(vm.get("unschedulable").and_then(|u| u.get("reason")));
    if !crate::siwc::is_siwc_slot(vm) {
        vm.remove("unschedulable");
    } else if kept != "no_credential" {
        let mut u = JsObject::new();
        u.set("reason", "no_credential");
        u.set("detail", JsValue::Null);
        u.set("at", iso_from_ms(now_ms));
        vm.set("unschedulable", u);
    }
}

fn clear_pending_auto_stop(vm: &mut JsObject) {
    if vm
        .get("auto_stop")
        .and_then(|a| a.get("state"))
        .and_then(JsValue::as_str)
        == Some("pending")
    {
        vm.remove("auto_stop");
    }
}

fn detail_or_null(detail: Option<JsValue>) -> JsValue {
    detail.filter(JsValue::truthy).unwrap_or(JsValue::Null)
}

/// `applyUnschedulable(vm, reason, detail, { now })`.
pub fn apply_unschedulable(
    vm: &mut JsObject,
    reason: &str,
    detail: Option<JsValue>,
    now_ms: i64,
) -> Result<(), ScheduleError> {
    if !is_unschedulable_reason(reason) {
        return Err(ScheduleError::NotUnschedulable(reason.into()));
    }
    let mut u = JsObject::new();
    u.set("reason", reason);
    u.set("detail", detail_or_null(detail));
    u.set("at", iso_from_ms(now_ms));
    vm.set("unschedulable", u);
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
    Ok(())
}

/// `applyClearUnschedulable(vm, { by, now })`.
pub fn apply_clear_unschedulable(
    vm: &mut JsObject,
    by: &str,
    now_ms: i64,
) -> Result<(), ScheduleError> {
    if !CLEAR_BY.contains(&by) {
        return Err(ScheduleError::ClearNotAllowed(by.into()));
    }
    if by == "credential_import"
        && end_quarantine_on_import(vm, now_ms)
        && vm.get("unschedulable").is_none_or(|u| !u.truthy())
    {
        stamp(vm, now_ms);
        derive_schedule_fields(vm, true);
        return Ok(());
    }
    let Some(u) = vm.get("unschedulable").filter(|u| u.truthy()) else {
        return Ok(());
    };
    if lifecycle_locked(vm, Some(by)) {
        return Ok(());
    }
    if by == "credential_present"
        && !NO_TICKET_REASONS.contains(&str_or_empty(u.get("reason")).as_str())
    {
        return Ok(());
    }
    remove_unschedulable(vm, now_ms);
    clear_pending_auto_stop(vm);
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
    Ok(())
}

/// `applyHold(vm, reason, detail, { now })`.
pub fn apply_hold(
    vm: &mut JsObject,
    reason: &str,
    detail: Option<JsValue>,
    now_ms: i64,
) -> Result<(), ScheduleError> {
    if lookup(HOLD_REASONS, reason).is_none() {
        return Err(ScheduleError::NotHold(reason.into()));
    }
    let mut h = JsObject::new();
    h.set("reason", reason);
    h.set("detail", detail_or_null(detail));
    h.set("at", iso_from_ms(now_ms));
    vm.set("schedule_hold", h);
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
    Ok(())
}

/// `applyClearHold(vm, reason, { tag, now })`: only a matching hold (and tag) is cleared.
pub fn apply_clear_hold(vm: &mut JsObject, reason: &str, tag: Option<&JsValue>, now_ms: i64) {
    let Some(hold) = vm.get("schedule_hold").filter(|h| h.truthy()) else {
        return;
    };
    if hold.get("reason").and_then(JsValue::as_str) != Some(reason) {
        return;
    }
    if let Some(t) = tag.filter(|t| !t.is_null()) {
        let have = hold.get("detail").and_then(|d| d.get("tag"));
        if have != Some(t) {
            return;
        }
    }
    if let Some(previous) = take_suspended_panel_hold(vm) {
        vm.set("schedule_hold", previous);
    } else {
        vm.remove("schedule_hold");
    }
    stamp(vm, now_ms);
    derive_schedule_fields(vm, true);
}

fn re_match(pattern: &'static str, flags_ci: bool, text: &str) -> bool {
    let p = if flags_ci {
        format!("(?i){pattern}")
    } else {
        pattern.to_string()
    };
    Regex::new(&p).map(|r| r.is_match(text)).unwrap_or(false)
}

fn sched_at(vm: &JsObject) -> JsValue {
    vm.get("schedule_updated_at")
        .filter(|v| v.truthy())
        .cloned()
        .unwrap_or(JsValue::Null)
}

/// `migrateScheduleRecord(vm)`: one-shot conversion of pre-four-state records.
pub fn migrate_schedule_record(vm: &mut JsObject) -> bool {
    if is_true(vm.get("schedule_off"))
        || vm.get("unschedulable").is_some_and(JsValue::truthy)
        || vm.get("schedule_hold").is_some_and(JsValue::truthy)
    {
        return false;
    }
    if vm.get("schedulable") != Some(&JsValue::Bool(false)) {
        return false;
    }
    let reason =
        crate::jscompat_local::json::js_trim(&str_or_empty(vm.get("schedule_disabled_reason")))
            .to_string();
    let at = sched_at(vm);
    let obj3 = |reason: &str, detail: JsValue, at: JsValue| {
        let mut o = JsObject::new();
        o.set("reason", reason);
        o.set("detail", detail);
        o.set("at", at);
        o
    };
    if is_true(vm.get("schedule_manual"))
        || reason == "disabled"
        || reason == "stopped"
        || reason.is_empty()
    {
        vm.set("schedule_off", true);
        if !reason.is_empty() && reason != "disabled" {
            vm.set("schedule_off_reason", js_slice_prefix(&reason, 64));
        }
    } else if is_unschedulable_reason(&reason) {
        let detail = vm
            .get("schedule_disabled_detail")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null);
        vm.set("unschedulable", obj3(&reason, detail, at));
    } else if reason == "slot SOCKS5 proxy is required" {
        let mut d = JsObject::new();
        d.set("message", reason.clone());
        vm.set(
            "unschedulable",
            obj3("proxy_required", JsValue::Object(d), at),
        );
    } else if re_match(r"^(kernel_update|[a-z_]*_worker_reload)$", false, &reason) {
        let mut d = JsObject::new();
        d.set("tag", reason.clone());
        vm.set(
            "schedule_hold",
            obj3(HOLD_MAINTENANCE, JsValue::Object(d), at),
        );
    } else if re_match(r"(egress_down|proxy_probe_failed|\|proxy=)", false, &reason) {
        let proxy_id = Regex::new(r"\|proxy=([^|\s]+)").ok().and_then(|r| {
            r.captures(&reason)
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().to_string())
        });
        let mut d = JsObject::new();
        d.set("tag", JsValue::from(proxy_id));
        d.set("message", reason.clone());
        vm.set("schedule_hold", obj3(HOLD_PROXY, JsValue::Object(d), at));
    } else if re_match(
        r"^(quota_\d+[mhd]|account_quota_exhausted|rate_limited|quota_refresh_failed)",
        false,
        &reason,
    ) {
        // Quota parks live on temp_unschedulable_* and are re-derived live.
    } else if re_match(
        r"runtime start failed|start|boot|container|docker|kernel",
        true,
        &reason,
    ) {
        let mut d = JsObject::new();
        d.set("message", js_slice_prefix(&reason, 240));
        vm.set(
            "unschedulable",
            obj3("runtime_start_failed", JsValue::Object(d), at),
        );
    } else {
        let mut d = JsObject::new();
        d.set("raw", js_slice_prefix(&reason, 240));
        vm.set(
            "unschedulable",
            obj3("legacy_unknown", JsValue::Object(d), at),
        );
    }
    derive_schedule_fields(vm, true);
    true
}

/// The resolved four-state of a record (owned fields only; quota/cooldown/seat
/// restrictions are live conditions evaluated by the scheduler, not stored).
#[derive(Clone, Debug, PartialEq)]
pub enum ScheduleState {
    Off { reason: Option<String> },
    Unschedulable { reason: String, detail: JsValue },
    Restricted { hold: String, detail: JsValue },
    On,
}

/// Priority `off` > `unschedulable` > `restricted(hold)` > `on`.
pub fn schedule_state_of(vm: &JsObject) -> ScheduleState {
    if is_true(vm.get("schedule_off")) {
        return ScheduleState::Off {
            reason: vm
                .get("schedule_off_reason")
                .and_then(JsValue::as_str)
                .map(str::to_string),
        };
    }
    if let Some(u) = vm.get("unschedulable").filter(|u| u.truthy()) {
        if let Some(r) = reason_of(Some(u)) {
            return ScheduleState::Unschedulable {
                reason: r.to_js_string(),
                detail: u.get("detail").cloned().unwrap_or(JsValue::Null),
            };
        }
    }
    if let Some(h) = vm.get("schedule_hold").filter(|h| h.truthy()) {
        if let Some(r) = reason_of(Some(h)) {
            return ScheduleState::Restricted {
                hold: r.to_js_string(),
                detail: h.get("detail").cloned().unwrap_or(JsValue::Null),
            };
        }
    }
    ScheduleState::On
}
