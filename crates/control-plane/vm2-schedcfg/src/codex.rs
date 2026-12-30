//! Codex slots: one `codex_vm` node + its virtual-pool member (the Codex branch of the
//! `buildConfigSnapshot` loop, scheduler-runtime.mjs:3243-3394, v2.0.203), the Codex branch of
//! `buildTelemetryBatch` (:3847-3982), and the pure helpers they read:
//!
//! - `mergeCodexRuntimeIntoVm` (pool/codex-runtime-store.mjs:129) with `toIso` (:65);
//! - `extraToCodexSnapshot` / `extractCodexWindows` / `normalizeCodexLimits` /
//!   `codexLimitsToQuota` / `buildCodexUsageView` (protocol/codex-usage.mjs:185-448);
//! - `extraFromSummary` / `quotaReset7dAt` / `codexScheduleLevel` (pool/codex-slot-pool.mjs:49-171);
//! - the Codex branch of `extractQuotaDetailsForVm` (scheduler-runtime.mjs:748-780).

use crate::claude::{
    SlotCtx, build_active_hours_window, build_vm_runtime_capabilities, format_node_key,
    is_soft_quota_temp_park_reason, normalize_model_allowlist, temp_unschedulable_state,
};
use crate::codex_quota_record::{self, FieldValue, newest_codex_reading};
use crate::credential_weight::automatic_schedule_level;
use crate::js::{
    Js, clamp_int, coalesce, is_integer_number, is_nullish, n, opt_num, optional_positive_int,
    path, positive_int_or_null, prop, to_js_string, to_number, truthy,
};
use scheduler_proto::codex_quota::QuotaField;
use serde_json::{Map, Value, json};
use vm2_core::jscompat_local::math_round;
use vm2_core::jscompat_local::string::js_trim;
use vm2_core::jscompat_local::time::{date_parse, iso_millis};
use vm2_core::jscompat_local::value::{
    delete as js_delete, object_like, set as js_set, spread as js_spread,
};
use vm2_sched_helpers::panel::slots::quota::parse_reset_ms;

/// What one Codex slot contributes to the snapshot (same shape as [`crate::claude::SlotOut`]).
pub struct CodexOut {
    pub node: Value,
    pub member: Value,
    /// `"<node_key>:<level>"` when the schedule level is automatic.
    pub auto_tier_part: Option<String>,
}

/// Match the kernel supervisor's startup/reconcile lifecycle. Hard-down slots
/// have no registered account and must not be eligible, even before telemetry.
fn codex_status_is_down(status: &str) -> bool {
    matches!(
        status,
        "stopped" | "dead" | "error" | "disabled" | "deleted"
    )
}

pub fn codex_chatgpt_account_session_key(vm: &Value) -> Option<String> {
    chatgpt_account_key(vm.pointer("/codex/chatgpt_account_id"))
}

pub(crate) fn chatgpt_account_key(id: Option<&Value>) -> Option<String> {
    chatgpt_id_key(id.and_then(Value::as_str))
}

pub fn chatgpt_id_key(id: Option<&str>) -> Option<String> {
    let id = id.map(str::trim).filter(|s| !s.is_empty())?;
    use sha2::{Digest, Sha256};
    Some(format!("openai:{:x}", Sha256::digest(id.as_bytes())))
}

/// Resolve the daily-session `account_key` for a Codex VM, matching `DailySessionLedger::account_key`:
/// hashed `openai:<sha256(codex.chatgpt_account_id)>` when present, otherwise `codex_vm:<vm.id>`.
pub fn resolve_codex_account_session_key(vm: &Value) -> String {
    if let Some(key) = codex_chatgpt_account_session_key(vm) {
        return key;
    }
    let id = prop(Some(vm), "id");
    if truthy(id) {
        let id_str = to_js_string(id);
        let trimmed = js_trim(&id_str);
        if !trimmed.is_empty() {
            return format_node_key("codex_vm", trimmed);
        }
    }
    String::new()
}

pub fn quota_grant(vm: &Value) -> scheduler_proto::CodexGrant {
    scheduler_proto::CodexGrant {
        account_key: codex_chatgpt_account_session_key(vm)
            .unwrap_or_default()
            .into(),
        version: grant_version(vm),
    }
    .for_slot(vm["id"].as_str().unwrap_or_default().trim())
}

pub fn grant_version(vm: &Value) -> Option<u64> {
    let version = vm.pointer("/codex/_token_version")?.as_f64()?;
    (version >= 0.0 && version.fract() == 0.0).then_some(version as u64)
}

/// `isCodexVm(vm)` (vm/vm-kind.mjs:57).
pub fn is_codex_vm(vm: &Value) -> bool {
    vm2_sched_helpers::slot::kind::is_codex_vm(&vm2_sched_helpers::slot::json_bridge::from_serde(
        vm,
    ))
}

// ------------------------------------------------------------------------- codex-usage.mjs

/// `num(value)` (codex-usage.mjs:11).
fn num_of(v: Js<'_>) -> Option<f64> {
    if is_nullish(v) || v.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(v);
    x.is_finite().then_some(x)
}

/// `int(value)` (codex-usage.mjs:17).
fn int_of(v: Js<'_>) -> Option<f64> {
    num_of(v).map(f64::trunc)
}

/// `v || null`.
fn truthy_or_null(v: Js<'_>) -> Value {
    if truthy(v) {
        v.cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    }
}

/// `v ?? null`.
fn or_null(v: Js<'_>) -> Value {
    v.filter(|x| !x.is_null()).cloned().unwrap_or(Value::Null)
}

fn empty_snapshot() -> Value {
    json!({
        "primary_used_percent": null,
        "primary_reset_after_seconds": null,
        "primary_window_minutes": null,
        "primary_reset_at": null,
        "secondary_used_percent": null,
        "secondary_reset_after_seconds": null,
        "secondary_window_minutes": null,
        "secondary_reset_at": null,
        "primary_over_secondary_percent": null,
        "updated_at": null,
    })
}

/// Read role fields first, including explicit nulls. A normalized copy can fill a
/// missing key only on the role that owns that window, even before SQL backfill.
pub fn extra_to_codex_snapshot(extra: Js<'_>) -> Value {
    // An array is an object in JS but owns none of these keys: the empty snapshot as well.
    let Some(Value::Object(m)) = extra else {
        return empty_snapshot();
    };
    let owners = runtime_window_roles(m, [true, true]);
    let mut snapshot = json!({
        "primary_over_secondary_percent": opt_num(num_of(m.get("codex_primary_over_secondary_percent"))),
        "updated_at": truthy_or_null(crate::js::or(m.get("codex_usage_updated_at"), m.get("updated_at"))),
    });
    for role in ["primary", "secondary"] {
        let window = owners
            .iter()
            .position(|&owner| owner == Some(role))
            .map(|index| QuotaField::WINDOWS[index]);
        let pick = |suffix: &str| {
            m.get(&format!("codex_{role}_{suffix}"))
                .or_else(|| m.get(&format!("codex_{}_{suffix}", window?.id())))
        };
        snapshot[format!("{role}_used_percent")] = opt_num(num_of(pick("used_percent")));
        snapshot[format!("{role}_reset_after_seconds")] =
            opt_num(int_of(pick("reset_after_seconds")));
        snapshot[format!("{role}_window_minutes")] = opt_num(int_of(pick("window_minutes")));
        snapshot[format!("{role}_reset_at")] = truthy_or_null(pick("reset_at"));
    }
    snapshot
}

/// `codexWindowIdFromMinutes(minutes)` (codex-usage.mjs:275).
pub fn codex_window_id_from_minutes(minutes: Option<f64>) -> Option<String> {
    let mins = minutes.filter(|m| m.is_finite()).map(f64::trunc)?;
    if mins <= 0.0 {
        return None;
    }
    let s = |x: f64| to_js_string(Some(&n(x)));
    Some(
        if let Some(field) = QuotaField::window_from_minutes(mins as i64) {
            field.id().to_owned()
        } else if mins == 1440.0 {
            "24h".to_owned()
        } else if mins > 1440.0 && mins % 1440.0 == 0.0 {
            format!("{}d", s(mins / 1440.0))
        } else if mins % 60.0 == 0.0 {
            format!("{}h", s(mins / 60.0))
        } else {
            format!("{}m", s(mins))
        },
    )
}

/// One entry of `extractCodexWindows`.
#[derive(Clone, Debug)]
struct Win {
    id: String,
    role: Option<&'static str>,
    used: Option<f64>,
    reset_at: Value,
    reset_after: Option<f64>,
    minutes: Option<f64>,
}

impl Win {
    fn has_data(&self) -> bool {
        self.used.is_some() || self.reset_after.is_some() || !self.reset_at.is_null()
    }

    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "label": self.id,
            "used_percent": opt_num(self.used),
            "reset_at": self.reset_at,
            "reset_after_seconds": opt_num(self.reset_after),
            "window_minutes": opt_num(self.minutes),
        })
    }
}

/// `extractCodexWindows(snapshot)` (codex-usage.mjs:307).
fn extract_codex_windows(snapshot: &Value) -> Vec<Win> {
    struct Slot {
        role: &'static str,
        minutes: Option<f64>,
        used: Option<f64>,
        reset_after: Option<f64>,
        reset_at: Value,
        has_data: bool,
    }
    let s = Some(snapshot);
    let raw = |role: &'static str| {
        let minutes = int_of(prop(s, &format!("{role}_window_minutes")));
        let used = num_of(prop(s, &format!("{role}_used_percent")));
        let reset_after = int_of(prop(s, &format!("{role}_reset_after_seconds")));
        let reset_at = truthy_or_null(prop(s, &format!("{role}_reset_at")));
        let has_data = used.is_some() || reset_after.is_some() || !reset_at.is_null();
        Slot {
            role,
            minutes,
            used,
            reset_after,
            reset_at,
            has_data,
        }
    };
    let slots = [raw("primary"), raw("secondary")];
    let explicit: Vec<Option<String>> = slots
        .iter()
        .map(|sl| {
            if sl.minutes.is_some_and(|m| m > 0.0) {
                codex_window_id_from_minutes(sl.minutes)
            } else {
                None
            }
        })
        .collect();
    let has = |id: &str| explicit.iter().any(|e| e.as_deref() == Some(id));
    let mut by_id: Vec<Win> = Vec::new();
    for sl in slots {
        if !sl.has_data || sl.minutes.is_some_and(|m| m <= 0.0) {
            continue;
        }
        let (id, window_minutes) = if sl.minutes.is_some() {
            (codex_window_id_from_minutes(sl.minutes), sl.minutes)
        } else {
            let id = if sl.role == "primary" {
                if has("7d") && !has("5h") { "5h" } else { "7d" }
            } else if has("5h") && !has("7d") {
                "7d"
            } else {
                "5h"
            };
            (
                Some(id.to_owned()),
                Some(if id == "5h" { 300.0 } else { 10080.0 }),
            )
        };
        let Some(id) = id else {
            continue;
        };
        let entry = Win {
            id,
            role: Some(sl.role),
            used: sl.used,
            reset_at: sl.reset_at,
            reset_after: sl.reset_after,
            minutes: window_minutes,
        };
        match by_id.iter_mut().find(|w| w.id == entry.id) {
            None => by_id.push(entry),
            Some(prev) => {
                if prev.used.is_none() && entry.used.is_some() {
                    *prev = entry;
                }
            }
        }
    }
    by_id.sort_by(|a, b| {
        let x = a.minutes.unwrap_or(f64::INFINITY);
        let y = b.minutes.unwrap_or(f64::INFINITY);
        x.partial_cmp(&y).unwrap_or(std::cmp::Ordering::Equal)
    });
    by_id
}

/// `normalizeCodexLimits(snapshot)` (codex-usage.mjs:346) over already extracted windows.
fn limits_of(windows: &[Win]) -> Value {
    let w5 = windows.iter().find(|w| w.id == "5h");
    let w7 = windows.iter().find(|w| w.id == "7d");
    let reset = |w: Option<&Win>| w.map(|w| w.reset_at.clone()).unwrap_or(Value::Null);
    json!({
        "used_5h_percent": opt_num(w5.and_then(|w| w.used)),
        "reset_5h_seconds": opt_num(w5.and_then(|w| w.reset_after)),
        "window_5h_minutes": opt_num(w5.and_then(|w| w.minutes)),
        "reset_5h_at": reset(w5),
        "used_7d_percent": opt_num(w7.and_then(|w| w.used)),
        "reset_7d_seconds": opt_num(w7.and_then(|w| w.reset_after)),
        "window_7d_minutes": opt_num(w7.and_then(|w| w.minutes)),
        "reset_7d_at": reset(w7),
    })
}

/// `normalizeCodexLimits(snapshot)` (codex-usage.mjs:346).
pub fn normalize_codex_limits(snapshot: &Value) -> Value {
    limits_of(&extract_codex_windows(snapshot))
}

/// `windowReadingExpired(resetAt, now)` (codex-usage.mjs:376).
fn window_reading_expired(reset_at: Js<'_>, now: f64) -> bool {
    match reset_at {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) if s.is_empty() => false,
        Some(Value::Number(x)) => x.as_f64().is_some_and(|ms| ms <= now),
        Some(other) => date_parse(&to_js_string(Some(other))).is_some_and(|ms| ms <= now),
    }
}

/// `statusFromPercent(percent)` (codex-usage.mjs:397).
fn status_from_percent(p: Option<f64>) -> Value {
    match p {
        None => Value::Null,
        Some(x) if x >= 100.0 => json!("limited"),
        Some(x) if x >= 90.0 => json!("warn"),
        Some(x) if x >= 75.0 => json!("caution"),
        Some(_) => json!("ok"),
    }
}

/// `codexLimitsToQuota(limits, now)` (codex-usage.mjs:382).
fn codex_limits_to_quota(limits: &Value, now: f64) -> Value {
    let l = Some(limits);
    let expired_5h = window_reading_expired(prop(l, "reset_5h_at"), now);
    let expired_7d = window_reading_expired(prop(l, "reset_7d_at"), now);
    let pct = |k: &str| prop(l, k).and_then(Value::as_f64);
    let ratio = |p: Option<f64>| opt_num(p.map(|x| (x / 100.0).clamp(0.0, 1.0)));
    let gate = |expired: bool, v: Value| if expired { Value::Null } else { v };
    json!({
        "utilization_5h": gate(expired_5h, ratio(pct("used_5h_percent"))),
        "utilization_7d": gate(expired_7d, ratio(pct("used_7d_percent"))),
        "reset_5h": gate(expired_5h, truthy_or_null(prop(l, "reset_5h_at"))),
        "reset_7d": gate(expired_7d, truthy_or_null(prop(l, "reset_7d_at"))),
        "status_5h": gate(expired_5h, status_from_percent(pct("used_5h_percent"))),
        "status_7d": gate(expired_7d, status_from_percent(pct("used_7d_percent"))),
    })
}

/// `isCodexSnapshot(value)` (codex-usage.mjs:405).
fn is_codex_snapshot(v: Js<'_>) -> bool {
    matches!(v, Some(Value::Object(m)) if m.contains_key("primary_used_percent"))
}

// A custom role can hide a third (standard) window. Only the normalized copy written
// by the field merge has its own clock and can restore that window.
fn stored_windows_and_roles(input: &Value, snapshot: &Value) -> Vec<Win> {
    let mut windows = extract_codex_windows(snapshot);
    if !input
        .as_object()
        .is_some_and(codex_quota_record::has_custom_window)
    {
        return windows;
    }
    for id in ["5h", "7d"] {
        if windows.iter().any(|w| w.id == id)
            || (input.get(format!("codex_{id}_sampled_at")).is_none()
                && input.get(format!("codex_{id}_reset_sampled_at")).is_none())
        {
            continue;
        }
        let field = |suffix: &str| input.get(format!("codex_{id}_{suffix}"));
        windows.push(Win {
            id: id.to_owned(),
            role: None,
            used: num_of(field("used_percent")),
            reset_after: int_of(field("reset_after_seconds")),
            reset_at: truthy_or_null(field("reset_at")),
            minutes: int_of(field("window_minutes")),
        });
    }
    windows
}

/// `buildCodexUsageView(extraOrSnapshot, now)` (codex-usage.mjs:410): accepts extra, a snapshot, or
/// a previously built view.
pub fn build_codex_usage_view(input: Js<'_>, now: f64) -> Value {
    let empty = json!({});
    let input = match input {
        Some(v @ (Value::Object(_) | Value::Array(_))) => v,
        _ => &empty,
    };
    let snapshot = snapshot_of(input);
    let extracted = stored_windows_and_roles(input, &snapshot);
    let limits = limits_of(&extracted);
    let quota = codex_limits_to_quota(&limits, now);
    let non_standard = extracted.iter().any(|w| w.id != "5h" && w.id != "7d");
    let has_5h = extracted.iter().any(|w| w.id == "5h" && w.has_data());
    let has_7d = extracted.iter().any(|w| w.id == "7d" && w.has_data());
    let weekly_only = !non_standard && has_7d && !has_5h;
    let windows = if non_standard || weekly_only {
        Value::Array(extracted.iter().map(Win::to_json).collect())
    } else {
        let l = Some(&limits);
        let g = |k: &str| prop(l, k).cloned().unwrap_or(Value::Null);
        json!([
            {
                "id": "5h",
                "label": "5h",
                "used_percent": g("used_5h_percent"),
                "reset_at": g("reset_5h_at"),
                "reset_after_seconds": g("reset_5h_seconds"),
                "window_minutes": g("window_5h_minutes"),
            },
            {
                "id": "7d",
                "label": "7d",
                "used_percent": g("used_7d_percent"),
                "reset_at": g("reset_7d_at"),
                "reset_after_seconds": g("reset_7d_seconds"),
                "window_minutes": g("window_7d_minutes"),
            },
        ])
    };
    json!({
        "snapshot": snapshot,
        "limits": limits,
        "quota": quota,
        "unit": "percent_used",
        "windows": windows,
    })
}

/// The snapshot `buildCodexUsageView` reads out of an extra, a snapshot or a built view.
fn snapshot_of(input: &Value) -> Value {
    if is_codex_snapshot(Some(input)) {
        input.clone()
    } else if is_codex_snapshot(prop(Some(input), "snapshot")) {
        prop(Some(input), "snapshot")
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        extra_to_codex_snapshot(Some(input))
    }
}

/// A persisted sample time: epoch milliseconds as a number or as a numeric string (older writers
/// stringify epoch ms, which the restart seed parsed before #4635), or a date string. `None` for
/// anything else, non-finite or not positive.
pub fn codex_sample_time_ms(v: Option<&Value>) -> Option<i64> {
    v.and_then(scheduler_proto::codex_quota::parse_sample_time)
        .and_then(|ms| i64::try_from(ms).ok())
}

/// When the 5h / 7d windows of a persisted reading (`codex.extra`, a runtime row's `extra`, a
/// snapshot or a built view) were sampled. `None` when it has no window reading or no sample
/// time: such a reading (a 429 that only left `codex_limited_until`, a credits-only patch) cannot
/// say which of two readings is newer. The row-level `usage_updated_at` is not the window time:
/// the data plane advances it on every event, including those without window data.
pub fn codex_window_reading_sampled_ms(reading: &Value, now: f64) -> Option<i64> {
    let view = build_codex_usage_view(Some(reading), now);
    let limits = prop(Some(&view), "limits");
    let has_window = ["used_5h_percent", "used_7d_percent"]
        .iter()
        .any(|k| prop(limits, k).and_then(Value::as_f64).is_some());
    if !has_window {
        return None;
    }
    codex_sample_time_ms(path(Some(&view), &["snapshot", "updated_at"]))
}

/// One standard window of a persisted Codex reading, classified the way the usage view does.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexWindowReading {
    pub used_percent: Option<f64>,
    /// As stored (ISO string or epoch number), `Null` when absent.
    pub reset_at: Value,
    pub reset_after_seconds: Option<f64>,
    /// When this window was sampled: its own `codex_<id>_sampled_at` when a merge carried it
    /// over from an older reading ([`merge_codex_extra`]), else the reading's sample time.
    pub sampled_ms: Option<i64>,
}

impl CodexWindowReading {
    /// The absolute reset, resolving a relative one (`reset_after_seconds`) from the window's
    /// own sample time.
    pub fn absolute_reset(&self) -> Value {
        if truthy(Some(&self.reset_at)) {
            return self.reset_at.clone();
        }
        match (self.reset_after_seconds, self.sampled_ms) {
            (Some(after), Some(at)) if after > 0.0 => {
                iso_millis(at as f64 + after * 1000.0).map_or(Value::Null, Value::String)
            }
            _ => Value::Null,
        }
    }
}

/// Window `id` (`"5h"` or `"7d"`) of a persisted reading (an extra, a snapshot or a built view),
/// `None` when the reading carries no used percent or reset for it.
pub fn codex_window_reading(reading: &Value, id: &str) -> Option<CodexWindowReading> {
    let snapshot = snapshot_of(reading);
    let win = stored_windows_and_roles(reading, &snapshot)
        .into_iter()
        .find(|w| w.id == id)
        .filter(|w| w.used.is_some() || w.reset_after.is_some() || truthy(Some(&w.reset_at)))?;
    let own = codex_sample_time_ms(prop(Some(reading), &format!("codex_{id}_sampled_at")));
    Some(CodexWindowReading {
        used_percent: win.used,
        reset_at: win.reset_at,
        reset_after_seconds: win.reset_after,
        sampled_ms: own.or_else(|| codex_sample_time_ms(prop(Some(&snapshot), "updated_at"))),
    })
}

/// Compatibility overlay for callers that already supply a newer patch. The latest
/// windows use the shared snapshot timestamp, older windows keep their individual clocks.
pub fn merge_codex_extra(older: Option<&Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    let mut extra = codex_quota_record::merge_codex_reading(
        older,
        None,
        patch,
        None,
        None,
        u64::MAX,
        scheduler_proto::codex_quota::SampleOrder::Timestamp,
    )
    .extra;
    let newest = codex_sample_time_ms(extra.get("codex_usage_updated_at"));
    for field in QuotaField::WINDOWS {
        let key = format!("codex_{}_sampled_at", field.id());
        if codex_sample_time_ms(extra.get(&key)) == newest {
            extra.remove(&key);
        }
    }
    extra
}

/// `codexUnifiedForUsageProbe(viewOrExtra)` (codex-usage.mjs:238): the account-shaped `unified` the
/// usage-probe monitor's due check reads for a Codex slot (its quota lives on the slot file, not
/// in the accounts repo): the 5h / 7d reset boundaries plus the sample clock as `last_probe.at`.
pub fn codex_unified_for_usage_probe(view_or_extra: Js<'_>, now: f64) -> Value {
    let built;
    let view = match view_or_extra {
        Some(v @ Value::Object(m)) if matches!(m.get("windows"), Some(Value::Array(_))) => v,
        other => {
            built = build_codex_usage_view(other, now);
            &built
        }
    };
    let rows = match prop(Some(view), "windows") {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    };
    let sampled = path(Some(view), &["snapshot", "updated_at"])
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);
    let window = |id: &str| {
        rows.iter()
            .find(|w| to_js_string(prop(Some(w), "id")) == id)
            .and_then(|w| prop(Some(w), "reset_at"))
            .filter(|r| truthy(Some(r)))
            .map_or(Value::Null, |r| json!({ "reset": r }))
    };
    json!({
        "headers": { "sampled_at": sampled, "5h": window("5h"), "7d": window("7d") },
        "last_probe": if truthy(Some(&sampled)) { json!({ "at": sampled }) } else { Value::Null },
    })
}

// ------------------------------------------------------------------ codex-runtime-store.mjs

/// `toIso(ms)` (codex-runtime-store.mjs:65).
fn to_iso(ms: Js<'_>) -> Value {
    let x = to_number(ms);
    if !x.is_finite() || x <= 0.0 {
        return Value::Null;
    }
    iso_millis(x.min(8.64e15)).map_or(Value::Null, Value::String)
}

fn set_refresh_error(
    next: &mut Map<String, Value>,
    next_codex: &mut Map<String, Value>,
    err: &Value,
    at: Js<'_>,
) {
    js_set(next, "refresh_error", err.clone());
    js_set(next_codex, "refresh_error", err.clone());
    let at = truthy_or_null(crate::js::or(at, next_codex.get("refresh_error_at")));
    js_set(next_codex, "refresh_error_at", at);
}

/// A locked writer must see exactly the same legacy windows as the reader. Project only
/// the window columns so account metadata, credits and cooldowns retain their own rules.
pub fn materialize_runtime_windows(
    extra: Value,
    used: [Option<f64>; 2],
    resets: [Option<&str>; 2],
    usage_updated_at: Option<&str>,
    updated_at: &str,
) -> Value {
    if used.iter().all(Option::is_none) && resets.iter().all(Option::is_none) {
        return extra;
    }
    let mut row = json!({
        "used_5h_pct": used[0], "used_7d_pct": used[1],
        "reset_5h_at": resets[0], "reset_7d_at": resets[1],
        "usage_updated_at": usage_updated_at, "updated_at": updated_at,
    });
    row["extra"] = extra;
    Value::Object(backfill_codex_runtime_extra(&row, None))
}

/// Assign 5h and 7d together. `None` leaves a window in its normalized fields
/// when a custom window occupies the other role.
fn runtime_window_roles(
    extra: &Map<String, Value>,
    present: [bool; 2],
) -> [Option<&'static str>; 2] {
    // Node projects the same observation into both role and normalized keys.
    // Only actual roles participate in implicit-minute inference and deduplication.
    let raw = Value::Object(
        extra
            .iter()
            .filter_map(|(key, value)| {
                let key = key.strip_prefix("codex_")?;
                (key.starts_with("primary_") || key.starts_with("secondary_"))
                    .then(|| (key.to_owned(), value.clone()))
            })
            .collect(),
    );
    let windows = extract_codex_windows(&raw);
    let preferred = ["secondary", "primary"];
    let minutes = |role: &str| int_of(raw.get(format!("{role}_window_minutes")));
    let mut owners = QuotaField::WINDOWS.map(|field| {
        windows
            .iter()
            .find(|w| w.id == field.id())
            .and_then(|w| w.role)
            .or_else(|| {
                preferred.into_iter().find(|role| {
                    minutes(role).is_some_and(|m| Some(m as i64) == field.window_minutes())
                })
            })
    });
    // Minutes alone reserve a role, including custom durations. Give each
    // remaining role to its usual window first, then to the unassigned sibling.
    for (index, role) in preferred.into_iter().enumerate() {
        if minutes(role).is_some() || owners.contains(&Some(role)) {
            continue;
        }
        if let Some(target) = [index, 1 - index]
            .into_iter()
            .find(|&i| present[i] && owners[i].is_none())
        {
            owners[target] = Some(role);
        }
    }
    owners
}

/// Backfill top-level `codex_slot_runtime` SQL columns (`reset_7d_at`, `used_7d_pct`, `reset_5h_at`,
/// `used_5h_pct`, `limited_until_ms`, `usage_updated_at`) into an `extra` map even when `extra_json`
/// already contains explicit `null` `codex_primary_*`/`codex_secondary_*` keys or only one window
/// (e.g. a 5h passive header without 7d).
pub fn backfill_codex_runtime_extra(
    rt: &Value,
    fallback_extra: Option<&Value>,
) -> Map<String, Value> {
    let r = Some(rt);
    let rt_extra = prop(r, "extra");
    let has_sql_window_fields = !is_nullish(prop(r, "reset_7d_at"))
        || !is_nullish(prop(r, "reset_5h_at"))
        || !is_nullish(prop(r, "used_7d_pct"))
        || !is_nullish(prop(r, "used_5h_pct"));
    let has_authoritative_usage = !is_nullish(prop(r, "usage_updated_at"))
        || (truthy(rt_extra) && !js_spread(rt_extra).is_empty())
        || has_sql_window_fields;
    let mut merged_extra = if has_authoritative_usage {
        js_spread(rt_extra.filter(|x| truthy(Some(x))))
    } else {
        js_spread(fallback_extra.filter(|x| truthy(Some(x))))
    };

    // A custom role can hide a standard window whose normalized copy still owns
    // its original clock. Its SQL projection is not a new observation.
    let stored = Value::Object(merged_extra.clone());
    let fields = codex_quota_record::codex_reading_fields(Some(&stored), None);
    let present = QuotaField::WINDOWS.map(|field| {
        let id = field.id();
        fields.get(field).is_some()
            || !is_nullish(rt.get(format!("used_{id}_pct")))
            || !is_nullish(rt.get(format!("reset_{id}_at")))
    });
    let [five_role, week_role] = runtime_window_roles(&merged_extra, present);
    // Resolve against the original reset/window clock before introducing the
    // SQL clock. A relative offset alone cannot supersede an absolute column.
    let has_boundary = |reset| match fields.get(reset).map(|field| &field.value) {
        Some(FieldValue::Cleared5h) => true,
        Some(FieldValue::Window(w)) => !w.absolute_reset().is_null(),
        _ => false,
    };
    #[allow(clippy::too_many_arguments)]
    let backfill_window = |extra: &mut Map<String, Value>,
                           target_role: Option<&str>,
                           target_mins: f64,
                           legacy_prefix: &str,
                           sql_reset: Js<'_>,
                           sql_used: Js<'_>,
                           has_reset: bool,
                           has_used: bool|
     -> bool {
        let need_reset = !is_nullish(sql_reset) && !has_reset;
        let need_used = !is_nullish(sql_used) && !has_used;
        if !need_reset && !need_used {
            return false;
        }
        // Only the fields recovered from 013 inherit the column clock. In particular,
        // adding a percentage must not move a previously recorded reset to that time.
        if let Some(at) = codex_sample_time_ms(prop(r, "usage_updated_at"))
            .or_else(|| codex_sample_time_ms(prop(r, "updated_at")))
        {
            let used_key = format!("{legacy_prefix}_sampled_at");
            let reset_key = format!("{legacy_prefix}_reset_sampled_at");
            if need_reset {
                extra.insert(reset_key, json!(at));
            } else if has_reset
                && !extra.contains_key(&reset_key)
                && let Some(previous) = codex_sample_time_ms(extra.get(&used_key))
                    .or_else(|| codex_sample_time_ms(extra.get("codex_usage_updated_at")))
                    .or_else(|| codex_sample_time_ms(extra.get("updated_at")))
            {
                extra.insert(reset_key, json!(previous));
            }
            if need_used {
                extra.insert(used_key, json!(at));
            }
        }
        let mut changed = false;
        if let Some(role) = target_role {
            let mins_key = format!("codex_{role}_window_minutes");
            if int_of(extra.get(&mins_key)).is_none() {
                js_set(extra, &mins_key, n(target_mins));
            }
            if need_reset {
                if let Some(v) = sql_reset {
                    js_set(extra, &format!("codex_{role}_reset_at"), v.clone());
                    changed = true;
                }
            }
            if need_used {
                if let Some(v) = sql_used {
                    js_set(extra, &format!("codex_{role}_used_percent"), v.clone());
                    changed = true;
                }
            }
        }
        if need_reset && !truthy(extra.get(&format!("{legacy_prefix}_reset_at"))) {
            if let Some(v) = sql_reset {
                js_set(extra, &format!("{legacy_prefix}_reset_at"), v.clone());
                changed = true;
            }
        }
        if need_used && is_nullish(extra.get(&format!("{legacy_prefix}_used_percent"))) {
            if let Some(v) = sql_used {
                js_set(extra, &format!("{legacy_prefix}_used_percent"), v.clone());
                changed = true;
            }
        }
        changed
    };

    let mut backfilled = false;
    if backfill_window(
        &mut merged_extra,
        week_role,
        10080.0,
        "codex_7d",
        prop(r, "reset_7d_at"),
        prop(r, "used_7d_pct"),
        has_boundary(QuotaField::Reset7d),
        fields.get(QuotaField::Window7d).is_some(),
    ) {
        backfilled = true;
    }
    if backfill_window(
        &mut merged_extra,
        five_role,
        300.0,
        "codex_5h",
        prop(r, "reset_5h_at"),
        prop(r, "used_5h_pct"),
        has_boundary(QuotaField::Reset5h),
        fields.get(QuotaField::Window5h).is_some(),
    ) {
        backfilled = true;
    }
    if backfilled
        && !truthy(merged_extra.get("codex_usage_updated_at"))
        && !truthy(merged_extra.get("updated_at"))
    {
        if let Some(ts) = crate::js::or(prop(r, "usage_updated_at"), prop(r, "updated_at"))
            .filter(|v| truthy(Some(v)))
        {
            js_set(&mut merged_extra, "codex_usage_updated_at", ts.clone());
        }
    }
    if !is_nullish(prop(r, "limited_until_ms")) && !truthy(merged_extra.get("codex_limited_until"))
    {
        js_set(
            &mut merged_extra,
            "codex_limited_until",
            to_iso(prop(r, "limited_until_ms")),
        );
    }
    merged_extra
}

pub(crate) fn runtime_grant_matches(vm: &Value, row: &Value) -> bool {
    match row.pointer("/extra/codex_grant_version") {
        Some(version) => version
            .as_u64()
            .is_some_and(|v| Some(v) == grant_version(vm)),
        None => {
            grant_version(vm).is_none()
                || scheduler_proto::codex_quota::legacy_quota_owned(
                    &row["extra"],
                    chatgpt_account_key(row.get("chatgpt_account_id")).as_deref(),
                    codex_chatgpt_account_session_key(vm).as_deref(),
                )
        }
    }
}

/// `mergeCodexRuntimeIntoVm(vm, rt)` (pool/codex-runtime-store.mjs:129): the pure overlay of the
/// live `codex_slot_runtime` record (see [`build_codex_node`] for its shape) onto a raw record or a
/// `summarizeVm()` summary. `now` is the clock `buildCodexUsageView` reads (`Date.now()` in Node).
pub fn merge_codex_runtime_into_vm(vm: &Value, rt: Option<&Value>, now: f64) -> Value {
    let rt = rt.filter(|r| runtime_grant_matches(vm, r));
    if !truthy(Some(vm)) || !is_codex_vm(vm) {
        return vm.clone();
    }
    let owner = codex_chatgpt_account_session_key(vm);
    let disk_extra = vm.pointer("/codex/extra").or_else(|| vm.get("codex_extra"));
    let disk_key = disk_extra
        .and_then(|e| e.get(codex_quota_record::ACCOUNT_KEY))
        .and_then(Value::as_str);
    let mut filtered;
    let vm = if owner.is_some() && disk_key != owner.as_deref() {
        filtered = vm.clone();
        if let Some(block) = filtered.get_mut("codex").and_then(Value::as_object_mut) {
            for key in [
                "extra",
                "usage",
                "credits",
                "reset_credits",
                "window_history",
            ] {
                block.remove(key);
            }
        }
        if let Some(summary) = filtered.as_object_mut() {
            for key in [
                "codex_extra",
                "codex_usage",
                "codex_credits",
                "reset_credits",
                "utilization_5h",
                "utilization_7d",
                "reset_5h",
                "reset_7d",
            ] {
                summary.remove(key);
            }
        }
        &filtered
    } else {
        vm
    };
    let Some(rt) = rt.filter(|r| truthy(Some(r))) else {
        return vm.clone();
    };
    // Rows written before the switch fix may contain B's marked quota alongside A's
    // identity. Keep the individually attributed quota, never A's metadata or limits.
    let r = Some(rt).filter(|row| {
        codex_quota_record::runtime_metadata_matches(
            owner.as_deref(),
            row.get("extra"),
            row.get("chatgpt_account_id").and_then(Value::as_str),
        )
    });
    let row_owner = chatgpt_account_key(prop(r, "chatgpt_account_id"));
    let projected_owner = owner.as_deref().or(row_owner.as_deref()).or_else(|| {
        prop(r, "extra")?
            .get(codex_quota_record::ACCOUNT_KEY)?
            .as_str()
    });
    let own_error =
        codex_quota_record::refresh_error_owned(projected_owner, rt.get("extra"), r.is_some())
            .then(|| prop(Some(rt), "refresh_error").filter(|x| truthy(Some(x))))
            .flatten()
            .map(|err| (err, prop(Some(rt), "refresh_error_at")));
    if r.is_none()
        && rt
            .pointer("/extra/codex_quota_account")
            .and_then(Value::as_str)
            != owner.as_deref()
    {
        // No quota or metadata of this account, but its own refresh error still shows.
        let Some((err, at)) = own_error else {
            return vm.clone();
        };
        let mut next = js_spread(Some(vm));
        let mut next_codex = js_spread(prop(Some(vm), "codex"));
        set_refresh_error(&mut next, &mut next_codex, err, at);
        js_set(&mut next, "codex", Value::Object(next_codex));
        return Value::Object(next);
    }
    let v = Some(vm);
    let picked = newest_codex_reading(vm, Some(rt), now as u64);
    let mut merged_extra = Map::new();
    for source in [
        path(v, &["codex", "extra"]).or_else(|| prop(v, "codex_extra")),
        prop(r, "extra"),
    ]
    .into_iter()
    .flatten()
    {
        if source
            .get(codex_quota_record::ACCOUNT_KEY)
            .and_then(Value::as_str)
            .is_some_and(|key| Some(key) != picked.account.as_deref())
        {
            continue;
        }
        merged_extra.extend(
            js_spread(Some(source))
                .into_iter()
                .filter(|(k, _)| !codex_quota_record::is_window_key(k)),
        );
    }
    if let Some(account) = &picked.account {
        merged_extra.insert(codex_quota_record::ACCOUNT_KEY.into(), json!(account));
    }
    codex_quota_record::write_windows(&mut merged_extra, &picked, [false; 5], false);
    if !is_nullish(prop(r, "limited_until_ms")) && !truthy(merged_extra.get("codex_limited_until"))
    {
        js_set(
            &mut merged_extra,
            "codex_limited_until",
            to_iso(prop(r, "limited_until_ms")),
        );
    }
    let merged_extra_has_keys = !merged_extra.is_empty();
    let merged_extra = Value::Object(merged_extra);
    let usage = if merged_extra_has_keys {
        build_codex_usage_view(Some(&extra_to_codex_snapshot(Some(&merged_extra))), now)
    } else {
        let src = crate::js::or(path(v, &["codex", "usage"]), prop(v, "codex_usage"))
            .filter(|x| truthy(Some(x)));
        build_codex_usage_view(src, now)
    };
    let empty = json!({});
    let quota = prop(Some(&usage), "quota")
        .filter(|q| truthy(Some(q)))
        .unwrap_or(&empty)
        .clone();

    let codex_src = prop(v, "codex");
    let mut next_codex = if truthy(codex_src) && object_like(codex_src) {
        js_spread(codex_src)
    } else {
        Map::new()
    };
    js_set(&mut next_codex, "extra", merged_extra);
    js_set(&mut next_codex, "usage", usage.clone());
    for (rt_key, codex_key) in [
        ("email", "email"),
        ("plan_type", "plan_type"),
        ("chatgpt_plan_type", "chatgpt_plan_type"),
        (
            "subscription_active_until",
            "chatgpt_subscription_active_until",
        ),
    ] {
        if let Some(x) = prop(r, rt_key).filter(|x| truthy(Some(x))) {
            js_set(&mut next_codex, codex_key, x.clone());
        }
    }
    if codex_chatgpt_account_session_key(vm).is_none()
        && let Some(id) = prop(r, "chatgpt_account_id").filter(|x| truthy(Some(x)))
    {
        js_set(&mut next_codex, "chatgpt_account_id", id.clone());
    }
    match picked.get(QuotaField::Credits).map(|s| &s.value) {
        Some(FieldValue::Credits(c)) => js_set(&mut next_codex, "credits", c.clone()),
        _ => js_delete(&mut next_codex, "credits"),
    }
    for k in ["reset_credits", "window_history"] {
        if let Some(x) = prop(r, k).filter(|x| truthy(Some(x))) {
            js_set(&mut next_codex, k, x.clone());
        }
    }

    // `{ ...vm, codex: nextCodex }`: `codex` keeps its place (filled in at the end, once
    // `nextCodex` is final — Node mutates the same object afterwards).
    let mut next = js_spread(v);
    js_set(&mut next, "codex", Value::Null);

    if let Some((err, at)) = own_error {
        set_refresh_error(&mut next, &mut next_codex, err, at);
    } else if r.is_some() {
        js_delete(&mut next, "refresh_error");
        js_delete(&mut next_codex, "refresh_error");
        js_delete(&mut next_codex, "refresh_error_at");
    }

    let t_until = prop(r, "temp_unschedulable_until_ms").filter(|x| !x.is_null());
    let t_reason = prop(r, "temp_unschedulable_reason").filter(|x| truthy(Some(x)));
    let apply_temp = |m: &mut Map<String, Value>| {
        if t_until.is_some() || t_reason.is_some() {
            match t_until {
                Some(u) => js_set(m, "temp_unschedulable_until", u.clone()),
                None => js_delete(m, "temp_unschedulable_until"),
            }
            match t_reason {
                Some(x) => js_set(m, "temp_unschedulable_reason", x.clone()),
                None => js_delete(m, "temp_unschedulable_reason"),
            }
        } else if r.is_some() {
            js_delete(m, "temp_unschedulable_until");
            js_delete(m, "temp_unschedulable_reason");
        }
    };
    apply_temp(&mut next);
    let claude = next.get("claude");
    if truthy(claude) && object_like(claude) {
        let mut next_claude = js_spread(claude);
        apply_temp(&mut next_claude);
        js_set(&mut next, "claude", Value::Object(next_claude));
    }

    // Summary-shaped fields when called on `listVms()` / `summarizeVm()` outputs.
    let summary_shaped = matches!(vm, Value::Object(m) if m.contains_key("codex_usage") || m.contains_key("utilization_5h"));
    if summary_shaped {
        let q = Some(&quota);
        js_set(&mut next, "codex_usage", usage.clone());
        for (dst, src) in [
            ("utilization_5h", "utilization_5h"),
            ("utilization_7d", "utilization_7d"),
            ("reset_5h", "reset_5h"),
            ("reset_7d", "reset_7d"),
            ("status_5h", "status_5h"),
            ("status_7d", "status_7d"),
        ] {
            js_set(&mut next, dst, or_null(prop(q, src)));
        }
        for (dst, src) in [
            ("codex_credits", "credits"),
            ("reset_credits", "reset_credits"),
            ("plan_type", "plan_type"),
            ("chatgpt_plan_type", "chatgpt_plan_type"),
            (
                "chatgpt_subscription_active_until",
                "chatgpt_subscription_active_until",
            ),
        ] {
            let val = truthy_or_null(next_codex.get(src));
            js_set(&mut next, dst, val);
        }
        if let Some(e) = prop(r, "email").filter(|x| truthy(Some(x))) {
            if !truthy(next.get("email")) {
                js_set(&mut next, "email", e.clone());
            }
        }
        if let Some(a) = prop(r, "chatgpt_account_id").filter(|x| truthy(Some(x))) {
            if !truthy(next.get("org_uuid")) {
                js_set(&mut next, "org_uuid", a.clone());
            }
        }
        if let Some(at) =
            path(Some(&usage), &["snapshot", "updated_at"]).filter(|x| truthy(Some(x)))
        {
            js_set(&mut next, "refreshed_at", at.clone());
        }
    }

    js_set(&mut next, "codex", Value::Object(next_codex));
    Value::Object(next)
}

// ---------------------------------------------------------------------- codex-slot-pool.mjs

/// `windowMinutesOf(win)` (codex-slot-pool.mjs:37).
fn window_minutes_of(win: Js<'_>) -> Value {
    if let Some(m) = prop(win, "window_minutes").filter(|m| !m.is_null()) {
        return m.clone();
    }
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)^(\d+)([mhd])$").unwrap_or_else(|e| panic!("window id regex: {e}"))
    });
    let id_raw = prop(win, "id");
    let id = if truthy(id_raw) {
        js_trim(&to_js_string(id_raw)).to_owned()
    } else {
        String::new()
    };
    let Some(c) = RE.captures(&id) else {
        return Value::Null;
    };
    let amount = to_number(Some(&Value::String(
        c.get(1).map_or("", |m| m.as_str()).to_owned(),
    )));
    if !amount.is_finite() || amount <= 0.0 {
        return Value::Null;
    }
    match c.get(2).map_or("", |m| m.as_str()).to_lowercase().as_str() {
        "m" => n(amount),
        "h" => n(amount * 60.0),
        _ => n(amount * 1440.0),
    }
}

/// `extraFromSummary(vm)` (codex-slot-pool.mjs:49).
fn extra_from_summary(vm: &Value) -> Value {
    let v = Some(vm);
    let ce = path(v, &["codex", "extra"]);
    if truthy(ce) && object_like(ce) {
        return ce.cloned().unwrap_or(Value::Null);
    }
    let cx = prop(v, "codex_extra");
    if truthy(cx) && object_like(cx) {
        return cx.cloned().unwrap_or(Value::Null);
    }
    let limited = truthy_or_null(prop(v, "codex_limited_until"));
    let usage = prop(v, "codex_usage");
    let snap = prop(usage, "snapshot");
    if let Some(Value::Object(sm)) = snap {
        if sm.contains_key("primary_used_percent") {
            let mut out = Map::new();
            for (dst, src) in [
                ("codex_primary_used_percent", "primary_used_percent"),
                (
                    "codex_primary_reset_after_seconds",
                    "primary_reset_after_seconds",
                ),
                ("codex_primary_window_minutes", "primary_window_minutes"),
                ("codex_primary_reset_at", "primary_reset_at"),
                ("codex_secondary_used_percent", "secondary_used_percent"),
                (
                    "codex_secondary_reset_after_seconds",
                    "secondary_reset_after_seconds",
                ),
                ("codex_secondary_window_minutes", "secondary_window_minutes"),
                ("codex_secondary_reset_at", "secondary_reset_at"),
            ] {
                // `snap.x` of an absent key is `undefined`: `ownDefined` reads it as absent.
                if let Some(x) = sm.get(src) {
                    out.insert(dst.into(), x.clone());
                }
            }
            out.insert("codex_limited_until".into(), limited);
            return Value::Object(out);
        }
    }
    let empty: Vec<Value> = Vec::new();
    let windows = match prop(usage, "windows") {
        Some(Value::Array(w)) => w,
        _ => &empty,
    };
    let is_custom = |w: &Value| {
        let id = prop(Some(w), "id");
        truthy(id)
            && id.and_then(Value::as_str) != Some("5h")
            && id.and_then(Value::as_str) != Some("7d")
    };
    if windows.iter().any(is_custom) {
        let first = windows.first().filter(|w| truthy(Some(w)));
        let second = windows.get(1).filter(|w| truthy(Some(w)));
        return json!({
            "codex_primary_used_percent": or_null(prop(first, "used_percent")),
            "codex_primary_reset_at": or_null(prop(first, "reset_at")),
            "codex_primary_reset_after_seconds": or_null(prop(first, "reset_after_seconds")),
            "codex_primary_window_minutes": window_minutes_of(first),
            "codex_secondary_used_percent": or_null(prop(second, "used_percent")),
            "codex_secondary_reset_at": or_null(prop(second, "reset_at")),
            "codex_secondary_reset_after_seconds": or_null(prop(second, "reset_after_seconds")),
            "codex_secondary_window_minutes": window_minutes_of(second),
            "codex_limited_until": limited,
        });
    }
    let find = |id: &str| {
        windows
            .iter()
            .find(|w| prop(Some(w), "id").and_then(Value::as_str) == Some(id))
    };
    let w5 = find("5h");
    let w7 = find("7d");
    let limits = prop(usage, "limits").filter(|l| truthy(Some(l)));
    json!({
        "codex_5h_used_percent": or_null(coalesce(&[prop(w5, "used_percent"), prop(limits, "used_5h_percent")])),
        "codex_7d_used_percent": or_null(coalesce(&[prop(w7, "used_percent"), prop(limits, "used_7d_percent")])),
        "codex_5h_reset_at": or_null(coalesce(&[prop(w5, "reset_at"), prop(limits, "reset_5h_at"), prop(v, "reset_5h")])),
        "codex_7d_reset_at": or_null(coalesce(&[prop(w7, "reset_at"), prop(limits, "reset_7d_at"), prop(v, "reset_7d")])),
        "codex_5h_window_minutes": or_null(coalesce(&[prop(w5, "window_minutes"), prop(limits, "window_5h_minutes")])),
        "codex_7d_window_minutes": or_null(coalesce(&[prop(w7, "window_minutes"), prop(limits, "window_7d_minutes")])),
        "codex_limited_until": limited,
    })
}

/// `quotaReset7dAt(vm)` (codex-slot-pool.mjs:102): prefers the first valid future (`> now`)
/// candidate across normalized limits, summary fields, and usage views (accepting ISO strings and
/// numeric epoch timestamps) so a stale expired `vm.reset_7d` cannot shadow a fresher `codex_usage`.
fn quota_reset_7d_at(vm: &Value, now: f64) -> Option<f64> {
    let v = Some(vm);
    let limits = normalize_codex_limits(&extra_to_codex_snapshot(Some(&extra_from_summary(vm))));
    let candidates = [
        prop(Some(&limits), "reset_7d_at"),
        prop(v, "reset_7d"),
        path(v, &["codex_usage", "limits", "reset_7d_at"]),
        path(v, &["codex_usage", "quota", "reset_7d"]),
        path(v, &["codex", "usage", "limits", "reset_7d_at"]),
        path(v, &["codex", "usage", "quota", "reset_7d"]),
    ];
    let mut fallback: Option<f64> = None;
    for cand in candidates {
        if is_nullish(cand) {
            continue;
        }
        let ms = parse_reset_ms(cand);
        if ms.is_finite() && ms > 0.0 {
            if ms > now {
                return Some(ms);
            }
            if fallback.is_none() {
                fallback = Some(ms);
            }
        }
    }
    fallback
}

/// Same boundary as the monitor's `needs_recovery`. A probe result alone is inconclusive.
pub fn needs_recovery(state: &Value) -> bool {
    state["status"] == "degraded" || state["restricted"] == true
}

/// Codex always follows the weekly clock unless the plugin verdict fixes it at one.
pub fn codex_schedule_level(
    vm: &Value,
    now: f64,
    _reset_priority: bool,
    live_reset_at: Option<f64>,
) -> (f64, bool) {
    if vm.get("openai_degradation").is_some_and(needs_recovery) {
        return (1.0, false);
    }
    let reset = live_reset_at.or_else(|| quota_reset_7d_at(vm, now));
    (
        automatic_schedule_level(Some(&opt_num(reset)), now, true),
        true,
    )
}

// ------------------------------------------------------------------ scheduler-runtime.mjs

/// `normalizeQuotaRatioToPct(val)` (scheduler-runtime.mjs:707).
fn ratio_to_pct(v: Js<'_>) -> Option<f64> {
    if is_nullish(v) || v.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(v);
    if !x.is_finite() || x < 0.0 {
        return None;
    }
    let pct = if x <= 1.5 { x * 100.0 } else { x };
    Some((math_round(pct * 10.0) / 10.0).clamp(0.0, 100.0))
}

/// `normalizeQuotaPercentField(val)` (scheduler-runtime.mjs:716).
fn percent_field(v: Js<'_>) -> Option<f64> {
    if is_nullish(v) || v.and_then(Value::as_str) == Some("") {
        return None;
    }
    let x = to_number(v);
    if !x.is_finite() || x < 0.0 {
        return None;
    }
    Some((math_round(x * 10.0) / 10.0).clamp(0.0, 100.0))
}

/// `parseResetMs(a ?? b ?? …)` → `Math.floor` when finite and `> 0`.
fn reset_ms(chain: &[Js<'_>]) -> Option<f64> {
    let raw = parse_reset_ms(coalesce(chain));
    (raw.is_finite() && raw > 0.0).then(|| raw.floor())
}

/// The Codex branch of `extractQuotaDetailsForVm(vm, acct, now)` (scheduler-runtime.mjs:748-780).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CodexQuota {
    pub u5: Option<f64>,
    pub u7: Option<f64>,
    pub reset_5h_ms: Option<f64>,
    pub reset_7d_ms: Option<f64>,
}

/// The Codex branch of `extractQuotaDetailsForVm` (`uFable7d` is always `null` for Codex).
pub fn codex_quota_details(vm: &Value, acct: Option<&Value>) -> CodexQuota {
    let v = Some(vm);
    let unified = crate::js::or(
        prop(acct, "unified").filter(|u| truthy(Some(u))),
        prop(v, "unified").filter(|u| truthy(Some(u))),
    );
    let mut u5 = ratio_to_pct(path(unified, &["5h", "utilization"]));
    let mut u7 = ratio_to_pct(path(unified, &["7d", "utilization"]));
    if u5.is_none() {
        u5 = ratio_to_pct(prop(v, "utilization_5h"));
    }
    if u7.is_none() {
        u7 = ratio_to_pct(prop(v, "utilization_7d"));
    }
    let snap = [
        path(v, &["codex_usage", "snapshot"]),
        path(v, &["codex", "extra"]),
        prop(v, "codex_extra"),
    ]
    .into_iter()
    .find(|x| truthy(*x))
    .flatten();
    if (u5.is_none() || u7.is_none()) && object_like(snap) {
        if u5.is_none() {
            u5 = percent_field(coalesce(&[
                prop(snap, "codex_5h_used_percent"),
                prop(snap, "primary_used_percent"),
            ]));
        }
        if u7.is_none() {
            u7 = percent_field(coalesce(&[
                prop(snap, "codex_7d_used_percent"),
                prop(snap, "secondary_used_percent"),
            ]));
        }
    }
    let reset_5h_ms = reset_ms(&[
        path(unified, &["5h", "resets_at"]),
        path(unified, &["5h", "reset"]),
        prop(v, "reset_5h"),
        prop(snap, "codex_5h_reset_at"),
        prop(snap, "primary_reset_at"),
    ]);
    let reset_7d_ms = reset_ms(&[
        path(unified, &["7d", "resets_at"]),
        path(unified, &["7d", "reset"]),
        prop(v, "reset_7d"),
        prop(snap, "codex_7d_reset_at"),
        prop(snap, "secondary_reset_at"),
    ]);
    CodexQuota {
        u5,
        u7,
        reset_5h_ms,
        reset_7d_ms,
    }
}

/// The first plan the VM record names. A fresh login only carries `codex.chatgpt_plan_type`
/// until its first usage refresh.
pub fn codex_plan_tier(vm: &Value) -> Value {
    let v = Some(vm);
    [
        path(v, &["codex", "plan_type"]),
        path(v, &["codex", "chatgpt_plan_type"]),
        prop(v, "plan_type"),
        prop(v, "chatgpt_plan_type"),
        prop(v, "account_tier"),
    ]
    .into_iter()
    .find(|x| truthy(*x))
    .flatten()
    .cloned()
    .unwrap_or(Value::Null)
}

/// Matches `CODEX_CREDITS_TTL_MS` (`legacy/node/src/lib/protocol/codex-usage.mjs:112`).
pub const CODEX_CREDITS_TTL_MS: f64 = 10.0 * 60_000.0;

#[derive(Clone, Debug, PartialEq)]
pub struct CodexCreditsStatus {
    pub has_spendable_credits: bool,
    pub expires_at_ms: Option<u64>,
    pub balance: Option<String>,
    /// When the reading was fetched (`fetched_at`), `None` when it carries no parseable time.
    pub fetched_at_ms: Option<u64>,
}

fn credit_flag(v: Js<'_>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        Value::Number(x) => match x.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn credit_balance_str(v: Js<'_>) -> Option<String> {
    match v? {
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(x) => x
            .as_f64()
            .filter(|f| f.is_finite())
            .map(|f| to_js_string(Some(&n(f)))),
        _ => None,
    }
}

/// Extract spendable Codex credits status from `vm.codex.credits` or `vm.codex_credits`,
/// mirroring `hasSpendableCodexCredits(vm, now)` (`codex-usage.mjs:164-169`).
pub fn extract_codex_credits_status(vm: &Value, now: f64) -> Option<CodexCreditsStatus> {
    let v = Some(vm);
    let credits = crate::js::or(path(v, &["codex", "credits"]), prop(v, "codex_credits"))
        .filter(|c| object_like(Some(*c)))?;
    let has_credits = credit_flag(coalesce(&[
        prop(Some(credits), "has_credits"),
        prop(Some(credits), "hasCredits"),
    ]))
    .unwrap_or(false);
    let unlimited = credit_flag(prop(Some(credits), "unlimited")).unwrap_or(false);
    let balance = credit_balance_str(prop(Some(credits), "balance"));
    let fetched_at_ms = prop(Some(credits), "fetched_at")
        .and_then(scheduler_proto::codex_quota::parse_sample_time)
        .map(|ms| ms as f64);
    let (has_spendable_credits, expires_at_ms) = match fetched_at_ms {
        Some(fetched) => {
            let exp = (fetched + CODEX_CREDITS_TTL_MS).floor().max(0.0) as u64;
            let fresh = now - fetched <= CODEX_CREDITS_TTL_MS;
            let spendable = fresh && (unlimited || has_credits);
            (spendable, spendable.then_some(exp))
        }
        None => (false, None),
    };
    Some(CodexCreditsStatus {
        has_spendable_credits,
        expires_at_ms,
        balance,
        fetched_at_ms: fetched_at_ms.filter(|ms| *ms > 0.0).map(|ms| ms as u64),
    })
}

/// `vmOwnerId(vm) || PLATFORM_OWNER_SENTINEL` (admin/resource-owner.mjs:90).
fn owner_of(vm: &Value) -> String {
    let raw = prop(Some(vm), "owner_user_id");
    let s = if truthy(raw) {
        js_trim(&to_js_string(raw)).to_owned()
    } else {
        String::new()
    };
    if s.is_empty() {
        crate::PLATFORM_OWNER_SENTINEL.to_owned()
    } else {
        s
    }
}

/// Zero capacity means unlimited. Zero target, including an explicit account override,
/// means no proactive connections. Never use overflow or cancellation headroom here.
pub struct AccountWarm {
    pub plan: u32,
    pub own: Option<u32>,
    pub target: u32,
    pub limit: u32,
    pub effective: u32,
    pub reasons: Vec<&'static str>,
}

fn warm_caps(routing: &Value) -> [(u32, &'static str); 3] {
    let legacy;
    let scheduler = if routing["vendors"].is_object() {
        &routing["vendors"]["openai"]["scheduler"]
    } else {
        legacy = vm2_core::routing::vendors::legacy_policy(routing, "openai");
        &legacy["scheduler"]
    };
    let cap = |v: &Value| v.as_f64().filter(|n| n.fract() == 0.).unwrap_or(0.) as u32;
    [
        (
            cap(&routing["codex"]["quota"]["max_sessions"]),
            "quota_sessions",
        ),
        (cap(&scheduler["max_primary_sessions"]), "pool_primary"),
        (
            cap(&scheduler["account_max_concurrency"]),
            "pool_concurrency",
        ),
    ]
}

fn positive_min(caps: &[(u32, &str)]) -> u32 {
    caps.iter()
        .map(|c| c.0)
        .filter(|n| *n > 0)
        .min()
        .unwrap_or(0)
}

pub fn warm_account_limit(routing: &Value) -> u32 {
    positive_min(&warm_caps(routing))
}

pub fn account_warm(
    routing: &Value,
    vm: &Value,
    limits: &vm2_core::routing::capacity::Capacity<'_>,
    http: bool,
) -> AccountWarm {
    let concurrency = limits.max_concurrency().as_f64().unwrap_or(0.);
    let (sessions, primary) = codex_session_limits(vm, concurrency);
    let local = [
        (concurrency as u32, "concurrency"),
        (sessions as u32, "sessions"),
        (primary.unwrap_or(0.) as u32, "primary"),
    ];
    let target_number = |v: &Value| {
        v.as_f64()
            .filter(|n| n.fract() == 0. && (0. ..=128.).contains(n))
            .map(|n| n as u32)
    };
    let plan = target_number(&limits.defaults["ws_warm_target"]).unwrap_or(0);
    let own = target_number(&vm["policy"]["wsWarmTarget"]);
    let requested = own.unwrap_or(plan);
    let target = if http { 0 } else { requested };
    let global = warm_caps(routing);
    let ws = &routing["codex"]["ws_limits"];
    let resource_limit = |key: &str| ws[key].as_u64().unwrap_or(0).min(u32::MAX as u64) as u32;
    let resource = [
        (resource_limit("idle_limit"), "idle_limit"),
        (
            if ["url", "host"].iter().any(|key| {
                vm["proxy"][*key]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty())
            }) {
                resource_limit("proxy_connections")
            } else {
                0
            },
            "proxy_connections",
        ),
    ];
    let caps = local.iter().chain(&global).chain(&resource);
    let effective = caps
        .clone()
        .filter(|c| c.0 > 0)
        .fold(target, |n, c| n.min(c.0));
    let reasons = if http && requested > 0 {
        vec!["http"]
    } else {
        caps.filter(|c| c.0 == effective && effective < target)
            .map(|c| c.1)
            .collect()
    };
    AccountWarm {
        plan,
        own,
        target,
        limit: positive_min(&local),
        effective,
        reasons,
    }
}

/// Resolve session seats and the optional primary override before applying pool defaults.
pub fn codex_session_limits(vm: &Value, max_conc: f64) -> (f64, Option<f64>) {
    let v = Some(vm);
    let policy = prop(v, "policy");
    // Codex: `(vm?.policy?.sessionsOverride ?? vm?.max_sessions_override) !== false`.
    let policy_sess_pinned = coalesce(&[
        prop(policy, "sessionsOverride"),
        prop(v, "max_sessions_override"),
    ]) != Some(&Value::Bool(false));
    let explicit_max_sessions = if policy_sess_pinned {
        coalesce(&[
            prop(policy, "session_slots"),
            prop(policy, "sessionSlots"),
            prop(policy, "max_sessions"),
            prop(policy, "maxSessions"),
            prop(v, "session_slots"),
            prop(v, "max_sessions"),
        ])
    } else {
        None
    };
    // The panel resolves inherited limits onto the VM summary. Zero is unlimited.
    let session_limit = explicit_max_sessions.or_else(|| prop(v, "max_sessions"));
    let max_sessions = if session_limit.and_then(Value::as_f64) == Some(0.0) {
        0.0
    } else {
        positive_int_or_null(session_limit)
            .unwrap_or(max_conc)
            .min(256.0)
    };
    let primary_ov_off = coalesce(&[
        prop(policy, "maxPrimarySessionsOverride"),
        prop(v, "max_primary_sessions_override"),
    ]) == Some(&Value::Bool(false));
    let max_primary = if primary_ov_off {
        None
    } else {
        optional_positive_int(coalesce(&[
            prop(policy, "max_primary_sessions"),
            prop(policy, "maxPrimarySessions"),
            prop(v, "max_primary_sessions"),
        ]))
    };
    (max_sessions, max_primary)
}

/// Extract lowercase domain part of an email address (after `@`).
pub fn extract_codex_email_domain(email: Option<&str>) -> Option<String> {
    let raw = email?.trim();
    let (_, domain) = raw.rsplit_once('@')?;
    let domain = domain.trim().to_ascii_lowercase();
    (!domain.is_empty()).then_some(domain)
}

fn is_mainstream_email_domain(domain: &str) -> bool {
    matches!(
        domain,
        "gmail.com"
            | "googlemail.com"
            | "outlook.com"
            | "hotmail.com"
            | "live.com"
            | "msn.com"
            | "icloud.com"
            | "me.com"
            | "mac.com"
            | "yahoo.com"
            | "yahoo.co.jp"
            | "proton.me"
            | "protonmail.com"
            | "qq.com"
            | "163.com"
            | "126.com"
            | "foxmail.com"
            | "sina.com"
            | "yeah.net"
            | "aol.com"
            | "zoho.com"
            | "gmx.com"
            | "yandex.com"
            | "mail.ru"
            | "fastmail.com"
    ) || domain.starts_with("outlook.")
        || domain.starts_with("hotmail.")
        || domain.starts_with("yahoo.")
        || domain.starts_with("live.")
}

/// Compute Codex prior trust parameter `(codex_trust_theta, codex_plan_kappa)` from slot
/// attributes.
///
/// Hard invariant (C0): differences in proxy ISP, email domain cluster, or plan tier NEVER
/// reject or disable a slot; they are strictly mapped into `(theta, kappa)` where
/// `theta in (0, 1]` and `kappa > 0`.
pub fn compute_codex_trust_prior(
    geo_isp: Option<&str>,
    email: Option<&str>,
    domain_cluster_size: usize,
    plan_type: Option<&str>,
) -> (f64, f64) {
    let is_gcp = geo_isp
        .map(|s| s.to_ascii_lowercase().contains("google"))
        .unwrap_or(false);

    let domain_theta = match extract_codex_email_domain(email) {
        Some(ref domain) if !is_mainstream_email_domain(domain) => {
            if domain_cluster_size >= 5 {
                0.06
            } else {
                0.22
            }
        }
        _ => 1.0,
    };

    let theta = if is_gcp {
        0.08_f64.min(domain_theta)
    } else {
        domain_theta
    };

    let plan_lower = plan_type.unwrap_or("").trim().to_ascii_lowercase();
    let kappa =
        if plan_lower == "promax" || plan_lower == "pro_max" || plan_lower.contains("promax") {
            1.6
        } else if plan_lower == "prolite"
            || plan_lower == "pro_lite"
            || plan_lower == "self_serve_business_prolite"
            || plan_lower.contains("prolite")
        {
            1.0
        } else if plan_lower == "pro" {
            1.25
        } else if plan_lower == "team" || plan_lower.contains("team") {
            0.9
        } else if plan_lower == "plus" {
            0.75
        } else {
            0.9
        };

    (theta, kappa)
}

/// Extract the best-available email string from a merged Codex VM record and optional account.
pub fn codex_vm_email(vm: &Value, acct: Option<&Value>) -> Option<String> {
    let v = Some(vm);
    [
        path(v, &["codex", "email"]),
        prop(v, "email"),
        prop(acct, "email"),
    ]
    .into_iter()
    .flatten()
    .find_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
    .map(str::to_owned)
}

fn codex_vm_geo_isp(vm: &Value) -> Option<String> {
    let v = Some(vm);
    [
        path(v, &["proxy", "geo_isp"]),
        path(v, &["proxy_geo", "isp"]),
        prop(v, "proxy_geo_isp"),
        prop(v, "geo_isp"),
    ]
    .into_iter()
    .flatten()
    .find_map(|x| x.as_str().map(str::trim).filter(|s| !s.is_empty()))
    .map(str::to_owned)
}

/// Map a probed proxy RTT (`proxies.latency_ms`) to the default Codex `sub_weight`
/// when a slot has no explicit manual `policy.weight` / `weight`.
pub fn codex_proxy_latency_default_weight(latency_ms: u32) -> f64 {
    match latency_ms {
        0 => 10.0,
        1..=60 => 60.0,
        61..=150 => 28.0,
        151..=250 => 10.0,
        251..=400 => 3.0,
        _ => 1.0,
    }
}

/// The loop body of `buildConfigSnapshot` for one Codex slot (scheduler-runtime.mjs:3243-3394,
/// `codex === true` branches): `vm = runtime ? mergeCodexRuntimeIntoVm(rawVm, runtime) : rawVm`,
/// then a `codex_vm` node (provider / protocol `openai`, `codexScheduleLevel`, plan tier from the
/// Codex identity, no health capabilities / v4 capacity / quota override / account session key)
/// and its member. `None` when `raw_vm` has no `id` or is not a Codex slot (`isCodexVm`).
///
/// - `i`: index in the full `listVms` list (Claude and Codex interleaved) = `member_order`.
/// - `acct`: `findAccountForVm(vm, acctLookup)` ([`crate::claude::find_account_for_vm`]; the merge
///   does not touch the keys it reads, so the raw slot gives the same answer).
/// - `live_reset_7d_ms`: `liveResetByKey.get("codex_vm:<id>")` (engine live
///   `quota_reset_7d_at_ms` when `> 0`), preferred over the persisted snapshot.
/// - `runtime`: Node's `#resolveCodexRuntime(vm.id, schedSnap)` (scheduler-runtime.mjs:2635): the
///   decoded `codex_slot_runtime` row (`decodeCodexRuntimeRow`, db/repos/codex-runtime-repo.mjs:184;
///   `listAllCodexRuntimeAsync` :258 = `SELECT … FROM codex_slot_runtime ORDER BY vm_id`, every
///   row decoded, keyed by `vm_id`; the L1 store and the scheduling snapshot copy are the same
///   decoded rows, the one with the larger `updated_at` string wins), `None` when there is no row.
///   A JSON object, these keys in this order (`str?` = string or `null`; strings are
///   `String(col).trim()` with `''` → `null`):
///
///   | key | type | PG column |
///   |---|---|---|
///   | `vm_id` | str | `vm_id` text (PK) |
///   | `chatgpt_account_id` | str? | `chatgpt_account_id` text |
///   | `email` | str? | `email` text |
///   | `plan_type` | str? | `plan_type` text |
///   | `chatgpt_plan_type` | str? | `chatgpt_plan_type` text |
///   | `subscription_active_until` | str? | `subscription_active_until` text |
///   | `extra` | object (never null; `{}` on null / invalid / non-object JSON) | `extra_json` text (JSON) |
///   | `credits` | object? | `credits_json` text (JSON; arrays / invalid → `null`) |
///   | `reset_credits` | object? | `reset_credits_json` text (JSON; same rule) |
///   | `window_history` | object? | `window_history_json` text (JSON; same rule, arrays → `null`) |
///   | `used_5h_pct` | number? (0..=100, 1 decimal) | `used_5h_pct` double precision |
///   | `used_7d_pct` | number? (0..=100, 1 decimal) | `used_7d_pct` double precision |
///   | `reset_5h_at` | str? | `reset_5h_at` text |
///   | `reset_7d_at` | str? | `reset_7d_at` text |
///   | `limited_until_ms` | integer? (`> 0`, floored; else `null`) | `limited_until_ms` bigint |
///   | `temp_unschedulable_until_ms` | integer? (same rule) | `temp_unschedulable_until_ms` bigint |
///   | `temp_unschedulable_reason` | str? | `temp_unschedulable_reason` text |
///   | `refresh_error` | str? | `refresh_error` text |
///   | `refresh_error_at` | str? | `refresh_error_at` text |
///   | `usage_updated_at` | str? | `usage_updated_at` text |
///   | `updated_at` | str (`null` column → now as ISO) | `updated_at` text |
///
///   The JSON columns are parsed with `JSON.parse` and sanitised (`sanitizeJsonValue`): keys
///   `access_token` / `refresh_token` / `id_token` / `accessToken` / `refreshToken` / `idToken` /
///   `__proto__` / `constructor` / `prototype` dropped at every depth, anything deeper than 12
///   levels → `null`. A non-string column value that is already an object is sanitised the same
///   way. The merge reads every key except `vm_id`, `used_*_pct`, `reset_*_at` and `updated_at`.
pub fn build_codex_node(
    raw_vm: &Value,
    runtime: Option<&Value>,
    i: usize,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    ctx: &SlotCtx<'_>,
) -> Option<CodexOut> {
    build_codex_node_with_hints(raw_vm, runtime, i, acct, live_reset_7d_ms, ctx, None, 1)
}

pub fn build_codex_node_with_proxy_latency(
    raw_vm: &Value,
    runtime: Option<&Value>,
    i: usize,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    ctx: &SlotCtx<'_>,
    proxy_latency_ms: Option<u32>,
) -> Option<CodexOut> {
    build_codex_node_with_hints(
        raw_vm,
        runtime,
        i,
        acct,
        live_reset_7d_ms,
        ctx,
        proxy_latency_ms,
        1,
    )
}

pub fn build_codex_node_with_domain_cluster(
    raw_vm: &Value,
    runtime: Option<&Value>,
    i: usize,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    ctx: &SlotCtx<'_>,
    domain_cluster_size: usize,
) -> Option<CodexOut> {
    build_codex_node_with_hints(
        raw_vm,
        runtime,
        i,
        acct,
        live_reset_7d_ms,
        ctx,
        None,
        domain_cluster_size,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_codex_node_with_hints(
    raw_vm: &Value,
    runtime: Option<&Value>,
    i: usize,
    acct: Option<&Value>,
    live_reset_7d_ms: Option<f64>,
    ctx: &SlotCtx<'_>,
    proxy_latency_ms: Option<u32>,
    domain_cluster_size: usize,
) -> Option<CodexOut> {
    if !truthy(prop(Some(raw_vm), "id")) || !is_codex_vm(raw_vm) {
        return None;
    }
    let vm = &merge_codex_runtime_into_vm(raw_vm, runtime, ctx.now);
    let v = Some(vm);
    let node_id = to_js_string(prop(v, "id"));
    let node_key = format_node_key("codex_vm", &node_id);
    let (level, auto) = codex_schedule_level(vm, ctx.now, ctx.reset_priority, live_reset_7d_ms);
    let auto_tier_part = auto.then(|| format!("{node_key}:{}", to_js_string(Some(&n(level)))));
    let owner = owner_of(vm);

    let policy = prop(v, "policy");
    let limits = vm2_core::routing::capacity::Capacity::resolve(ctx.routing, vm, acct, true);
    let max_conc = limits
        .max_concurrency()
        .as_f64()
        .expect("validated concurrency");
    let (max_sessions, primary) = codex_session_limits(vm, max_conc);
    let max_primary = primary.or(ctx.default_primary_sessions);
    let sub_ov_off = coalesce(&[
        prop(policy, "maxSubagentsPerSessionOverride"),
        prop(v, "max_subagents_per_session_override"),
    ]) == Some(&Value::Bool(false));
    let raw_sub = if sub_ov_off {
        None
    } else {
        coalesce(&[
            prop(policy, "max_subagents_per_session"),
            prop(policy, "maxSubagentsPerSession"),
            prop(v, "max_subagents_per_session"),
        ])
    };
    let max_subagents = if !is_nullish(raw_sub) && is_integer_number(raw_sub) {
        Some(to_number(raw_sub).max(0.0))
    } else {
        ctx.default_subagents
    };
    let rpm_src = coalesce(&[
        prop(policy, "max_rpm"),
        prop(policy, "maxRpm"),
        prop(v, "max_rpm"),
        prop(acct, "max_rpm"),
    ]);
    let max_rpm = if is_nullish(rpm_src) {
        ctx.default_vm_rpm
    } else {
        optional_positive_int(rpm_src)
    };
    let explicit_weight = coalesce(&[prop(policy, "weight"), prop(v, "weight")]);
    let weight_pinned = truthy(prop(policy, "weight_pinned")) || truthy(prop(v, "weight_pinned"));
    let latency_weight_enabled = crate::js::path(
        Some(ctx.routing),
        &["vendors", "openai", "scheduler", "proxy_latency_weighting"],
    ) != Some(&Value::Bool(false));
    let use_latency_default = latency_weight_enabled
        && !weight_pinned
        && (is_nullish(explicit_weight) || to_number(explicit_weight) == 10.0);
    let default_weight = if use_latency_default {
        proxy_latency_ms
            .filter(|&ms| ms > 0)
            .map(codex_proxy_latency_default_weight)
            .unwrap_or(10.0)
    } else {
        10.0
    };
    let sub_weight = if use_latency_default {
        default_weight
    } else {
        clamp_int(explicit_weight, 1.0, 1000.0, default_weight)
    };
    let status_lower = if truthy(prop(v, "status")) {
        to_js_string(prop(v, "status")).trim().to_lowercase()
    } else {
        String::new()
    };
    let enabled = !codex_status_is_down(&status_lower);
    let allowlist = normalize_model_allowlist(vm);
    let active_hours = build_active_hours_window(vm, ctx.now);

    let plan_tier_val = codex_plan_tier(vm);
    let email = codex_vm_email(vm, acct);
    let geo_isp = codex_vm_geo_isp(vm);
    let (codex_trust_theta, codex_plan_kappa) = compute_codex_trust_prior(
        geo_isp.as_deref(),
        email.as_deref(),
        domain_cluster_size.max(1),
        plan_tier_val.as_str(),
    );

    let auto_reset = auto;
    let mut node = Map::new();
    node.insert("node_key".into(), json!(node_key));
    node.insert("node_type".into(), json!("codex_vm"));
    node.insert("node_id".into(), json!(node_id));
    node.insert("provider".into(), json!("openai"));
    node.insert("protocol".into(), json!("openai"));
    node.insert("owner_id".into(), json!(owner));
    node.insert("plan_tier".into(), plan_tier_val);
    // Always keyed, like the readers (`resolve_codex_account_session_key`): the DataPlane quota
    // ordering and the passive sample cache are per account, and a keyless node has neither. The
    // per-slot `codex_vm:<id>` fallback never aggregates (`AccountConcurrency::shared_key`) and is
    // what the daily ledger falls back to anyway.
    let account_session_key = resolve_codex_account_session_key(vm);
    if !account_session_key.is_empty() {
        node.insert("account_session_key".into(), json!(account_session_key));
    }
    node.insert(
        "weight_tier_mode".into(),
        json!(if auto_reset { "auto7d_reset" } else { "manual" }),
    );
    node.insert(
        "weight_tier".into(),
        n(clamp_int(Some(&n(level)), 1.0, 10.0, 5.0)),
    );
    node.insert(
        "auto_weight_tier".into(),
        if auto_reset {
            n(clamp_int(Some(&n(level)), 1.0, 7.0, 1.0))
        } else {
            Value::Null
        },
    );
    node.insert("sub_weight".into(), n(sub_weight));
    node.insert("supported_models".into(), json!([]));
    if let Some(q) = vm2_sched_helpers::panel::slots::summary::codex_window_override(vm) {
        node.insert("quota_override".into(), q);
    }
    if let Some(credits) = extract_codex_credits_status(vm, ctx.now) {
        node.insert(
            "has_spendable_credits".into(),
            json!(credits.has_spendable_credits),
        );
        if let Some(exp) = credits.expires_at_ms {
            node.insert("codex_credits_expires_at_ms".into(), json!(exp));
        }
        if let Some(bal) = credits.balance {
            node.insert("codex_credits_balance".into(), json!(bal));
        }
    }
    node.insert("codex_trust_theta".into(), json!(codex_trust_theta));
    node.insert("codex_plan_kappa".into(), json!(codex_plan_kappa));
    if !allowlist.is_empty() {
        node.insert("model_allowlist".into(), json!(allowlist));
    }
    if let Some(w) = active_hours {
        node.insert("active_hours_window".into(), w);
    }
    node.insert(
        "capacity".into(),
        json!({
            "max_concurrency": n(max_conc),
            "max_sessions": n(max_sessions),
            "max_primary_sessions": opt_num(max_primary),
            "max_subagents_per_session": opt_num(max_subagents),
            "max_rpm": opt_num(max_rpm),
            "sticky_overflow": limits.sticky_overflow(),
        }),
    );
    node.insert("enabled".into(), json!(enabled));
    let (_, park_until, park_reason) = temp_unschedulable_state(vm, ctx.now);
    if let Some(until) = park_until {
        if !park_reason
            .as_deref()
            .is_some_and(is_soft_quota_temp_park_reason)
        {
            node.insert("temp_unschedulable_until_ms".into(), n(until));
            if let Some(r) = park_reason.filter(|r| !r.is_empty()) {
                node.insert("temp_unschedulable_reason".into(), json!(r));
            }
        }
    }
    let member = json!({
        "node_key": node_key,
        "node_type": "codex_vm",
        "node_id": node_id,
        "enabled": enabled,
        "member_role": "active",
        "weight_tier_override": null,
        "sub_weight_override": null,
        "member_order": i,
    });
    Some(CodexOut {
        node: Value::Object(node),
        member,
        auto_tier_part,
    })
}

/// `isLeftoverQuotaScheduleOff(vm)` (pool/availability.mjs:560).
fn is_leftover_quota_schedule_off(vm: &Value) -> bool {
    let v = Some(vm);
    if prop(v, "schedule_manual") == Some(&Value::Bool(true)) {
        return false;
    }
    if prop(v, "schedulable") != Some(&Value::Bool(false)) {
        return false;
    }
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^quota_\d+[mhd]").unwrap_or_else(|e| panic!("quota window regex: {e}"))
    });
    let reason = prop(v, "schedule_disabled_reason");
    RE.is_match(&if truthy(reason) {
        to_js_string(reason)
    } else {
        String::new()
    })
}

/// The Codex branch of `buildTelemetryBatch` (scheduler-runtime.mjs:3847-3982): the
/// `NodeTelemetryUpdate` of one Codex slot, Node's key order. `None` when `raw_vm` has no `id` or
/// is not a Codex slot.
///
/// - `runtime` / `acct`: as for [`build_codex_node`] (the slot is merged with `runtime` first).
/// - `proxy_ready`: `vmProxyReady(vm, proxyPool, proxyBlockedReason(vm.proxy))`, computed by the
///   caller (the merge does not touch `proxy` / `proxy_id`).
/// - `host_memory_critical`: `(hostMemoryPressure.levelForVm(vm) ?? hostMemoryLevelForVm(vm)) ===
///   'critical'`.
/// - `external_in_flight`: `Number(externalVms[vm.id] ?? externalVms[node_key] ?? 0)`.
/// - `omit_dynamic_quota`: `resolveRustDataplaneOwnedPlatforms().codex`.
/// - `ctx`: `runtime_capabilities` (`buildVmRuntimeCapabilities`: no health capabilities for Codex,
///   the custom-OS flags and the record's explicit map); `ctx.now` is not read, `now` is.
#[allow(clippy::too_many_arguments)]
pub fn codex_telemetry_update(
    raw_vm: &Value,
    runtime: Option<&Value>,
    acct: Option<&Value>,
    now: f64,
    proxy_ready: bool,
    host_memory_critical: bool,
    external_in_flight: f64,
    omit_dynamic_quota: bool,
    ctx: &SlotCtx<'_>,
    daily_sessions_used: Option<u32>,
) -> Option<Value> {
    if !truthy(prop(Some(raw_vm), "id")) || !is_codex_vm(raw_vm) {
        return None;
    }
    let vm = &merge_codex_runtime_into_vm(raw_vm, runtime, now);
    let v = Some(vm);
    let node_key = format_node_key("codex_vm", &to_js_string(prop(v, "id")));
    let status = if truthy(prop(v, "status")) {
        to_js_string(prop(v, "status")).trim().to_lowercase()
    } else {
        String::new()
    };
    let sched_off =
        prop(v, "schedulable") == Some(&Value::Bool(false)) && !is_leftover_quota_schedule_off(vm);
    let mut schedulable = true;
    let mut reason: Option<String> = None;
    if truthy(prop(v, "unschedulable")) {
        schedulable = false;
        let u = prop(v, "unschedulable");
        reason = Some(match u {
            Some(Value::Object(_)) => {
                let r = crate::js::or(prop(u, "reason"), prop(u, "code"));
                if truthy(r) {
                    to_js_string(r)
                } else {
                    "unschedulable".into()
                }
            }
            other => to_js_string(other),
        });
    } else if sched_off {
        schedulable = false;
        reason = Some("schedulable_false".into());
    } else if codex_status_is_down(&status) {
        // The shared-kernel reconciler excludes these accounts from registration.
        schedulable = false;
        reason = Some(format!("vm_status_{status}"));
    }
    let (park_active, park_until, park_reason) = temp_unschedulable_state(vm, now);
    let hard_park = park_active
        && !park_reason
            .as_deref()
            .is_some_and(is_soft_quota_temp_park_reason);
    if schedulable && hard_park {
        schedulable = false;
        reason = Some(
            park_reason
                .clone()
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "temp_unschedulable".into()),
        );
    }
    let active_hours_ok = {
        let ah = vm2_sched_helpers::panel::slots::summary::active_hours_of(vm);
        !ah.is_object()
            || vm2_sched_helpers::panel::slots::summary::evaluate_active_hours(
                &ah,
                now,
                prop(v, "timezone"),
            )
            .0
    };
    let ext = external_in_flight;
    let mut m = Map::new();
    m.insert("node_key".into(), json!(node_key));
    m.insert("schedulable".into(), json!(schedulable));
    m.insert("unschedulable_reason".into(), json!(reason));
    m.insert("active_hours_ok".into(), json!(active_hours_ok));
    m.insert(
        "active_hours_window".into(),
        build_active_hours_window(vm, now).unwrap_or(Value::Null),
    );
    m.insert("host_memory_pressure".into(), json!(host_memory_critical));
    m.insert("proxy_ready".into(), json!(proxy_ready));
    // CRAG license only gates Claude CRAG-dataplane slots.
    m.insert("crag_license_ok".into(), json!(true));
    m.insert(
        "external_in_flight".into(),
        n(if ext.is_finite() && ext > 0.0 {
            ext.floor()
        } else {
            0.0
        }),
    );
    m.insert("plan_tier".into(), codex_plan_tier(vm));
    m.insert(
        "model_allowlist".into(),
        json!(normalize_model_allowlist(vm)),
    );
    if let Some(used) = daily_sessions_used {
        m.insert("daily_sessions_used".into(), json!(used));
    }
    // ControlPlane omits dynamic quota. Carry only the fallback ranking clock, never
    // write these persisted samples into the data plane's admission windows.
    m.insert(
        "codex_weight_reset_7d_at_ms".into(),
        json!(quota_reset_7d_at(vm, now).unwrap_or(0.0) as u64),
    );
    if !omit_dynamic_quota {
        let mut q = codex_quota_details(vm, acct);
        let picked = newest_codex_reading(raw_vm, runtime, now as u64);
        let stamps = QuotaField::WINDOWS.map(|field| picked.get(field).and_then(|s| s.at));
        let resets = QuotaField::RESETS.map(|field| picked.get(field).and_then(|s| s.at));
        if stamps.iter().chain(&resets).any(Option::is_some) {
            m.insert("codex_window_sampled_at_ms".into(), json!(stamps));
            m.insert("codex_reset_sampled_at_ms".into(), json!(resets));
            if matches!(
                picked.get(QuotaField::Reset5h).map(|s| &s.value),
                Some(FieldValue::Cleared5h)
            ) {
                m.insert("quota_reset_5h_at_ms".into(), Value::Null);
            }
            for (field, boundary, used, reset) in [
                (
                    QuotaField::Window5h,
                    QuotaField::Reset5h,
                    &mut q.u5,
                    &mut q.reset_5h_ms,
                ),
                (
                    QuotaField::Window7d,
                    QuotaField::Reset7d,
                    &mut q.u7,
                    &mut q.reset_7d_ms,
                ),
            ] {
                *used = match picked.get(field).map(|s| &s.value) {
                    Some(FieldValue::Window(w)) => w.used_percent,
                    Some(FieldValue::Cleared5h) => {
                        m.insert("codex_5h_absent".into(), json!(true));
                        Some(0.0)
                    }
                    _ => None,
                };
                *reset = match picked.get(boundary).map(|s| &s.value) {
                    Some(FieldValue::Window(w)) => {
                        codex_sample_time_ms(Some(&w.absolute_reset())).map(|ms| ms as f64)
                    }
                    _ => None,
                };
            }
        }
        // `newSessionsBlocked = !codex && dailyGateFailClosed`.
        m.insert("new_sessions_blocked".into(), json!(false));
        if q.reset_5h_ms.is_some() {
            m.insert("quota_reset_5h_at_ms".into(), opt_num(q.reset_5h_ms));
        }
        if q.reset_7d_ms.is_some() {
            m.insert("quota_reset_7d_at_ms".into(), opt_num(q.reset_7d_ms));
        }
        if let Some(u5) = q.u5 {
            m.insert("quota_util_5h_pct".into(), n(u5));
        }
        if let Some(u7) = q.u7 {
            m.insert("quota_util_7d_pct".into(), n(u7));
        }
    }
    if let Some(credits) = extract_codex_credits_status(vm, now) {
        m.insert(
            "has_spendable_credits".into(),
            json!(credits.has_spendable_credits),
        );
        m.insert(
            "codex_credits_expires_at_ms".into(),
            credits
                .expires_at_ms
                .map(|e| json!(e))
                .unwrap_or(Value::Null),
        );
        m.insert(
            "codex_credits_balance".into(),
            credits.balance.map(|b| json!(b)).unwrap_or(Value::Null),
        );
        // Rust-only (#4635 review P1-2): the fetch time orders this re-read against the data
        // plane's own credits readings; a "none spendable" reading has no expiry to compare.
        if let Some(at) = credits.fetched_at_ms {
            m.insert("codex_credits_sampled_at_ms".into(), json!(at));
        }
    }
    m.insert(
        "quota_override".into(),
        vm2_sched_helpers::panel::slots::summary::codex_window_override(vm).unwrap_or(Value::Null),
    );
    // tempUnschedulableTelemetryFields (:930): soft quota parks and cleared parks send 0 / null.
    if hard_park {
        m.insert("temp_unschedulable_until_ms".into(), opt_num(park_until));
        m.insert("temp_unschedulable_reason".into(), json!(park_reason));
    } else {
        m.insert("temp_unschedulable_until_ms".into(), json!(0));
        m.insert("temp_unschedulable_reason".into(), Value::Null);
    }
    if let Some(c) = build_vm_runtime_capabilities(vm, ctx, ctx.env) {
        m.insert("runtime_capabilities".into(), c);
    }
    Some(Value::Object(m))
}

#[cfg(test)]
mod codex_credits_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_fresh_login_has_a_plan_before_its_first_usage_refresh() {
        for (codex, plan) in [
            (
                json!({"plan_type": null, "chatgpt_plan_type": "plus"}),
                json!("plus"),
            ),
            (
                json!({"plan_type": "pro", "chatgpt_plan_type": "plus"}),
                json!("pro"),
            ),
            (json!({}), Value::Null),
        ] {
            assert_eq!(codex_plan_tier(&json!({ "codex": codex })), plan);
        }
    }

    #[test]
    fn extract_codex_credits_status_enforces_ttl_and_omits_when_absent() {
        let now = 1_700_000_000_000.0f64;

        // Absent -> None (preserves byte-identical serialization for legacy fixtures).
        assert!(extract_codex_credits_status(&json!({ "id": "vm-0", "codex": {} }), now).is_none());

        // Fresh has_credits = true within 10m TTL.
        let fresh = extract_codex_credits_status(
            &json!({
                "id": "vm-1",
                "codex": {
                    "credits": {
                        "has_credits": true,
                        "unlimited": false,
                        "balance": "12.50",
                        "fetched_at": now - 60_000.0
                    }
                }
            }),
            now,
        )
        .expect("fresh credits");
        assert!(fresh.has_spendable_credits);
        assert_eq!(
            fresh.expires_at_ms,
            Some((now - 60_000.0 + CODEX_CREDITS_TTL_MS) as u64)
        );
        assert_eq!(fresh.balance.as_deref(), Some("12.50"));

        // Unlimited = true with has_credits = false -> spendable.
        let unlim = extract_codex_credits_status(
            &json!({
                "id": "vm-2",
                "codex": {
                    "credits": {
                        "has_credits": false,
                        "unlimited": true,
                        "fetched_at": now - 5_000.0
                    }
                }
            }),
            now,
        )
        .expect("unlimited credits");
        assert!(unlim.has_spendable_credits);

        // Stale fetched_at (> 10m TTL) -> not spendable.
        let stale = extract_codex_credits_status(
            &json!({
                "id": "vm-3",
                "codex": {
                    "credits": {
                        "has_credits": true,
                        "unlimited": false,
                        "fetched_at": now - CODEX_CREDITS_TTL_MS - 1_000.0
                    }
                }
            }),
            now,
        )
        .expect("stale credits");
        assert!(!stale.has_spendable_credits);
    }

    #[test]
    fn codex_account_session_key_and_telemetry_daily_sessions_used() {
        let vm_with_acct = json!({
            "id": "cx-1",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true,
            "codex": { "chatgpt_account_id": "acct-codex-99" }
        });
        let key = resolve_codex_account_session_key(&vm_with_acct);
        assert!(key.starts_with("openai:"));
        // Must match build_codex_node's account_session_key identically (SSOT).
        assert_eq!(
            Some(key.as_str()),
            codex_chatgpt_account_session_key(&vm_with_acct).as_deref()
        );

        let vm_fallback = json!({
            "id": "cx-2",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true
        });
        assert_eq!(
            resolve_codex_account_session_key(&vm_fallback),
            "codex_vm:cx-2"
        );

        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now: 1_700_000_000_000.0,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        let upd_with = codex_telemetry_update(
            &vm_with_acct,
            None,
            None,
            1_700_000_000_000.0,
            true,
            false,
            0.0,
            true,
            &ctx,
            Some(7),
        )
        .expect("codex update");
        assert_eq!(upd_with["daily_sessions_used"], json!(7));

        let upd_none = codex_telemetry_update(
            &vm_with_acct,
            None,
            None,
            1_700_000_000_000.0,
            true,
            false,
            0.0,
            true,
            &ctx,
            None,
        )
        .expect("codex update");
        assert!(upd_none.get("daily_sessions_used").is_none());
    }

    /// P1-3 (#4635 review): a patch without the 5h window keeps the older 5h reading, dated by
    /// its own sample time, even when the patch files its 7d under the role the older reading
    /// used for 5h.
    #[test]
    fn merge_codex_extra_keeps_a_window_the_patch_lacks_with_its_own_sample_time() {
        let older = json!({
            "codex_usage_updated_at": "2027-01-15T04:00:00.000Z",
            "codex_primary_used_percent": 100, "codex_primary_window_minutes": 300,
            "codex_primary_reset_at": "2027-01-15T05:00:00.000Z",
            "codex_secondary_used_percent": 40, "codex_secondary_window_minutes": 10080,
            "codex_secondary_reset_at": "2027-01-16T04:00:00.000Z",
        });
        // A passive frame with only the 7d window under `primary` (no window minutes: the
        // passive default files a lone primary as 7d).
        let patch = json!({
            "codex_usage_updated_at": "2027-01-15T04:05:00.000Z",
            "codex_primary_used_percent": 50, "codex_primary_window_minutes": null,
            "codex_primary_reset_at": "2027-01-16T04:05:00.000Z",
            "codex_primary_reset_after_seconds": 86400,
        });
        let merged = Value::Object(merge_codex_extra(Some(&older), patch.as_object().unwrap()));

        let w5 = codex_window_reading(&merged, "5h").expect("5h kept");
        let w7 = codex_window_reading(&merged, "7d").expect("7d from the patch");
        assert_eq!(w5.used_percent, Some(100.0));
        assert_eq!(
            w5.sampled_ms,
            date_parse("2027-01-15T04:00:00.000Z").map(|ms| ms as i64)
        );
        assert_eq!(w7.used_percent, Some(50.0));
        assert_eq!(
            w7.sampled_ms,
            date_parse("2027-01-15T04:05:00.000Z").map(|ms| ms as i64)
        );

        // A later patch carrying the 5h window drops the carried sample time.
        let patch = json!({
            "codex_usage_updated_at": "2027-01-15T04:10:00.000Z",
            "codex_primary_used_percent": 20, "codex_primary_window_minutes": 300,
            "codex_secondary_used_percent": 55, "codex_secondary_window_minutes": 10080,
        });
        let merged = merge_codex_extra(Some(&merged), patch.as_object().unwrap());
        assert!(!merged.contains_key("codex_5h_sampled_at"));
    }

    /// A patch with a custom-length window keeps the plain key overlay (Node's spread).
    #[test]
    fn merge_codex_extra_keeps_the_plain_overlay_for_a_custom_window() {
        let older = json!({
            "codex_usage_updated_at": "2027-01-15T04:00:00.000Z",
            "codex_primary_used_percent": 100, "codex_primary_window_minutes": 300,
            "codex_secondary_used_percent": 40, "codex_secondary_window_minutes": 10080,
        });
        let patch = json!({
            "codex_usage_updated_at": "2027-01-15T04:05:00.000Z",
            "codex_primary_used_percent": 30, "codex_primary_window_minutes": 1440,
            "codex_secondary_used_percent": 45, "codex_secondary_window_minutes": 10080,
        });
        let merged = merge_codex_extra(Some(&older), patch.as_object().unwrap());
        assert_eq!(
            merged.get("codex_primary_window_minutes"),
            Some(&json!(1440))
        );
        assert_eq!(merged.get("codex_primary_used_percent"), Some(&json!(30)));
    }

    /// P2-1 (#4635 review): a sample time stored as a numeric-milliseconds string (older writers
    /// stringify epoch ms) parsed before #4635 and must parse again: without it the restart seed
    /// finds no datable reading and seeds nothing.
    #[test]
    fn window_sample_time_accepts_a_numeric_millisecond_string() {
        let at = 1_800_000_000_000_i64;
        let extra = json!({
            "codex_usage_updated_at": at.to_string(),
            "codex_primary_used_percent": 64, "codex_primary_window_minutes": 300,
            "codex_secondary_used_percent": 12, "codex_secondary_window_minutes": 10080,
        });
        assert_eq!(
            codex_window_reading_sampled_ms(&extra, at as f64 + 60_000.0),
            Some(at)
        );
    }

    /// P1-2 (#4635 review): the control-plane tick carries the credits' fetch time, so the
    /// scheduler can order a "none spendable" reading (no expiry) against an official one.
    #[test]
    fn codex_telemetry_carries_the_credits_fetch_time() {
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let now = 1_800_000_000_000.0;
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        let fetched = now - 30_000.0;
        for (has, ms) in [
            (false, json!(iso_millis(fetched).unwrap())),
            (true, json!(fetched)),
        ] {
            let vm = json!({"id": "cx-cr", "platform": "openai", "codex_kernel": true,
                "codex": {"credits": {"has_credits": has, "unlimited": false, "fetched_at": ms}}});
            let upd =
                codex_telemetry_update(&vm, None, None, now, true, false, 0.0, true, &ctx, None)
                    .unwrap();
            assert_eq!(upd["has_spendable_credits"], json!(has));
            assert_eq!(
                upd["codex_credits_sampled_at_ms"],
                json!(fetched as u64),
                "has_credits={has}"
            );
        }
    }

    #[test]
    fn codex_lifecycle_snapshot_and_telemetry_agree() {
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now: 1_700_000_000_000.0,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        // Match the shared-kernel startup/reconcile lifecycle: stopped accounts are not registered.
        for (status, available) in [
            ("stopped", false),
            (" STOPPED ", false),
            ("dead", false),
            ("error", false),
            ("disabled", false),
            ("deleted", false),
            ("running", true),
        ] {
            let vm = json!({"id": "cx-lifecycle", "platform": "openai",
                "codex_kernel": true, "status": status, "schedulable": true});
            let node = build_codex_node(&vm, None, 0, None, None, &ctx).unwrap();
            let update = codex_telemetry_update(
                &vm, None, None, ctx.now, true, false, 0.0, true, &ctx, None,
            )
            .unwrap();
            assert_eq!(node.node["enabled"], json!(available), "snapshot: {status}");
            assert_eq!(node.member["enabled"], json!(available), "member: {status}");
            assert_eq!(
                update["schedulable"],
                json!(available),
                "telemetry: {status}"
            );
        }
    }

    #[test]
    fn codex_schedule_level_ignores_history_and_requires_a_future_week() {
        let now = 1_800_000_000_000.0;
        let day = 86_400_000.0;
        let mut vm = json!({"policy":{"priority":10}, "schedule_level_manual":9,
            "reset_5h":now+1000.0,"utilization_7d":0.98,"plan_type":"plus"});
        for priority in [false, true] {
            for delta in [None, Some(-1.0), Some(0.0), Some(9.0 * day)] {
                assert_eq!(
                    codex_schedule_level(&vm, now, priority, delta.map(|d| now + d)),
                    (1.0, true)
                );
            }
            for d in 1..=7 {
                let reset = now + f64::from(d) * day;
                for (ms, expected) in [
                    (reset - 1.0, 8 - d),
                    (reset, (7 - d).max(1)),
                    (reset + 1.0, (7 - d).max(1)),
                ] {
                    assert_eq!(
                        codex_schedule_level(&vm, now, priority, Some(ms)),
                        (f64::from(expected), true)
                    );
                }
            }
        }
        vm["reset_7d"] = json!(now + day);
        for (status, restricted, expected) in [
            ("unknown", false, 6.0),
            ("degraded", false, 1.0),
            ("degraded", true, 1.0),
            ("normal", true, 1.0),
            ("normal", false, 6.0),
        ] {
            vm["openai_degradation"] =
                json!({"status":status,"restricted":restricted,"last_probe_result":"degraded"});
            assert_eq!(codex_schedule_level(&vm, now, false, None).0, expected);
        }
    }

    #[test]
    fn codex_sql_reset_7d_backfills_extra_and_drives_auto_weight_tier() {
        let now = 1_800_000_000_000.0;
        let reset_7d =
            vm2_core::jscompat_local::time::iso_millis(now + 2.5 * 86_400_000.0).unwrap();
        let reset_5h = vm2_core::jscompat_local::time::iso_millis(now + 3.0 * 3_600_000.0).unwrap();
        let vm = json!({
            "id": "cx-auto-sql",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true
        });
        // Empty extra JSON, only top-level SQL columns populated.
        let rt = json!({
            "vm_id": "cx-auto-sql",
            "extra": {},
            "used_5h_pct": 25.0,
            "used_7d_pct": 40.0,
            "reset_5h_at": reset_5h,
            "reset_7d_at": reset_7d
        });
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let mut ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        let out = build_codex_node(&vm, Some(&rt), 0, None, None, &ctx).expect("codex node");
        // 2.5 days -> full_days = 2 -> tier = 7 - 2 = 5.
        assert_eq!(out.node["weight_tier_mode"], json!("auto7d_reset"));
        assert_eq!(out.node["weight_tier"], json!(5));
        assert_eq!(out.node["auto_weight_tier"], json!(5));

        ctx.reset_priority = false;
        let off = build_codex_node(&vm, Some(&rt), 0, None, None, &ctx).expect("codex node off");
        assert_eq!(off.node["weight_tier_mode"], json!("auto7d_reset"));
        assert_eq!(off.node["weight_tier"], json!(5));
        assert_eq!(off.node["auto_weight_tier"], json!(5));
    }

    #[test]
    fn codex_proxy_latency_sets_default_sub_weight_unless_explicit_or_disabled() {
        let now = 1_800_000_000_000.0;
        let base_vm = json!({
            "id": "cx-rtt-test",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true
        });
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: false,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        for (rtt, expected) in [
            (Some(25), 60.0),
            (Some(60), 60.0),
            (Some(120), 28.0),
            (Some(250), 10.0),
            (Some(350), 3.0),
            (Some(420), 1.0),
            (Some(900), 1.0),
            (Some(60_000), 1.0),
            (Some(0), 10.0),
            (None, 10.0),
        ] {
            let out = build_codex_node_with_proxy_latency(&base_vm, None, 0, None, None, &ctx, rtt)
                .expect("codex node");
            assert_eq!(
                out.node["sub_weight"].as_f64(),
                Some(expected),
                "rtt={rtt:?}"
            );
        }

        // Explicit policy.weight always wins.
        let mut pinned_vm = base_vm.clone();
        pinned_vm["policy"] = json!({ "weight": 77 });
        let out =
            build_codex_node_with_proxy_latency(&pinned_vm, None, 0, None, None, &ctx, Some(900))
                .expect("pinned codex node");
        assert_eq!(out.node["sub_weight"].as_f64(), Some(77.0));

        // Factory default policy.weight=10 still gets RTT-derived weighting unless weight_pinned=true.
        let mut factory_vm = base_vm.clone();
        factory_vm["policy"] = json!({ "weight": 10 });
        let out =
            build_codex_node_with_proxy_latency(&factory_vm, None, 0, None, None, &ctx, Some(30))
                .expect("factory default codex node");
        assert_eq!(out.node["sub_weight"].as_f64(), Some(60.0));
        factory_vm["policy"] = json!({ "weight": 10, "weight_pinned": true });
        let out =
            build_codex_node_with_proxy_latency(&factory_vm, None, 0, None, None, &ctx, Some(30))
                .expect("pinned default codex node");
        assert_eq!(out.node["sub_weight"].as_f64(), Some(10.0));

        // Kill-switch disables latency weighting cleanly.
        let disabled_routing = json!({
            "vendors": { "openai": { "scheduler": { "proxy_latency_weighting": false } } }
        });
        let disabled_js = vm2_sched_helpers::slot::json_bridge::from_serde(&disabled_routing);
        let disabled_ctx = SlotCtx {
            routing: &disabled_routing,
            routing_js: &disabled_js,
            ..ctx
        };
        let out = build_codex_node_with_proxy_latency(
            &base_vm,
            None,
            0,
            None,
            None,
            &disabled_ctx,
            Some(25),
        )
        .expect("disabled codex node");
        assert_eq!(out.node["sub_weight"].as_f64(), Some(10.0));
    }

    #[test]
    fn codex_sql_reset_7d_backfills_even_when_extra_has_null_or_5h_only_primary_keys() {
        let now = 1_800_000_000_000.0;
        let reset_7d =
            vm2_core::jscompat_local::time::iso_millis(now + 2.5 * 86_400_000.0).unwrap();
        let reset_5h = vm2_core::jscompat_local::time::iso_millis(now + 3.0 * 3_600_000.0).unwrap();
        let vm = json!({
            "id": "cx-partial-extra",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true
        });
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };

        // Case A: explicit null primary/secondary keys (exact shape from build_extra_and_usage).
        let rt_nulls = json!({
            "vm_id": "cx-partial-extra",
            "extra": {
                "codex_primary_used_percent": null,
                "codex_primary_reset_at": null,
                "codex_primary_window_minutes": null,
                "codex_secondary_used_percent": null,
                "codex_secondary_reset_at": null,
                "codex_secondary_window_minutes": null
            },
            "used_7d_pct": 42.0,
            "reset_7d_at": reset_7d,
            "usage_updated_at": vm2_core::jscompat_local::time::iso_millis(now - 10_000.0).unwrap()
        });
        let out_nulls =
            build_codex_node(&vm, Some(&rt_nulls), 0, None, None, &ctx).expect("node nulls");
        assert_eq!(out_nulls.node["weight_tier_mode"], json!("auto7d_reset"));
        assert_eq!(out_nulls.node["weight_tier"], json!(5));
        assert_eq!(out_nulls.node["auto_weight_tier"], json!(5));

        // Case B: 5h-only primary in extra + 7d in SQL columns (must preserve BOTH windows!).
        let rt_5h_only = json!({
            "vm_id": "cx-partial-extra",
            "extra": {
                "codex_primary_window_minutes": 300,
                "codex_primary_used_percent": 18.0,
                "codex_primary_reset_at": reset_5h,
                "codex_secondary_used_percent": null,
                "codex_secondary_reset_at": null,
                "codex_secondary_window_minutes": null
            },
            "used_7d_pct": 42.0,
            "reset_7d_at": reset_7d
        });
        let merged = merge_codex_runtime_into_vm(&vm, Some(&rt_5h_only), now);
        assert_eq!(
            merged.pointer("/codex/usage/limits/used_5h_percent"),
            Some(&json!(18))
        );
        assert_eq!(
            merged.pointer("/codex/usage/limits/reset_5h_at"),
            Some(&json!(reset_5h))
        );
        assert_eq!(
            merged.pointer("/codex/usage/limits/used_7d_percent"),
            Some(&json!(42))
        );
        assert_eq!(
            merged.pointer("/codex/usage/limits/reset_7d_at"),
            Some(&json!(reset_7d))
        );
        let out_5h =
            build_codex_node(&vm, Some(&rt_5h_only), 0, None, None, &ctx).expect("node 5h");
        assert_eq!(out_5h.node["weight_tier"], json!(5));

        // Case C: stale expired vm.reset_7d does NOT shadow fresh codex.usage.limits.reset_7d_at.
        let expired = vm2_core::jscompat_local::time::iso_millis(now - 3_600_000.0).unwrap();
        let vm_stale = json!({
            "id": "cx-stale",
            "platform": "openai",
            "codex_kernel": true,
            "reset_7d": expired,
            "codex": {
                "usage": {
                    "limits": {
                        "reset_7d_at": reset_7d
                    }
                }
            }
        });
        let (lvl, auto) = codex_schedule_level(&vm_stale, now, true, None);
        assert!(auto);
        assert_eq!(lvl, 5.0);
    }

    #[test]
    fn codex_seat_limits_survive_list_vms_and_snapshot() {
        let mut routing = json!({"capacity_defaults":*vm2_core::routing::capacity::STANDARD});
        routing["capacity_defaults"]["openai_plus"]["sticky_overflow"] = json!(100);
        vm2_core::routing::vendors::migrate(&mut routing).unwrap();
        let patch = json!({"openai":{"scheduler":{"max_primary_sessions":100,"max_subagents_per_session":101}}});
        routing["vendors"] =
            vm2_core::routing::vendors::merge(&routing["vendors"], &patch).unwrap();
        let vm = |id: &str, policy: Value| json!({"id":id, "platform":"openai", "codex_kernel":true, "status":"running", "policy":policy});
        let vms = [
            vm("cx-inherit", json!({})),
            vm(
                "cx-seat",
                json!({
                    "maxPrimarySessionsOverride":true, "maxPrimarySessions":1,
                    "maxSubagentsPerSessionOverride":true, "maxSubagentsPerSession":0
                }),
            ),
            vm(
                "cx-high",
                json!({
                    "maxPrimarySessionsOverride":true, "maxPrimarySessions":200,
                    "maxSubagentsPerSessionOverride":true, "maxSubagentsPerSession":256
                }),
            ),
        ];
        let input = crate::TopologyInput {
            vms: crate::list_vms(&vms, &routing, 1_800_000_000_000.0),
            routing,
            ..Default::default()
        };
        let snapshot = crate::build_config_snapshot(&input).snapshot;
        for (id, primary, subagents) in [
            ("cx-inherit", 100, 101),
            ("cx-seat", 1, 0),
            ("cx-high", 200, 256),
        ] {
            let nodes = snapshot["nodes"].as_array().unwrap();
            let node = nodes.iter().find(|n| n["node_id"] == id).unwrap();
            let capacity: scheduler_proto::NodeCapacityConfig =
                serde_json::from_value(node["capacity"].clone()).unwrap();
            assert_eq!(capacity.max_primary_sessions, Some(primary), "{id}");
            assert_eq!(capacity.max_subagents_per_session, Some(subagents), "{id}");
            assert_eq!(capacity.sticky_overflow, 100, "{id}");
        }
    }

    #[test]
    fn codex_session_seat_overrides_respect_override_flags() {
        let now = 1_800_000_000_000.0;
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: Some(2.0),
            default_subagents: Some(3.0),
        };
        let vm = json!({
            "id": "cx-stale-ov",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "policy": {
                "maxPrimarySessionsOverride": false,
                "maxPrimarySessions": 9,
                "maxSubagentsPerSessionOverride": false,
                "maxSubagentsPerSession": 8
            }
        });
        let out = build_codex_node(&vm, None, 0, None, None, &ctx).expect("codex node");
        assert_eq!(out.node["capacity"]["max_primary_sessions"], json!(2));
        assert_eq!(out.node["capacity"]["max_subagents_per_session"], json!(3));
        let mut unlimited = vm;
        unlimited["max_sessions"] = json!(0);
        let out = build_codex_node(&unlimited, None, 0, None, None, &ctx).unwrap();
        assert_eq!(out.node["capacity"]["max_sessions"], 0);
    }

    #[test]
    fn build_codex_usage_view_handles_weekly_only_dual_unprobed_and_custom_windows() {
        let now = 1_800_000_000_000.0;
        let reset_5h = vm2_core::jscompat_local::time::iso_millis(now + 3_600_000.0).unwrap();
        let reset_7d =
            vm2_core::jscompat_local::time::iso_millis(now + 3.0 * 86_400_000.0).unwrap();
        let reset_24h = vm2_core::jscompat_local::time::iso_millis(now + 43_200_000.0).unwrap();

        // 1. Weekly-only (pro/prolite): primary 7d, secondary null -> outputs only 7d.
        let weekly = build_codex_usage_view(
            Some(&json!({
                "codex_primary_used_percent": 24,
                "codex_primary_window_minutes": 10080,
                "codex_primary_reset_at": reset_7d,
                "codex_secondary_used_percent": null,
                "codex_secondary_window_minutes": null,
                "codex_secondary_reset_at": null,
            })),
            now,
        );
        let weekly_wins = weekly["windows"].as_array().expect("weekly windows");
        assert_eq!(weekly_wins.len(), 1);
        assert_eq!(weekly_wins[0]["id"], json!("7d"));
        assert_eq!(weekly_wins[0]["used_percent"], json!(24));
        assert_eq!(weekly_wins[0]["window_minutes"], json!(10080));
        assert_eq!(weekly_wins[0]["reset_at"], json!(reset_7d));
        assert_eq!(weekly["limits"]["window_5h_minutes"], Value::Null);
        assert_eq!(weekly["limits"]["used_5h_percent"], Value::Null);
        assert_eq!(weekly["limits"]["used_7d_percent"], json!(24));

        // 1b. Weekly-only with phantom secondary_window_minutes=300 and all-null 5h fields:
        // must drop the phantom 300m window and emit only 7d.
        let polluted = build_codex_usage_view(
            Some(&json!({
                "primary_used_percent": 18,
                "primary_window_minutes": 10080,
                "primary_reset_at": reset_7d,
                "secondary_used_percent": null,
                "secondary_window_minutes": 300,
                "secondary_reset_at": null,
                "secondary_reset_after_seconds": null,
            })),
            now,
        );
        let polluted_wins = polluted["windows"].as_array().expect("polluted windows");
        assert_eq!(polluted_wins.len(), 1);
        assert_eq!(polluted_wins[0]["id"], json!("7d"));
        assert_eq!(polluted["limits"]["window_5h_minutes"], Value::Null);
        assert_eq!(polluted["limits"]["used_5h_percent"], Value::Null);

        // 2. Dual-window (team): both 5h and 7d -> outputs [5h, 7d].
        let dual = build_codex_usage_view(
            Some(&json!({
                "codex_primary_used_percent": 12,
                "codex_primary_window_minutes": 300,
                "codex_primary_reset_at": reset_5h,
                "codex_secondary_used_percent": 40,
                "codex_secondary_window_minutes": 10080,
                "codex_secondary_reset_at": reset_7d,
            })),
            now,
        );
        let dual_ids: Vec<&str> = dual["windows"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|w| w["id"].as_str())
            .collect();
        assert_eq!(dual_ids, vec!["5h", "7d"]);
        assert_eq!(dual["limits"]["window_5h_minutes"], json!(300));
        assert_eq!(dual["limits"]["window_7d_minutes"], json!(10080));

        // 3. Unprobed new account: no window data -> keeps [5h, 7d] placeholders with nulls.
        let unprobed = build_codex_usage_view(Some(&json!({})), now);
        let unprobed_wins = unprobed["windows"].as_array().unwrap();
        assert_eq!(unprobed_wins.len(), 2);
        assert_eq!(unprobed_wins[0]["id"], json!("5h"));
        assert_eq!(unprobed_wins[0]["used_percent"], Value::Null);
        assert_eq!(unprobed_wins[0]["window_minutes"], Value::Null);
        assert_eq!(unprobed_wins[1]["id"], json!("7d"));
        assert_eq!(unprobed_wins[1]["used_percent"], Value::Null);
        assert_eq!(unprobed_wins[1]["window_minutes"], Value::Null);

        // 4. Custom window (24h): keeps actual custom window only.
        let custom = build_codex_usage_view(
            Some(&json!({
                "codex_primary_used_percent": 7,
                "codex_primary_window_minutes": 1440,
                "codex_primary_reset_at": reset_24h,
            })),
            now,
        );
        let custom_wins = custom["windows"].as_array().unwrap();
        assert_eq!(custom_wins.len(), 1);
        assert_eq!(custom_wins[0]["id"], json!("24h"));
        assert_eq!(custom_wins[0]["used_percent"], json!(7));
        assert_eq!(custom_wins[0]["window_minutes"], json!(1440));
    }

    #[test]
    fn compute_codex_trust_prior_covers_gcp_domains_and_plans() {
        // Mainstream email + non-GCP -> theta = 1.0, plus -> kappa = 0.75
        let (theta, kappa) = compute_codex_trust_prior(
            Some("AT&T Residential"),
            Some("alice@gmail.com"),
            1,
            Some("plus"),
        );
        assert_eq!(theta, 1.0);
        assert_eq!(kappa, 0.75);

        // GCP proxy -> theta = 0.08 (never rejected, just low trust prior), promax -> 1.6
        let (theta, kappa) = compute_codex_trust_prior(
            Some("Google LLC"),
            Some("bob@outlook.com"),
            1,
            Some("promax"),
        );
        assert_eq!(theta, 0.08);
        assert_eq!(kappa, 1.6);

        // Batch custom domain (>= 5 slots) -> theta = 0.06, pro -> 1.25
        let (theta, kappa) = compute_codex_trust_prior(
            Some("Comcast Cable"),
            Some("user1@my-custom-pool.xyz"),
            5,
            Some("pro"),
        );
        assert_eq!(theta, 0.06);
        assert_eq!(kappa, 1.25);

        // Single / small custom domain (< 5 slots) -> theta = 0.22, prolite / self_serve_business_prolite -> 1.0
        let (theta, kappa) = compute_codex_trust_prior(
            Some("Comcast Cable"),
            Some("solo@boutique-dev.io"),
            2,
            Some("self_serve_business_prolite"),
        );
        assert_eq!(theta, 0.22);
        assert_eq!(kappa, 1.0);

        // Team and unknown plans -> 0.9
        let (_, k_team) = compute_codex_trust_prior(None, Some("a@qq.com"), 1, Some("team"));
        let (_, k_other) = compute_codex_trust_prior(None, Some("a@163.com"), 1, Some("free"));
        assert_eq!(k_team, 0.9);
        assert_eq!(k_other, 0.9);
    }

    #[test]
    fn build_codex_node_injects_trust_prior_without_disabling_gcp_or_batch_custom() {
        let input = crate::TopologyInput::default();
        let routing_js = vm2_sched_helpers::slot::json_bridge::from_serde(&input.routing);
        let ctx = SlotCtx {
            routing: &input.routing,
            routing_js: &routing_js,
            env: &input.slot_env,
            project_root: &input.project_root,
            process_arch: "x86_64",
            manifest_fs: input.manifest_fs.as_ref(),
            health: None,
            now: 1_700_000_000_000.0,
            reset_priority: true,
            default_vm_rpm: None,
            default_primary_sessions: None,
            default_subagents: None,
        };
        let vm = json!({
            "id": "cx-gcp-batch",
            "platform": "openai",
            "codex_kernel": true,
            "status": "running",
            "schedulable": true,
            "proxy": { "geo_isp": "Google Cloud" },
            "codex": {
                "email": "slot1@custom-farm.org",
                "plan_type": "pro"
            }
        });
        let out = build_codex_node_with_domain_cluster(&vm, None, 0, None, None, &ctx, 6)
            .expect("codex node");
        // C0 invariant: never disabled/rejected.
        assert_eq!(out.node["enabled"], json!(true));
        assert_eq!(out.node["codex_trust_theta"], json!(0.06));
        assert_eq!(out.node["codex_plan_kappa"], json!(1.25));
    }
}
