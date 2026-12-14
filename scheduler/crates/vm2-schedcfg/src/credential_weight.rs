//! `pool/credential-weight.mjs` (v2.0.203): the schedule level of a credential (Claude slot, Codex
//! slot), with the explicit `resetAt` form `buildConfigSnapshot` uses since v2.0.203
//! (`resolveVmWeeklyResetAt` :72 feeding `resolveCredentialScheduleLevel` :88).
//!
//! vm2-sched-helpers' `resolve_credential_schedule_level` only has the `unified` form (no
//! `resetAt`, no `manualLevel === undefined` fallback), so the full function lives here.

use crate::js::{Js, is_nullish, path, prop, to_js_string, to_number};
use serde_json::Value;
use vm2_core::jscompat_local::string::js_trim;
use vm2_sched_helpers::panel::slots::quota::{
    header_window_or_empty, official_window, parse_reset_ms,
};

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const MIN_LEVEL: f64 = 1.0;
const MAX_MANUAL_LEVEL: f64 = 10.0;
const MAX_AUTO_LEVEL: f64 = 7.0;

/// `normalizedManualLevel(value)` (:8): an integer 1..=10, else `None` (`'auto'`, empty, nullish,
/// out of range).
pub fn normalized_manual_level(v: Js<'_>) -> Option<f64> {
    if is_nullish(v) || v.and_then(Value::as_str) == Some("") {
        return None;
    }
    if js_trim(&to_js_string(v)).to_lowercase() == "auto" {
        return None;
    }
    let level = to_number(v);
    (level.is_finite() && level.fract() == 0.0 && (MIN_LEVEL..=MAX_MANUAL_LEVEL).contains(&level))
        .then_some(level)
}

/// `manualScheduleLevelOf(vm)` (:25).
pub fn manual_schedule_level_of(vm: &Value) -> Option<f64> {
    normalized_manual_level(path(Some(vm), &["policy", "priority"]))
}

/// `automaticScheduleLevel(resetAt, now, { resetPriority })` (:46).
pub fn automatic_schedule_level(reset_at: Js<'_>, now: f64, reset_priority: bool) -> f64 {
    if !reset_priority {
        return MIN_LEVEL;
    }
    let reset_ms = parse_reset_ms(reset_at);
    if !reset_ms.is_finite() || reset_ms <= now {
        return MIN_LEVEL;
    }
    let full_days_remaining = ((reset_ms - now) / DAY_MS).floor();
    // `Math.max(MIN_LEVEL, Math.min(MAX_AUTO_LEVEL, MAX_AUTO_LEVEL - fullDaysRemaining))`
    (MAX_AUTO_LEVEL - full_days_remaining).clamp(MIN_LEVEL, MAX_AUTO_LEVEL)
}

/// `weeklyResetAt(unified, now)` (:54): the future passive-header `7d` reset, else the future
/// official `/usage` one, else `null`.
pub fn weekly_reset_at(unified: Js<'_>, now: f64) -> Value {
    let header = header_window_or_empty(unified, "7d", now);
    let header_reset = crate::js::coalesce(&[header.get("reset"), header.get("resets_at")])
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    if parse_reset_ms(Some(&header_reset)) > now {
        return header_reset;
    }
    let official = official_window(unified, "7d");
    let official_reset = crate::js::coalesce(&[official.get("reset"), official.get("resets_at")])
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(Value::Null);
    if parse_reset_ms(Some(&official_reset)) > now {
        official_reset
    } else {
        Value::Null
    }
}

/// `resolveVmWeeklyResetAt({ vm, unified, liveReset7dMs, now })` (:72): `weeklyResetAt(unified)`,
/// then the first future one of `unified['7d'].reset ?? unified['7d'].resets_at`, `vm.reset_7d`,
/// `liveReset7dMs` (the engine's `/internal/v1/live` `quota_reset_7d_at_ms`); the raw candidate is
/// returned (`null` when none is in the future).
pub fn resolve_vm_weekly_reset_at(
    vm: &Value,
    unified: &Value,
    live_reset_7d_ms: Option<f64>,
    now: f64,
) -> Value {
    let from_unified = weekly_reset_at(Some(unified), now);
    if !from_unified.is_null() {
        return from_unified;
    }
    let u7 = prop(Some(unified), "7d");
    let live = live_reset_7d_ms.map(crate::js::n);
    let candidates = [
        crate::js::coalesce(&[prop(u7, "reset"), prop(u7, "resets_at")]),
        prop(Some(vm), "reset_7d"),
        live.as_ref(),
    ];
    for c in candidates {
        if is_nullish(c) {
            continue;
        }
        let ms = parse_reset_ms(c);
        if ms.is_finite() && ms > now {
            return c.cloned().unwrap_or(Value::Null);
        }
    }
    Value::Null
}

/// `resolveCredentialScheduleLevel({ vm, manualLevel, unified, resetAt, now, resetPriority })`
/// (:88) → `(level, auto)`.
///
/// `manual_level`: `None` = the key is absent / `undefined` (falls back to
/// `manualScheduleLevelOf(vm)`), `Some(Null)` = `null`. `reset_at`: `None` = `undefined` (the
/// weekly reset is read from `unified`), `Some(Null)` = `null` (no reset: level 1).
pub fn resolve_credential_schedule_level(
    vm: &Value,
    manual_level: Js<'_>,
    unified: Js<'_>,
    reset_at: Option<&Value>,
    now: f64,
    reset_priority: bool,
) -> (f64, bool) {
    let manual = match manual_level {
        None => manual_schedule_level_of(vm),
        Some(_) => normalized_manual_level(manual_level),
    };
    if let Some(level) = manual {
        return (level, false);
    }
    let level = match reset_at {
        Some(r) => automatic_schedule_level(Some(r), now, reset_priority),
        None => {
            let empty = Value::Object(serde_json::Map::new());
            let r = weekly_reset_at(unified.or(Some(&empty)), now);
            automatic_schedule_level(Some(&r), now, reset_priority)
        }
    };
    (level, true)
}
