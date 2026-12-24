//! Slot lifecycle judge & circuit breaker (`2.0.214-slot-lifecycle/vm/slot-judge.mjs`).
//!
//! Classifies every slot into a canonical health class, tracks `unavailable_since`, manages
//! manual/automatic quarantine & restore, and maintains the 1-hour incident circuit breaker that
//! pauses dead-slot-reaper, reconciler autofix, and auto-retire during fleet-wide outages.
//!
//! Safety posture (matches `claudeify` production):
//! - `auto_retire` defaults to `"off"`; only retires automatically when
//!   `settings['slot_lifecycle'].judge.auto_retire == "account_level"`.
//! - `auto_quarantine` defaults to `false` unless explicitly enabled in
//!   `settings['slot_lifecycle'].judge.auto_quarantine == true`.

use crate::slot_archive::{is_quarantined, is_retiring, lifecycle_view};
use crate::slot_retire::{RetireOptions, SlotRetirer};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use vm2_panel::store::SettingsStore;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{apply_clear_unschedulable, apply_unschedulable};
use vm2_slot::vm_file::Patch;

const BREAKER_WINDOW_MS: i64 = 60 * 60 * 1000;
const RECHECK_AFTER_MS: i64 = 7 * 60 * 1000;
const RETIRE_MAX_PER_HOUR: usize = 6;
const MAX_CHECKS_PER_TICK: usize = 10;
const GRACE_DAYS_DEFAULT: i64 = 7;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// JS-truthy check for `lifecycle.manual` (`P0 / N1`): recognizes BOTH Rust boolean `manual: true`
/// AND mounted Node object format `manual: { by, at, note }` (as well as non-empty strings).
fn is_manual_quarantine(vm: &Value) -> bool {
    match vm.pointer("/lifecycle/manual") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Object(_)) | Some(Value::Array(_)) => true,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        None | Some(Value::Null) => false,
    }
}

/// JS-truthy check for `lifecycle.review` (`slot-judge.mjs:387`): slots flagged for human review
/// (e.g. `"flapping"`) are skipped by automatic background judge transitions.
fn has_review_flag(vm: &Value) -> bool {
    match vm.pointer("/lifecycle/review") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Object(_)) | Some(Value::Array(_)) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        None | Some(Value::Null) => false,
    }
}

/// RAII guard for `SlotJudge::running` (`P1-6 / N2`): guarantees future cancellation, timeout,
/// or panic ALWAYS clears `running = false` so subsequent judge ticks never stall indefinitely.
struct RunningGuard<'a>(&'a AtomicBool);

impl Drop for RunningGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

const ACCOUNT_LEVEL_DEATH_REASONS: &[&str] = &[
    "account_disabled",
    "account_suspended",
    "permanent_ban",
    "org_disabled",
    "organization_disabled",
];

fn is_account_level_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    ACCOUNT_LEVEL_DEATH_REASONS
        .iter()
        .any(|r| lower.contains(r))
}

/// Runtime hooks used by [`SlotJudge`].
#[async_trait]
pub trait SlotJudgeRuntime: Send + Sync {
    async fn live_nodes(&self) -> HashMap<String, Value>;
    async fn unrest_node(&self, vm_id: &str);
    async fn probe_slot(&self, vm_id: &str) -> Value;
    async fn refresh_slot(&self, vm_id: &str) -> Value;
    async fn record_event(&self, event: Value);
}

#[derive(Clone, Debug)]
pub struct SlotVerdict {
    pub class: &'static str,
    pub reason: Option<String>,
    pub detail: Option<String>,
    pub terminal_account_level: bool,
}

impl SlotVerdict {
    pub fn to_json(&self) -> Value {
        json!({
            "class": self.class,
            "reason": self.reason,
            "detail": self.detail,
            "terminal_account_level": self.terminal_account_level,
        })
    }
}

#[derive(Clone, Debug)]
pub struct SlotAvailability {
    pub available: bool,
    pub reasons: Vec<String>,
}

fn str_at(v: &Value, ptr: &str) -> String {
    v.pointer(ptr)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default()
}

fn has_credential(vm: &Value) -> bool {
    let is_codex = vm.get("platform").and_then(Value::as_str) == Some("openai")
        || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true);
    if is_codex {
        vm.pointer("/codex/has_access").and_then(Value::as_bool) == Some(true)
            || vm.pointer("/codex/has_refresh").and_then(Value::as_bool) == Some(true)
            || !str_at(vm, "/codex/email").is_empty()
    } else {
        vm.pointer("/claude/has_access").and_then(Value::as_bool) == Some(true)
            || vm.pointer("/claude/has_refresh").and_then(Value::as_bool) == Some(true)
            || vm.pointer("/claude/has_api_key").and_then(Value::as_bool) == Some(true)
            || !str_at(vm, "/claude/email").is_empty()
    }
}

fn is_terminal_reason(reason: &str) -> bool {
    let lower = reason.to_ascii_lowercase();
    lower.contains("permanent_ban")
        || lower.contains("account_disabled")
        || lower.contains("account_suspended")
        || lower.contains("org_disabled")
        || lower.contains("organization_disabled")
        || lower.contains("account_tos_disabled")
        || lower.contains("tos_disabled")
        || lower.contains("oauth_revoked")
        || lower.contains("token_revoked")
        || lower.contains("token has been revoked")
        || lower.contains("oauth_invalid_grant")
        || lower.contains("invalid_grant")
}

/// Evaluate whether a slot is currently usable by the scheduler (`slotAvailability(vm, live)`).
pub fn slot_availability(vm: &Value, live: Option<&Value>) -> SlotAvailability {
    let mut reasons = Vec::new();
    if is_retiring(vm) {
        reasons.push("retiring".into());
    }
    if is_quarantined(vm) {
        reasons.push("quarantined".into());
    }
    if vm.get("schedule_off").and_then(Value::as_bool) == Some(true) {
        reasons.push("schedule_off".into());
    }
    if let Some(u) = vm.pointer("/unschedulable/reason").and_then(Value::as_str)
        && !u.is_empty()
    {
        reasons.push(u.to_owned());
    }
    if let Some(h) = vm.pointer("/schedule_hold/reason").and_then(Value::as_str)
        && !h.is_empty()
    {
        reasons.push(format!("hold:{h}"));
    }
    if !has_credential(vm) {
        reasons.push("no_credential".into());
    }
    if let Some(node) = live {
        if let Some(arr) = node.get("unavailable_reasons").and_then(Value::as_array) {
            for r in arr {
                if let Some(s) = r.as_str()
                    && !s.is_empty()
                    && !reasons.iter().any(|x| x == s)
                {
                    reasons.push(s.to_owned());
                }
            }
        }
        if node.get("availability_state").and_then(Value::as_str) == Some("unavailable")
            && reasons.is_empty()
        {
            reasons.push("scheduler_unavailable".into());
        }
    }
    SlotAvailability {
        available: reasons.is_empty(),
        reasons,
    }
}

/// Classify a slot into the exact lifecycle classes from `slot-judge.mjs`.
pub fn classify_slot(vm: &Value, live: Option<&Value>) -> SlotVerdict {
    if is_retiring(vm) {
        return SlotVerdict {
            class: "control_lock",
            reason: Some("retiring".into()),
            detail: None,
            terminal_account_level: false,
        };
    }
    if vm.get("schedule_off").and_then(Value::as_bool) == Some(true)
        || vm.get("schedule_hold").is_some_and(Value::is_object)
    {
        let r = str_at(vm, "/schedule_off_reason");
        let hold = str_at(vm, "/schedule_hold/reason");
        let reason = if !r.is_empty() {
            r
        } else if !hold.is_empty() {
            format!("hold:{hold}")
        } else {
            "schedule_off".into()
        };
        if is_terminal_reason(&reason) {
            return SlotVerdict {
                class: "terminal",
                reason: Some(reason.clone()),
                detail: None,
                terminal_account_level: is_account_level_reason(&reason),
            };
        }
        return SlotVerdict {
            class: "control_lock",
            reason: Some(reason),
            detail: None,
            terminal_account_level: false,
        };
    }
    let unsched = str_at(vm, "/unschedulable/reason");
    let refresh_err = str_at(vm, "/claude/refresh_error");
    let combined = format!("{unsched} {refresh_err}");

    if is_terminal_reason(&combined) {
        // P1-5: Strictly match Node `ACCOUNT_LEVEL` — token-level `oauth_revoked` and
        // `invalid_grant` (even with stored `exclusive: true`) are NEVER account-level deaths!
        let account_level = is_account_level_reason(&combined);
        return SlotVerdict {
            class: "terminal",
            reason: Some(if !unsched.is_empty() {
                unsched
            } else {
                refresh_err
            }),
            detail: vm
                .pointer("/unschedulable/detail")
                .and_then(Value::as_str)
                .map(str::to_owned),
            terminal_account_level: account_level,
        };
    }
    if !refresh_err.is_empty() {
        return SlotVerdict {
            class: "refresh_failing",
            reason: Some(refresh_err),
            detail: vm
                .pointer("/claude/refresh_error_detail/message")
                .and_then(Value::as_str)
                .map(str::to_owned),
            terminal_account_level: false,
        };
    }
    if !has_credential(vm) {
        return SlotVerdict {
            class: "no_credential",
            reason: Some("no_credential".into()),
            detail: None,
            terminal_account_level: false,
        };
    }
    if unsched.starts_with("proxy_") {
        return SlotVerdict {
            class: "proxy",
            reason: Some(unsched),
            detail: None,
            terminal_account_level: false,
        };
    }
    if matches!(
        unsched.as_str(),
        "vm_stopped" | "vm_dead" | "vm_error" | "node_offline" | "worker_unhealthy"
    ) {
        return SlotVerdict {
            class: "runtime",
            reason: Some(unsched),
            detail: None,
            terminal_account_level: false,
        };
    }
    let avail = slot_availability(vm, live);
    if !avail.available {
        let joined = avail.reasons.join(",");
        if joined.contains("quota_7d") {
            return SlotVerdict {
                class: "quota_long",
                reason: avail.reasons.first().cloned(),
                detail: None,
                terminal_account_level: false,
            };
        }
        if joined.contains("quota") || joined.contains("rate_limited") {
            return SlotVerdict {
                class: "quota",
                reason: avail.reasons.first().cloned(),
                detail: None,
                terminal_account_level: false,
            };
        }
        if joined.contains("proxy") {
            return SlotVerdict {
                class: "proxy",
                reason: avail.reasons.first().cloned(),
                detail: None,
                terminal_account_level: false,
            };
        }
        if joined.contains("offline") || joined.contains("vm_stopped") || joined.contains("vm_dead")
        {
            return SlotVerdict {
                class: "runtime",
                reason: avail.reasons.first().cloned(),
                detail: None,
                terminal_account_level: false,
            };
        }
        return SlotVerdict {
            class: "unavailable",
            reason: avail.reasons.first().cloned(),
            detail: None,
            terminal_account_level: false,
        };
    }
    let status = str_at(vm, "/status");
    if status.is_empty() || status == "unknown" {
        return SlotVerdict {
            class: "unknown",
            reason: None,
            detail: None,
            terminal_account_level: false,
        };
    }
    SlotVerdict {
        class: "healthy",
        reason: None,
        detail: None,
        terminal_account_level: false,
    }
}

#[derive(Default)]
struct JudgeInner {
    unavailable_since: HashMap<String, i64>,
    incident_times_ms: VecDeque<i64>,
    auto_retired_ts: VecDeque<i64>,
    breaker_tripped: bool,
    breaker_tripped_at: Option<String>,
    breaker_reason: Option<String>,
    breaker_reset_at: Option<String>,
    breaker_reset_by: Option<String>,
    last_run_at: Option<String>,
    last_tick_ms: u64,
    total_runs: u64,
    last_counts: Map<String, Value>,
    last_error: Option<String>,
    last_error_count: u64,
}

pub struct SlotJudge {
    lifecycle: Arc<SlotLifecycle>,
    settings: Arc<dyn SettingsStore>,
    runtime: Arc<dyn SlotJudgeRuntime>,
    retirer: Option<Arc<SlotRetirer>>,
    running: AtomicBool,
    inner: Mutex<JudgeInner>,
    #[cfg(test)]
    fail_next_patch: AtomicBool,
}

impl SlotJudge {
    pub fn new(
        lifecycle: Arc<SlotLifecycle>,
        settings: Arc<dyn SettingsStore>,
        runtime: Arc<dyn SlotJudgeRuntime>,
        retirer: Option<Arc<SlotRetirer>>,
    ) -> Self {
        Self {
            lifecycle,
            settings,
            runtime,
            retirer,
            running: AtomicBool::new(false),
            inner: Mutex::new(JudgeInner::default()),
            #[cfg(test)]
            fail_next_patch: AtomicBool::new(false),
        }
    }

    fn now_ms(&self) -> i64 {
        self.lifecycle.deps.clock.now_ms()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn breaker_tripped(&self) -> bool {
        self.inner.lock().breaker_tripped
    }

    pub fn unavailable_since(&self) -> HashMap<String, i64> {
        self.inner.lock().unavailable_since.clone()
    }

    pub fn stats(&self) -> Value {
        let g = self.inner.lock();
        json!({
            "running": self.is_running(),
            "last_run_at": g.last_run_at,
            "last_tick_ms": g.last_tick_ms,
            "total_runs": g.total_runs,
            "counts": Value::Object(g.last_counts.clone()),
            "last_error": g.last_error,
            "last_error_count": g.last_error_count,
            "breaker": {
                "tripped": g.breaker_tripped,
                "tripped_at": g.breaker_tripped_at,
                "reason": g.breaker_reason,
                "incidents_1h": g.incident_times_ms.len(),
                "reset_at": g.breaker_reset_at,
                "reset_by": g.breaker_reset_by,
            }
        })
    }

    pub fn reset_breaker(&self, actor: &str) -> Value {
        let now_iso = vm2_panel::jscompat_local::iso_from_ms(self.now_ms());
        let mut g = self.inner.lock();
        g.breaker_tripped = false;
        g.breaker_reason = None;
        g.incident_times_ms.clear();
        g.breaker_reset_at = Some(now_iso.clone());
        g.breaker_reset_by = Some(actor.to_owned());
        json!({
            "tripped": false,
            "reset_at": now_iso,
            "reset_by": actor,
        })
    }

    fn read_vm(&self, id: &str) -> Option<Value> {
        self.lifecycle
            .deps
            .store
            .read(id)
            .ok()
            .flatten()
            .map(|o| to_serde(&JsValue::Object(o)))
    }

    /// Patch a VM record fail-closed (`P1-5 / N2`): treats both `Err(_)` AND `Ok(None)` (record
    /// disappeared before write) as explicit failures so callers NEVER return HTTP 200, emit
    /// lifecycle events, or invoke `unrest_node` on unpersisted state!
    fn patch_vm_checked<F>(&self, id: &str, f: F) -> Result<(), Value>
    where
        F: FnOnce(&mut vm2_slot::jscompat_local::json::JsObject) -> Patch,
    {
        #[cfg(test)]
        if self.fail_next_patch.swap(false, Ordering::AcqRel) {
            return Err(json!({
                "ok": false,
                "status": 500,
                "code": "lifecycle_persist_failed",
                "error": "injected_lifecycle_patch_failure",
            }));
        }
        match self.lifecycle.deps.store.patch(id, f) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(json!({
                "ok": false,
                "status": 404,
                "code": "vm_not_found",
                "error": "slot disappeared before lifecycle persistence completed",
            })),
            Err(e) => Err(json!({
                "ok": false,
                "status": 500,
                "code": "lifecycle_persist_failed",
                "error": format!("failed to persist lifecycle state: {e}"),
            })),
        }
    }

    /// Persist `lifecycle` together with the `quarantined` restriction that keeps the slot out of
    /// dispatch. A rejected restriction writes nothing: a lifecycle without it would report an
    /// isolation that dispatch never sees.
    fn commit_quarantine(
        &self,
        id: &str,
        lifecycle: &JsValue,
        note: Option<&str>,
        now_ms: i64,
    ) -> Result<(), Value> {
        let mut rejected = None;
        self.patch_vm_checked(id, |rec| {
            if let Err(e) = apply_unschedulable(rec, "quarantined", note.map(JsValue::from), now_ms)
            {
                rejected = Some(e);
                return Patch::Skip;
            }
            rec.set("lifecycle", lifecycle.clone());
            Patch::Mutated
        })?;
        match rejected {
            None => Ok(()),
            Some(e) => Err(json!({
                "ok": false,
                "status": 500,
                "code": "quarantine_not_applied",
                "error": format!("failed to restrict the quarantined slot: {e}"),
            })),
        }
    }

    /// Read `settings['slot_lifecycle']` distinguishing genuinely absent (`Ok(None)` -> `{}`)
    /// from transient DB/settings read failures (`Err(_)`, `P1-7 / N4`).
    async fn lifecycle_config(&self) -> Result<Value, String> {
        match self.settings.get("slot_lifecycle").await {
            Ok(Some(v)) => Ok(v),
            Ok(None) => Ok(json!({})),
            Err(e) => Err(e.to_string()),
        }
    }

    fn record_incident_and_check_breaker(&self, total_slots: usize, now_ms: i64) -> bool {
        let mut g = self.inner.lock();
        g.incident_times_ms.push_back(now_ms);
        let cutoff = now_ms - BREAKER_WINDOW_MS;
        while g.incident_times_ms.front().is_some_and(|&t| t < cutoff) {
            g.incident_times_ms.pop_front();
        }
        let threshold = ((total_slots as f64 * 0.10).ceil() as usize).max(5);
        if g.incident_times_ms.len() > threshold {
            if !g.breaker_tripped {
                g.breaker_tripped = true;
                g.breaker_tripped_at = Some(vm2_panel::jscompat_local::iso_from_ms(now_ms));
                g.breaker_reason = Some(format!(
                    "{} incidents in 1h exceeded threshold {threshold}",
                    g.incident_times_ms.len()
                ));
            }
            return true;
        }
        g.breaker_tripped
    }

    /// Quarantine a slot (manual operator quarantine sets `manual: true`; automated judge sets `manual: false`).
    pub async fn quarantine_with_mode(
        &self,
        id: &str,
        actor: &str,
        reason: &str,
        note: Option<&str>,
        manual: bool,
    ) -> Value {
        let Some(vm) = self.read_vm(id) else {
            return json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" });
        };
        if is_retiring(&vm) {
            return json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot is retiring" });
        }
        let now = self.now_ms();
        let now_iso = vm2_panel::jscompat_local::iso_from_ms(now);
        let due_iso = vm2_panel::jscompat_local::iso_from_ms(now + RECHECK_AFTER_MS);
        let lc_val = if manual {
            json!({
                "state": "quarantined",
                "since": now_iso,
                "reason": reason,
                "manual": { "by": actor, "at": now_iso, "note": note },
                "note": note,
                "actor": actor,
                "recheck": Value::Null,
                "evidence": vm.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
            })
        } else {
            // P1-D: Schedule early recheck (`due_at` = now + 7m, matching `slot-judge.mjs`) so
            // Rust-created quarantines produce the stored `lifecycle.recheck` metadata required
            // before account-level auto-retire can ever trigger.
            json!({
                "state": "quarantined",
                "since": now_iso,
                "reason": reason,
                "manual": false,
                "note": note,
                "actor": actor,
                "recheck": { "due_at": due_iso },
                "evidence": vm.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
            })
        };
        let lc_js = from_serde(&lc_val);
        let commit_res = self
            .lifecycle
            .run_exclusive_op(id, || async {
                let Some(fresh) = self.read_vm(id) else {
                    return Err(json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" }));
                };
                if is_retiring(&fresh) {
                    return Err(json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot is retiring" }));
                }
                self.commit_quarantine(id, &lc_js, note, now)?;
                Ok(())
            })
            .await;
        match commit_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return e,
            Err(e) => {
                return json!({ "ok": false, "status": 409, "code": "slot_busy", "error": e.to_string() });
            }
        }
        self.runtime
            .record_event(json!({
                "slotId": id,
                "eventType": "lifecycle_quarantined",
                "actor": actor,
                "reason": reason,
                "detail": note,
                "meta": { "manual": manual },
            }))
            .await;
        json!({ "ok": true, "lifecycle": lc_val })
    }

    /// Automatic quarantine committed inside the shared slot executor (`P1-5 / N1`):
    /// re-reads the slot inside `run_exclusive_op` and re-verifies (a) matching pre-check
    /// generation (`lifecycle.since`), (b) current terminal evidence still holds, and (c) absence
    /// of any existing quarantine, manual hold, review flag, or retirement before mutating!
    async fn auto_quarantine_if_eligible(
        &self,
        id: &str,
        expected_since: Option<&str>,
        live_node: Option<&Value>,
        reason: &str,
        note: Option<&str>,
    ) -> Value {
        let now = self.now_ms();
        let now_iso = vm2_panel::jscompat_local::iso_from_ms(now);
        let due_iso = vm2_panel::jscompat_local::iso_from_ms(now + RECHECK_AFTER_MS);
        let commit_res = self
            .lifecycle
            .run_exclusive_op(id, || async {
                let Some(fresh) = self.read_vm(id) else {
                    return Err(json!({
                        "ok": false,
                        "status": 404,
                        "code": "auto_quarantine_slot_gone",
                        "skipped": true,
                        "error": "slot disappeared before auto quarantine",
                    }));
                };
                if is_retiring(&fresh)
                    || is_quarantined(&fresh)
                    || is_manual_quarantine(&fresh)
                    || has_review_flag(&fresh)
                {
                    return Err(json!({
                        "ok": false,
                        "status": 409,
                        "code": "auto_quarantine_stale_state",
                        "skipped": true,
                        "error": "slot is already quarantined, manually held, under review, or retiring",
                    }));
                }
                let fresh_since = fresh.pointer("/lifecycle/since").and_then(Value::as_str);
                if fresh_since != expected_since {
                    return Err(json!({
                        "ok": false,
                        "status": 409,
                        "code": "auto_quarantine_generation_changed",
                        "skipped": true,
                        "error": "slot lifecycle generation changed before auto quarantine",
                    }));
                }
                let fresh_verdict = classify_slot(&fresh, live_node);
                if fresh_verdict.class != "terminal" {
                    return Err(json!({
                        "ok": false,
                        "status": 409,
                        "code": "auto_quarantine_no_longer_terminal",
                        "skipped": true,
                        "error": "slot no longer exhibits terminal evidence",
                    }));
                }
                let eff_reason = fresh_verdict.reason.as_deref().unwrap_or(reason);
                let eff_note = fresh_verdict.detail.as_deref().or(note);
                let lc_val = json!({
                    "state": "quarantined",
                    "since": now_iso,
                    "reason": eff_reason,
                    "manual": false,
                    "note": eff_note,
                    "actor": "slot-judge",
                    "recheck": { "due_at": due_iso },
                    "evidence": fresh.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
                });
                let lc_js = from_serde(&lc_val);
                self.commit_quarantine(id, &lc_js, eff_note, now)?;
                Ok((lc_val, eff_reason.to_owned(), eff_note.map(str::to_owned)))
            })
            .await;
        let (lc_val, eff_reason, eff_note) = match commit_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return e,
            Err(e) => {
                return json!({
                    "ok": false,
                    "status": 409,
                    "code": "slot_busy",
                    "error": e.to_string(),
                });
            }
        };
        self.runtime
            .record_event(json!({
                "slotId": id,
                "eventType": "lifecycle_quarantined",
                "actor": "slot-judge",
                "reason": eff_reason,
                "detail": eff_note,
                "meta": { "manual": false },
            }))
            .await;
        json!({ "ok": true, "lifecycle": lc_val })
    }

    /// Manually quarantine a slot.
    pub async fn quarantine(&self, id: &str, actor: &str, note: Option<&str>) -> Value {
        self.quarantine_with_mode(id, actor, "manual_quarantine", note, true)
            .await
    }

    /// Recheck a quarantined slot using the method its death reason allows (`slot-judge.mjs:316-359`).
    pub async fn recheck(&self, vm: &Value) -> Value {
        self.recheck_with_options(vm, false).await
    }

    /// Perform a strictly fresh upstream recheck (never short-circuiting from stored
    /// `claude.refresh_error_detail`, required for pre-retire verification in P1-5).
    pub async fn recheck_fresh(&self, vm: &Value) -> Value {
        self.recheck_with_options(vm, true).await
    }

    async fn recheck_with_options(&self, vm: &Value, require_fresh: bool) -> Value {
        const REFRESH_CHECKED: &[&str] = &[
            "oauth_revoked",
            "oauth_refresh_failed",
            "oauth_invalid_grant",
            "refresh_failed",
            "invalid_grant",
            "token_revoked",
        ];

        let id = str_at(vm, "/id");
        let reason = vm
            .pointer("/lifecycle/reason")
            .or_else(|| vm.pointer("/unschedulable/reason"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let manual = is_manual_quarantine(vm);
        let is_codex = vm.get("platform").and_then(Value::as_str) == Some("openai")
            || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true);
        let method = if !manual && !is_codex && REFRESH_CHECKED.contains(&reason) {
            "refresh"
        } else {
            "probe"
        };
        let done_at = vm2_panel::jscompat_local::iso_from_ms(self.now_ms());

        if !require_fresh
            && method == "refresh"
            && vm
                .pointer("/claude/refresh_error_detail/exclusive")
                .and_then(Value::as_bool)
                == Some(true)
        {
            let code = vm
                .pointer("/claude/refresh_error_detail/code")
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = vm
                .pointer("/claude/refresh_error_detail/message")
                .and_then(Value::as_str)
                .unwrap_or("");
            let lower = format!("{code} {msg}").to_ascii_lowercase();
            if lower.contains("invalid_grant")
                || lower.contains("revoked")
                || lower.contains("refresh_token")
            {
                return json!({
                    "method": method,
                    "result": "dead",
                    "done_at": done_at,
                    "death_level": "token",
                    "detail": format!("refresh_error: {code} {msg}").trim().chars().take(512).collect::<String>(),
                });
            }
        }

        let r = if method == "refresh" {
            self.runtime.refresh_slot(&id).await
        } else {
            self.runtime.probe_slot(&id).await
        };
        // P1-E: Handle both pre-decoded probe shapes and raw `probe_one` envelopes
        // (`{ ok: true, data: { ok: false, rate_limited, via, source, error } }`).
        let inner = r.get("data").filter(|v| v.is_object());
        let rate_limited = inner
            .and_then(|d| d.get("rate_limited"))
            .or_else(|| r.get("rate_limited"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let usage_scope_missing = inner
            .and_then(|d| d.get("usage_scope_missing"))
            .or_else(|| r.get("usage_scope_missing"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let via = inner
            .and_then(|d| d.get("via"))
            .or_else(|| r.get("via"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let src = inner
            .and_then(|d| d.get("source"))
            .or_else(|| r.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let passive_or_cached = via == "passive-headers"
            || via.contains("passive")
            || via.contains("cache")
            || src.contains("passive")
            || src.contains("cache");
        let outer_ok = r.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let inner_ok = inner.and_then(|d| d.get("ok")).and_then(Value::as_bool);
        let ok = if let Some(iok) = inner_ok {
            outer_ok && iok
        } else {
            outer_ok
        };
        let inconclusive = r
            .get("inconclusive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || rate_limited
            || usage_scope_missing
            || passive_or_cached;
        let exclusive = r.get("exclusive").and_then(Value::as_bool).unwrap_or(false);
        let code = inner
            .and_then(|d| d.pointer("/error/code").or_else(|| d.get("code")))
            .or_else(|| r.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let err = inner
            .and_then(|d| d.get("error"))
            .filter(|v| !v.is_null())
            .or_else(|| r.get("error"))
            .and_then(|v| {
                v.as_str()
                    .or_else(|| v.get("message").and_then(Value::as_str))
                    .or_else(|| v.get("code").and_then(Value::as_str))
            })
            .unwrap_or("");
        let text: String = format!("{code} {err}").trim().chars().take(512).collect();
        let lower = text.to_ascii_lowercase();

        let result = if ok && !inconclusive {
            "alive"
        } else if inconclusive {
            "inconclusive"
        } else if method == "refresh"
            && (lower.contains("invalid_grant")
                || lower.contains("revoked")
                || lower.contains("refresh_token"))
        {
            if exclusive { "dead" } else { "inconclusive" }
        } else if method == "probe" && !reason.is_empty() {
            let needle = reason
                .strip_prefix("oauth_")
                .unwrap_or(reason)
                .to_ascii_lowercase();
            let death_match = lower.contains(&needle)
                || lower.contains("account_disabled")
                || lower.contains("account_suspended")
                || lower.contains("permanent_ban")
                || lower.contains("organization_disabled")
                || lower.contains("invalid_grant")
                || lower.contains("revoked");
            if death_match { "dead" } else { "inconclusive" }
        } else {
            "inconclusive"
        };

        let mut out = json!({
            "method": method,
            "result": result,
            "done_at": done_at,
            "detail": if text.is_empty() { Value::Null } else { json!(text) },
        });
        if result == "dead"
            && let Some(m) = out.as_object_mut()
        {
            // P1-D: Derive `death_level` STRICTLY from the FRESH upstream signal (`lower`),
            // NEVER inheriting an older `account_disabled` quarantine reason when the fresh
            // probe/refresh only reported a token-level `invalid_grant` or `revoked`!
            let fresh_account_level = is_account_level_reason(&lower)
                || lower.contains("not allowed for this organization");
            let level = if fresh_account_level {
                "account"
            } else {
                "token"
            };
            m.insert("death_level".into(), json!(level));
        }
        out
    }

    /// Commit a `quarantined -> active` release INSIDE the shared `SlotLifecycle` executor
    /// (`P1-4 / P1-H`), re-verifying that the slot is still `quarantined` (NOT `retiring`!) and
    /// its lifecycle generation (`lifecycle.since`) has not changed since the probe started.
    async fn release_quarantined_locked(
        &self,
        id: &str,
        expected_since: Option<&str>,
        reason: &str,
        actor: &str,
        recheck: &Value,
    ) -> Value {
        let now = self.now_ms();
        let now_iso = vm2_panel::jscompat_local::iso_from_ms(now);
        let commit = self
            .lifecycle
            .run_exclusive_op(id, || async {
                let Some(fresh) = self.read_vm(id) else {
                    return Err(json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" }));
                };
                if is_retiring(&fresh) {
                    return Err(json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot entered retirement during recheck" }));
                }
                if !is_quarantined(&fresh) {
                    return Err(json!({ "ok": false, "status": 409, "code": "not_quarantined", "error": "slot is no longer quarantined" }));
                }
                let fresh_since = fresh.pointer("/lifecycle/since").and_then(Value::as_str);
                if fresh_since != expected_since {
                    return Err(json!({
                        "ok": false,
                        "status": 409,
                        "code": "lifecycle_changed",
                        "error": "slot lifecycle generation changed during recheck",
                    }));
                }
                let lc_val = json!({
                    "state": "active",
                    "since": now_iso,
                    "reason": reason,
                    "actor": actor,
                    "recheck": Value::Null,
                    "evidence": fresh.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
                });
                let lc_js = from_serde(&lc_val);
                // P0 (N1): Clear ONLY the quarantine restriction (`apply_clear_unschedulable`),
                // matching `Node/vm/slot-judge.mjs:362` and `Node/pool/schedule-state.mjs:258`.
                // NEVER touch independent operator `schedule_off` / `schedule_off_reason`!
                // P1-5 (N2): Fail closed if atomic persistence fails or record disappears!
                self.patch_vm_checked(id, |rec| {
                    rec.set("lifecycle", lc_js.clone());
                    let _ = apply_clear_unschedulable(rec, "lifecycle", now);
                    Patch::Mutated
                })?;
                Ok(lc_val)
            })
            .await;
        let lc_val = match commit {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return e,
            Err(e) => {
                return json!({ "ok": false, "status": 409, "code": "slot_busy", "error": e.to_string() });
            }
        };
        self.runtime.unrest_node(id).await;
        self.runtime
            .record_event(json!({
                "slotId": id,
                "eventType": "lifecycle_active",
                "actor": actor,
                "reason": reason,
                "meta": { "from": "quarantined", "to": "active", "recheck": recheck },
            }))
            .await;
        json!({ "ok": true, "lifecycle": lc_val, "recheck": recheck })
    }

    /// Restore a quarantined slot back to active (`slot-judge.mjs:667-677`).
    /// Requires a passing recheck (`result == "alive"`, or manual quarantine with `result != "dead"`);
    /// returns 409 `recheck_failed` without mutating scheduling state when recheck fails.
    /// Commits the state transition inside the shared `SlotLifecycle` executor with state and
    /// generation verification so a concurrent retirement can never be overwritten (`P1-4 / P1-H`).
    pub async fn restore(&self, id: &str, actor: &str, dry_run: bool) -> Value {
        let Some(vm) = self.read_vm(id) else {
            return json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" });
        };
        if is_retiring(&vm) {
            return json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot is retiring" });
        }
        if !is_quarantined(&vm) {
            return json!({ "ok": false, "status": 409, "code": "not_quarantined", "error": "slot is not quarantined" });
        }
        let expected_since = vm
            .pointer("/lifecycle/since")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let manual = is_manual_quarantine(&vm);
        let recheck = self.recheck(&vm).await;
        let result = recheck
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("inconclusive");
        if result != "alive" && !(manual && result != "dead") {
            return json!({
                "ok": false,
                "status": 409,
                "code": "recheck_failed",
                "error": "slot recheck failed; quarantine retained",
                "recheck": recheck,
            });
        }
        if dry_run {
            return json!({ "ok": true, "dry_run": true, "recheck": recheck });
        }
        self.release_quarantined_locked(
            id,
            expected_since.as_deref(),
            "operator_restore",
            actor,
            &recheck,
        )
        .await
    }

    /// Build a row for `/api/panel/lifecycle/slots` and `/api/panel/lifecycle/slots/:id`.
    pub fn slot_row(
        &self,
        vm: &Value,
        live: Option<&Value>,
        include_evidence: bool,
        unavailable_since: &HashMap<String, i64>,
    ) -> Value {
        let id = str_at(vm, "/id");
        let lc = lifecycle_view(vm).unwrap_or_else(|| json!({ "state": "active", "since": null }));
        let verdict = classify_slot(vm, live);
        let avail = slot_availability(vm, live);
        let since_iso = if !avail.available {
            unavailable_since
                .get(&id)
                .map(|&ms| vm2_panel::jscompat_local::iso_from_ms(ms))
        } else {
            None
        };
        let is_codex = vm.get("platform").and_then(Value::as_str) == Some("openai")
            || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true);
        let mut row = Map::new();
        row.insert("id".into(), json!(id));
        row.insert(
            "name".into(),
            vm.get("display_name")
                .or_else(|| vm.get("name"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        row.insert(
            "slot_code".into(),
            vm.get("slot_code").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "provider".into(),
            json!(if is_codex { "openai" } else { "anthropic" }),
        );
        row.insert(
            "email".into(),
            vm.pointer("/claude/email")
                .or_else(|| vm.pointer("/codex/email"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        row.insert(
            "owner_user_id".into(),
            vm.get("owner_user_id").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "status".into(),
            vm.get("status").cloned().unwrap_or(Value::Null),
        );
        row.insert(
            "schedule_off".into(),
            json!(vm.get("schedule_off").and_then(Value::as_bool) == Some(true)),
        );
        row.insert(
            "unschedulable".into(),
            match vm.get("unschedulable").and_then(Value::as_object) {
                Some(u) => json!({
                    "reason": u.get("reason").cloned().unwrap_or(Value::Null),
                    "at": u.get("at").cloned().unwrap_or(Value::Null),
                }),
                None => Value::Null,
            },
        );
        row.insert(
            "hold".into(),
            match vm.get("schedule_hold").and_then(Value::as_object) {
                Some(h) => json!({ "reason": h.get("reason").cloned().unwrap_or(Value::Null) }),
                None => Value::Null,
            },
        );
        row.insert(
            "auto_stop".into(),
            match vm
                .get("auto_stop")
                .and_then(Value::as_object)
                .filter(|a| a.get("state").is_some())
            {
                Some(a) => json!({
                    "state": a.get("state").cloned().unwrap_or(Value::Null),
                    "due_at": a.get("due_at").cloned().unwrap_or(Value::Null),
                }),
                None => Value::Null,
            },
        );
        row.insert("lifecycle".into(), lc);
        row.insert("class".into(), json!(verdict.class));
        row.insert(
            "availability".into(),
            json!({
                "available": avail.available,
                "reasons": avail.reasons,
                "unavailable_since": since_iso,
            }),
        );
        if include_evidence {
            row.insert(
                "evidence".into(),
                vm.pointer("/lifecycle/evidence")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            row.insert("verdict".into(), verdict.to_json());
        }
        Value::Object(row)
    }

    /// Execute one judge scan tick (respects `settings['slot_lifecycle']` safety gates!).
    ///
    /// Safety (`P0 / N1` + `P1-6 / N2`):
    /// - Guarded by [`RunningGuard`] so timeout/cancellation never leaves `running = true`.
    /// - Respects `enabled: false` / `judge.enabled: false`, `lifecycle.review`, and BOTH manual
    ///   quarantine formats (`manual: true` AND Node's `manual: { by, at, note }`).
    /// - Requires a valid finite `recheck.due_at` (`recheck: null` is NEVER due).
    /// - Caps upstream probes/refreshes to `MAX_CHECKS_PER_TICK` (10) and runs at most ONE probe
    ///   per decision (reusing the recheck result when releasing an alive slot).
    pub async fn run_once(&self) -> Value {
        if self
            .running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return self.stats();
        }
        let running_guard = RunningGuard(&self.running);
        let started = self.now_ms();
        // P1-7 (N4): Distinguish missing setting (`Ok(None)`) from transient read failure (`Err`):
        // NEVER default a failed settings read to `{}` (where `enabled` defaults true)!
        let cfg = match self.lifecycle_config().await {
            Ok(c) => c,
            Err(err) => {
                let msg = format!("lifecycle_config_read_failed: {err}");
                tracing::warn!(error = %err, "[slot-judge] skipping tick fail-closed on settings read failure");
                {
                    let mut g = self.inner.lock();
                    g.last_error = Some(msg);
                    g.last_error_count = 1;
                }
                drop(running_guard);
                return self.stats();
            }
        };
        // Respect Node's `settings().enabled` (`slot-judge.mjs:262,612`): either top-level
        // `enabled: false` or `judge.enabled: false` disables background judge ticks.
        let top_enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        let judge_enabled = cfg
            .pointer("/judge/enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if !top_enabled || !judge_enabled {
            {
                let mut g = self.inner.lock();
                g.last_error = None;
                g.last_error_count = 0;
            }
            drop(running_guard);
            return self.stats();
        }
        let mut tick_error: Option<String> = None;
        let auto_quarantine = cfg
            .pointer("/judge/auto_quarantine")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let auto_retire_mode = cfg
            .pointer("/judge/auto_retire")
            .or_else(|| cfg.get("auto_retire"))
            .and_then(Value::as_str)
            .unwrap_or("off")
            .to_owned();
        let grace_days = cfg
            .pointer("/judge/quarantine_grace_days")
            .or_else(|| cfg.get("quarantine_grace_days"))
            .and_then(Value::as_i64)
            .filter(|&d| d >= 1)
            .unwrap_or(GRACE_DAYS_DEFAULT);
        let grace_ms = grace_days.saturating_mul(DAY_MS);

        let live = self.runtime.live_nodes().await;
        let ids: Vec<String> =
            vm2_slot::vm_file::scan_vm_records(&self.lifecycle.deps.store.vms_dir())
                .0
                .into_iter()
                .map(|(id, _)| id)
                .filter(|id| !id.starts_with("gemini-") && !id.starts_with("gemini:"))
                .collect();
        let total = ids.len();
        let mut class_counts: Map<String, Value> = Map::new();
        let mut check_budget: usize = MAX_CHECKS_PER_TICK;
        let mut tick_errors: u64 = 0;

        for id in &ids {
            let Some(vm) = self.read_vm(id) else {
                continue;
            };
            let live_node = live.get(id);
            let avail = slot_availability(&vm, live_node);
            let verdict = classify_slot(&vm, live_node);
            let c = class_counts
                .entry(verdict.class.to_owned())
                .or_insert_with(|| json!(0));
            *c = json!(c.as_u64().unwrap_or(0) + 1);

            {
                let mut g = self.inner.lock();
                if avail.available {
                    g.unavailable_since.remove(id);
                } else {
                    g.unavailable_since.entry(id.clone()).or_insert(started);
                }
            }

            if verdict.class == "terminal"
                && !is_quarantined(&vm)
                && !is_retiring(&vm)
                && !is_manual_quarantine(&vm)
                && !has_review_flag(&vm)
            {
                let tripped = self.record_incident_and_check_breaker(total, started);
                if !tripped && auto_quarantine {
                    let expected_since = vm
                        .pointer("/lifecycle/since")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let q_res = self
                        .auto_quarantine_if_eligible(
                            id,
                            expected_since.as_deref(),
                            live_node,
                            verdict.reason.as_deref().unwrap_or("terminal"),
                            verdict.detail.as_deref(),
                        )
                        .await;
                    if q_res.get("ok").and_then(Value::as_bool) != Some(true)
                        && q_res.get("skipped").and_then(Value::as_bool) != Some(true)
                    {
                        let err_s = q_res
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("auto_quarantine_failed");
                        tracing::warn!(slot = %id, error = %err_s, "[slot-judge] automatic quarantine failed");
                        tick_errors += 1;
                        tick_error = Some(format!("{id}: auto_quarantine: {err_s}"));
                    }
                }
                continue;
            }

            // P0 (N1) + P1-D + P1-6 (N2): Quarantined slot evaluation matching
            // `slot-judge.mjs:385-434` 1:1:
            // - Skip slots flagged with `lifecycle.review` (`slot-judge.mjs:387`).
            // - Recognize BOTH `manual: true` AND Node's `manual: { by, at, note }` so manual
            //   quarantines are NEVER auto-released!
            // - Require a valid finite `recheck.due_at` (`recheck: null` or missing `due_at` is
            //   NEVER due!).
            // - Enforce `MAX_CHECKS_PER_TICK` (10) and run at most ONE probe per decision.
            if is_quarantined(&vm) && !is_retiring(&vm) {
                if has_review_flag(&vm) {
                    continue;
                }
                let manual = is_manual_quarantine(&vm);
                let has_done = vm
                    .pointer("/lifecycle/recheck/done_at")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                let due_ms = vm
                    .pointer("/lifecycle/recheck/due_at")
                    .and_then(Value::as_str)
                    .and_then(vm2_panel::jscompat_local::parse_iso_ms);
                // Strictly require finite `due_ms` (`Some(d)`) AND `started >= d`!
                let recheck_due = !manual && !has_done && due_ms.is_some_and(|d| started >= d);
                if recheck_due {
                    if check_budget == 0 {
                        continue;
                    }
                    check_budget -= 1;
                    let expected_since = vm
                        .pointer("/lifecycle/since")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let res = self.recheck(&vm).await;
                    let res_str = res
                        .get("result")
                        .and_then(Value::as_str)
                        .unwrap_or("inconclusive");
                    if res_str == "alive" {
                        // Single probe per decision: commit release directly with `res` inside the
                        // shared slot executor (do NOT call `self.restore` which probes again!).
                        let rel = self
                            .release_quarantined_locked(
                                id,
                                expected_since.as_deref(),
                                "recheck_alive",
                                "slot-judge",
                                &res,
                            )
                            .await;
                        if rel.get("ok").and_then(Value::as_bool) != Some(true) {
                            let is_stale_skip = matches!(
                                rel.get("code").and_then(Value::as_str),
                                Some(
                                    "not_quarantined"
                                        | "slot_retiring"
                                        | "lifecycle_changed"
                                        | "vm_not_found"
                                )
                            );
                            if !is_stale_skip {
                                let err_s = rel
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("release_failed");
                                tracing::warn!(slot = %id, error = %err_s, "[slot-judge] background release failed");
                                tick_errors += 1;
                                tick_error = Some(format!("{id}: {err_s}"));
                            }
                        }
                        continue;
                    }
                    let existing_due = vm.pointer("/lifecycle/recheck/due_at").cloned();
                    let mut merged_recheck = res.as_object().cloned().unwrap_or_default();
                    if let Some(d) = existing_due {
                        merged_recheck.entry("due_at".to_owned()).or_insert(d);
                    }
                    let merged_val = Value::Object(merged_recheck);
                    let patch_out = self
                        .lifecycle
                        .run_exclusive_op(id, || async {
                            let Some(fresh) = self.read_vm(id) else {
                                return Ok(());
                            };
                            if !is_quarantined(&fresh) || is_retiring(&fresh) {
                                return Ok(());
                            }
                            if fresh.pointer("/lifecycle/since").and_then(Value::as_str)
                                != expected_since.as_deref()
                            {
                                return Ok(());
                            }
                            self.patch_vm_checked(id, |rec| {
                                let mut cur = to_serde(&JsValue::Object(rec.clone()));
                                if let Some(lc_obj) =
                                    cur.get_mut("lifecycle").and_then(Value::as_object_mut)
                                {
                                    lc_obj.insert("recheck".into(), merged_val.clone());
                                }
                                if let JsValue::Object(updated) = from_serde(&cur)
                                    && let Some(lc_js) = updated.get("lifecycle").cloned()
                                {
                                    rec.set("lifecycle", lc_js);
                                }
                                Patch::Mutated
                            })
                        })
                        .await;
                    match patch_out {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            let err_s = e
                                .get("error")
                                .and_then(Value::as_str)
                                .unwrap_or("recheck_persist_failed");
                            tracing::warn!(slot = %id, error = %err_s, "[slot-judge] background recheck persist failed");
                            tick_errors += 1;
                            tick_error = Some(format!("{id}: {err_s}"));
                        }
                        Err(exec_err) => {
                            tracing::warn!(slot = %id, error = %exec_err, "[slot-judge] background recheck executor error");
                            tick_errors += 1;
                            tick_error = Some(format!("{id}: recheck_executor: {exec_err}"));
                        }
                    }
                    continue;
                }
            }

            // P1-5 / P1-D: Match mounted `2.0.214-slot-lifecycle/vm/slot-judge.mjs:417-433` 1:1.
            if is_quarantined(&vm)
                && !is_retiring(&vm)
                && !is_manual_quarantine(&vm)
                && !has_review_flag(&vm)
                && auto_retire_mode == "account_level"
                && !self.breaker_tripped()
                && let Some(retirer) = self.retirer.as_ref()
            {
                let death_level = vm
                    .pointer("/lifecycle/recheck/death_level")
                    .and_then(Value::as_str);
                let since_ms = vm
                    .pointer("/lifecycle/since")
                    .and_then(Value::as_str)
                    .and_then(vm2_panel::jscompat_local::parse_iso_ms);
                let past_grace = since_ms.is_some_and(|s| started - s >= grace_ms);
                if death_level != Some("account") || !past_grace {
                    continue;
                }
                let recent_count = {
                    let mut g = self.inner.lock();
                    let cutoff = started - HOUR_MS;
                    while g.auto_retired_ts.front().is_some_and(|&t| t < cutoff) {
                        g.auto_retired_ts.pop_front();
                    }
                    g.auto_retired_ts.len()
                };
                if recent_count >= RETIRE_MAX_PER_HOUR || check_budget == 0 {
                    continue;
                }
                check_budget -= 1;
                let expected_since_str = vm
                    .pointer("/lifecycle/since")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let fresh_vm = self.read_vm(id).unwrap_or_else(|| vm.clone());
                let recheck = self.recheck_fresh(&fresh_vm).await;
                let recheck_res = recheck
                    .get("result")
                    .and_then(Value::as_str)
                    .unwrap_or("inconclusive");
                let recheck_level = recheck
                    .get("death_level")
                    .and_then(Value::as_str)
                    .unwrap_or("token");
                if recheck_res == "dead"
                    && recheck_level == "account"
                    && let Some(ref exp_since) = expected_since_str
                {
                    // P1-6 (N3): Revalidate the EXACT same quarantine generation (`since`),
                    // non-manual/non-review status, and account-level eligibility INSIDE the
                    // shared slot executor right before calling `begin_locked`!
                    let out = retirer
                        .begin_if_auto_retire_eligible(
                            id,
                            exp_since,
                            RetireOptions {
                                actor: "slot-judge".into(),
                                source: "auto_retire".into(),
                                force: false,
                                skip_drain: false,
                                drain_timeout_sec: 15,
                            },
                        )
                        .await;
                    if out.ok {
                        self.inner.lock().auto_retired_ts.push_back(started);
                    } else {
                        let is_stale_skip = matches!(
                            out.code.as_deref(),
                            Some(
                                "auto_retire_not_quarantined"
                                    | "auto_retire_generation_changed"
                                    | "auto_retire_manual_or_review"
                                    | "auto_retire_not_account_level"
                                    | "slot_retiring"
                                    | "vm_not_found"
                            )
                        );
                        if !is_stale_skip {
                            let err_s = out
                                .error
                                .clone()
                                .or_else(|| out.code.clone())
                                .unwrap_or_else(|| "auto_retire_failed".to_owned());
                            tracing::warn!(slot = %id, error = %err_s, "[slot-judge] automatic retirement failed");
                            tick_errors += 1;
                            tick_error = Some(format!("{id}: auto_retire: {err_s}"));
                        }
                    }
                } else {
                    self.runtime
                        .record_event(json!({
                            "slotId": id,
                            "eventType": "auto_retire_skipped",
                            "actor": "slot-judge",
                            "reason": format!("recheck_{recheck_res}_{recheck_level}"),
                            "meta": { "recheck": recheck },
                        }))
                        .await;
                }
            }
        }

        let elapsed = (self.now_ms() - started).max(0) as u64;
        {
            let mut g = self.inner.lock();
            g.last_run_at = Some(vm2_panel::jscompat_local::iso_from_ms(self.now_ms()));
            g.last_tick_ms = elapsed;
            g.total_runs += 1;
            g.last_counts = class_counts;
            g.last_error = tick_error;
            g.last_error_count = tick_errors;
        }
        // P2-3 (N6): Drop `running_guard` BEFORE capturing completion `stats()` so
        // `run_once().await["running"]` is `false`!
        drop(running_guard);
        self.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_slot_identifies_terminal_and_control_lock_and_healthy() {
        let healthy = json!({
            "id": "vm-1",
            "status": "running",
            "claude": { "email": "a@b.com", "has_access": true }
        });
        assert_eq!(classify_slot(&healthy, None).class, "healthy");

        let banned = json!({
            "id": "vm-2",
            "status": "running",
            "unschedulable": { "reason": "permanent_ban" },
            "claude": { "email": "b@b.com", "has_access": true }
        });
        let v = classify_slot(&banned, None);
        assert_eq!(v.class, "terminal");
        assert!(v.terminal_account_level);

        let off = json!({
            "id": "vm-3",
            "status": "stopped",
            "schedule_off": true,
            "claude": { "email": "c@b.com", "has_access": true }
        });
        assert_eq!(classify_slot(&off, None).class, "control_lock");
    }

    #[tokio::test]
    async fn p1_4_restore_rejects_failed_probe_with_409_and_persists_events() {
        use std::sync::atomic::AtomicBool;
        use vm2_panel::store::MemorySettings;

        struct StubJudgeRt {
            probe_ok: AtomicBool,
            events: Mutex<Vec<Value>>,
        }
        #[async_trait]
        impl SlotJudgeRuntime for StubJudgeRt {
            async fn live_nodes(&self) -> HashMap<String, Value> {
                HashMap::new()
            }
            async fn unrest_node(&self, _vm_id: &str) {}
            async fn probe_slot(&self, vm_id: &str) -> Value {
                if self.probe_ok.load(Ordering::Acquire) {
                    json!({ "ok": true, "slot_id": vm_id })
                } else {
                    json!({ "ok": false, "code": "account_disabled", "error": "account disabled", "slot_id": vm_id })
                }
            }
            async fn refresh_slot(&self, vm_id: &str) -> Value {
                json!({ "ok": false, "code": "invalid_grant", "exclusive": true, "slot_id": vm_id })
            }
            async fn record_event(&self, event: Value) {
                self.events.lock().push(event);
            }
        }

        let tmp = std::env::temp_dir().join(format!("vm2-judge-p1-4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let vms = tmp.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::write(
            vms.join("vm-q1.json"),
            serde_json::to_string_pretty(&json!({
                "id": "vm-q1",
                "status": "running",
                "claude": { "email": "q1@example.com", "authenticated": true }
            }))
            .unwrap(),
        )
        .unwrap();

        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let rt = Arc::new(StubJudgeRt {
            probe_ok: AtomicBool::new(false),
            events: Mutex::new(Vec::new()),
        });
        let judge = SlotJudge::new(lc, Arc::new(MemorySettings::default()), rt.clone(), None);

        // Quarantine slot (automated non-manual quarantine with account_disabled).
        let q = judge
            .quarantine_with_mode("vm-q1", "slot-judge", "account_disabled", None, false)
            .await;
        assert_eq!(q["ok"], json!(true));
        assert_eq!(rt.events.lock().len(), 1);
        assert_eq!(
            rt.events.lock()[0]["eventType"],
            json!("lifecycle_quarantined")
        );

        // Restore with failing upstream probe MUST return 409 recheck_failed and KEEP quarantine!
        let fail_res = judge.restore("vm-q1", "op", false).await;
        assert_eq!(fail_res["ok"], json!(false));
        assert_eq!(fail_res["status"], json!(409));
        assert_eq!(fail_res["code"], json!("recheck_failed"));
        let vm_after_fail = judge.read_vm("vm-q1").unwrap();
        assert!(
            is_quarantined(&vm_after_fail),
            "slot must remain quarantined on failed probe"
        );

        // Once upstream probe passes, restore transitions to active and records lifecycle_active event!
        rt.probe_ok.store(true, Ordering::Release);
        let ok_res = judge.restore("vm-q1", "op", false).await;
        assert_eq!(ok_res["ok"], json!(true));
        let vm_after_ok = judge.read_vm("vm-q1").unwrap();
        assert!(!is_quarantined(&vm_after_ok));
        assert_eq!(rt.events.lock().len(), 2);
        assert_eq!(rt.events.lock()[1]["eventType"], json!("lifecycle_active"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_e_nested_probe_failure_and_auto_retire_pre_retire_recheck() {
        use std::path::PathBuf;
        use vm2_panel::store::MemorySettings;
        struct RawProbeJudgeRt {
            probe_response: Mutex<Value>,
            events: Mutex<Vec<Value>>,
        }
        #[async_trait]
        impl SlotJudgeRuntime for RawProbeJudgeRt {
            async fn live_nodes(&self) -> HashMap<String, Value> {
                HashMap::new()
            }
            async fn unrest_node(&self, _vm_id: &str) {}
            async fn probe_slot(&self, _vm_id: &str) -> Value {
                self.probe_response.lock().clone()
            }
            async fn refresh_slot(&self, _vm_id: &str) -> Value {
                json!({ "ok": false, "exclusive": true, "code": "invalid_grant" })
            }
            async fn record_event(&self, event: Value) {
                self.events.lock().push(event);
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-judge-p1e-{}-{}",
            std::process::id(),
            vm2_panel::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let _ = std::fs::create_dir_all(tmp.join("data"));
        std::fs::write(
            tmp.join("vms/vm-p1e.json"),
            serde_json::to_string(&json!({
                "id": "vm-p1e",
                "status": "running",
                "unschedulable": { "reason": "account_disabled" },
                "claude": { "email": "p1e@example.com", "authenticated": true }
            }))
            .unwrap(),
        )
        .unwrap();

        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let settings = Arc::new(MemorySettings::default());
        settings
            .set(
                "slot_lifecycle",
                &json!({ "judge": { "auto_quarantine": false, "auto_retire": "account_level" } }),
                "2026-01-01T00:00:00Z",
            )
            .await
            .unwrap();

        // Raw `probe_one` nested envelope: outer ok:true, inner data.ok:false -> MUST NOT be alive!
        let rt = Arc::new(RawProbeJudgeRt {
            probe_response: Mutex::new(json!({
                "ok": true,
                "data": { "ok": false, "error": "401 account_disabled", "via": "oauth-api" }
            })),
            events: Mutex::new(Vec::new()),
        });
        let judge = SlotJudge::new(lc.clone(), settings.clone(), rt.clone(), None);
        let _ = judge
            .quarantine_with_mode("vm-p1e", "slot-judge", "account_disabled", None, false)
            .await;
        let res_nested_fail = judge.restore("vm-p1e", "op", false).await;
        assert_eq!(res_nested_fail["status"], json!(409));
        assert_eq!(res_nested_fail["code"], json!("recheck_failed"));

        // Rate-limited / passive probe -> MUST be inconclusive and MUST block restore (409)!
        *rt.probe_response.lock() = json!({
            "ok": true,
            "data": { "ok": true, "rate_limited": true, "via": "passive-headers" }
        });
        let res_rl = judge.restore("vm-p1e", "op", false).await;
        assert_eq!(res_rl["status"], json!(409));
        assert_eq!(res_rl["recheck"]["result"], json!("inconclusive"));

        // Reset slot back to active + terminal `account_disabled`, seed 9 healthy peer slots so
        // the fleet breaker does not trip on a single terminal slot, wire a stub retirer, and
        // prove `run_once` skips auto_retire when pre-retire recheck is inconclusive!
        for i in 1..=9 {
            std::fs::write(
                tmp.join(format!("vms/vm-healthy-{i}.json")),
                serde_json::to_string(&json!({
                    "id": format!("vm-healthy-{i}"),
                    "status": "running",
                    "claude": { "email": format!("h{i}@example.com"), "authenticated": true }
                }))
                .unwrap(),
            )
            .unwrap();
        }
        struct NoopRetireRt(PathBuf);
        #[async_trait]
        impl crate::slot_retire::SlotRetireRuntime for NoopRetireRt {
            fn project_root(&self) -> PathBuf {
                self.0.clone()
            }
            fn data_dir(&self) -> PathBuf {
                self.0.join("data")
            }
            fn active_vm_id(&self) -> Option<String> {
                None
            }
            fn proxy_row(&self, _id: &str) -> Option<Value> {
                None
            }
            async fn wait_drain(&self, _id: &str, _ms: u64) -> (bool, u64) {
                (true, 0)
            }
            async fn export_package(&self, _id: &str) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn teardown_slot(
                &self,
                _id: &str,
                _vm: &Value,
                _f: bool,
            ) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn release_proxy(
                &self,
                _id: &str,
                _vm: &Value,
                _o: bool,
            ) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn remove_slot_files(&self, _id: &str, _a: &str) -> Result<Value, String> {
                Ok(json!({}))
            }
            async fn delete_vm_db(&self, _id: &str) -> Result<(), String> {
                Ok(())
            }
            async fn cleanup_after_retire(&self, _id: &str, _vm: &Value) {}
            async fn record_event(&self, _ev: Value) {}
        }
        // P1-5: Verify ALL Node account-level auto-retire gates:
        //   (a) stored `oauth_revoked` + exclusive `invalid_grant` MUST NOT enter retirement;
        //   (b) unconfirmed account-level quarantine (no `death_level: "account"`) MUST NOT retire;
        //   (c) within grace period (`since` < 7 days ago) MUST NOT retire;
        //   (d) past grace period + inconclusive fresh probe MUST NOT retire;
        //   (e) past grace period + confirmed account-level fresh probe enters retirement;
        //   (f) hourly cap (`RETIRE_MAX_PER_HOUR = 6`) blocks the 7th eligible slot!
        let old_since = vm2_panel::jscompat_local::iso_from_ms(
            vm2_panel::jscompat_local::now_ms() - 8 * DAY_MS,
        );
        let recent_since = vm2_panel::jscompat_local::iso_from_ms(
            vm2_panel::jscompat_local::now_ms() - 2 * DAY_MS,
        );

        // (a) Token-level `oauth_revoked` + stored `exclusive: true` `invalid_grant` past grace:
        std::fs::write(
            tmp.join("vms/vm-token-revoked.json"),
            serde_json::to_string(&json!({
                "id": "vm-token-revoked",
                "status": "running",
                "unschedulable": { "reason": "oauth_revoked" },
                "claude": {
                    "email": "tok@example.com",
                    "authenticated": true,
                    "refresh_error": "invalid_grant",
                    "refresh_error_detail": { "exclusive": true, "code": "invalid_grant" }
                },
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_since,
                    "reason": "oauth_revoked",
                    "recheck": { "result": "dead", "death_level": "token", "done_at": old_since }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let v_tok = classify_slot(&judge.read_vm("vm-token-revoked").unwrap(), None);
        assert!(
            !v_tok.terminal_account_level,
            "oauth_revoked + exclusive invalid_grant must NOT qualify as terminal_account_level"
        );

        // (b) Account-level quarantine WITHOUT `recheck.death_level == "account"`:
        std::fs::write(
            tmp.join("vms/vm-unconfirmed.json"),
            serde_json::to_string(&json!({
                "id": "vm-unconfirmed",
                "status": "running",
                "unschedulable": { "reason": "account_disabled" },
                "claude": { "email": "u@example.com", "authenticated": true },
                "lifecycle": { "state": "quarantined", "since": old_since, "reason": "account_disabled" }
            }))
            .unwrap(),
        )
        .unwrap();

        // (c) Account-level confirmed quarantine STILL WITHIN grace period (2d < 7d):
        std::fs::write(
            tmp.join("vms/vm-in-grace.json"),
            serde_json::to_string(&json!({
                "id": "vm-in-grace",
                "status": "running",
                "unschedulable": { "reason": "account_disabled" },
                "claude": { "email": "g@example.com", "authenticated": true },
                "lifecycle": {
                    "state": "quarantined",
                    "since": recent_since,
                    "reason": "account_disabled",
                    "recheck": { "result": "dead", "death_level": "account", "done_at": recent_since }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // (d/e) Account-level confirmed quarantine PAST grace period (8d >= 7d):
        std::fs::write(
            tmp.join("vms/vm-p1e.json"),
            serde_json::to_string(&json!({
                "id": "vm-p1e",
                "status": "running",
                "unschedulable": { "reason": "account_disabled" },
                "claude": { "email": "p1e@example.com", "authenticated": true },
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_since,
                    "reason": "account_disabled",
                    "recheck": { "result": "dead", "death_level": "account", "done_at": old_since }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let retirer = Arc::new(SlotRetirer::new(
            lc.clone(),
            Arc::new(NoopRetireRt(tmp.clone())),
        ));
        let judge_auto = SlotJudge::new(lc, settings, rt.clone(), Some(retirer));
        // Still rate-limited/inconclusive -> MUST NOT begin retirement on any slot!
        judge_auto.run_once().await;
        assert!(!is_retiring(&judge_auto.read_vm("vm-p1e").unwrap()));
        assert!(!is_retiring(
            &judge_auto.read_vm("vm-token-revoked").unwrap()
        ));
        assert!(!is_retiring(&judge_auto.read_vm("vm-unconfirmed").unwrap()));
        assert!(!is_retiring(&judge_auto.read_vm("vm-in-grace").unwrap()));

        // Once fresh probe confirms `account_disabled` (dead), ONLY past-grace confirmed account-level slot retires!
        *rt.probe_response.lock() = json!({
            "ok": true,
            "data": { "ok": false, "error": "401 account_disabled", "via": "oauth-api" }
        });
        judge_auto.run_once().await;
        assert!(
            is_retiring(&judge_auto.read_vm("vm-p1e").unwrap()),
            "confirmed account-level slot past grace must enter retirement after fresh dead probe"
        );
        assert!(
            !is_retiring(&judge_auto.read_vm("vm-token-revoked").unwrap()),
            "token-level oauth_revoked + exclusive invalid_grant must NEVER auto-retire"
        );
        assert!(
            !is_retiring(&judge_auto.read_vm("vm-unconfirmed").unwrap()),
            "unconfirmed quarantined slot must NOT auto-retire"
        );
        assert!(
            !is_retiring(&judge_auto.read_vm("vm-in-grace").unwrap()),
            "slot within quarantine grace period must NOT auto-retire"
        );

        // (f) P1-D mixed case: older `account_disabled` quarantine WITH stored `death_level: "account"`
        // past grace, whose FRESH probe returns only token-level `invalid_grant` / `revoked` ->
        // MUST be classified `death_level: "token"` from the fresh signal and MUST NOT auto-retire!
        std::fs::write(
            tmp.join("vms/vm-mixed-signal.json"),
            serde_json::to_string(&json!({
                "id": "vm-mixed-signal",
                "status": "running",
                "unschedulable": { "reason": "account_disabled" },
                "claude": { "email": "mixed@example.com", "authenticated": true },
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_since,
                    "reason": "account_disabled",
                    "recheck": { "result": "dead", "death_level": "account", "done_at": old_since }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        *rt.probe_response.lock() = json!({
            "ok": true,
            "data": { "ok": false, "error": "401 invalid_grant token revoked", "via": "oauth-api" }
        });
        let mixed_recheck = judge_auto
            .recheck_fresh(&judge_auto.read_vm("vm-mixed-signal").unwrap())
            .await;
        assert_eq!(mixed_recheck["result"], json!("dead"));
        assert_eq!(
            mixed_recheck["death_level"],
            json!("token"),
            "P1-D: fresh token-only invalid_grant/revoked MUST NOT inherit older account_disabled level"
        );
        judge_auto.run_once().await;
        assert!(
            !is_retiring(&judge_auto.read_vm("vm-mixed-signal").unwrap()),
            "P1-D: mixed older account_disabled + fresh token-only signal must NOT enter retirement"
        );

        // (g) P1-D Rust quarantine recheck producer: Rust-created quarantine schedules `recheck.due_at`,
        // and when due, `run_once` runs recheck and persists `lifecycle.recheck` with fresh-signal `death_level`!
        std::fs::write(
            tmp.join("vms/vm-rust-quar.json"),
            serde_json::to_string(&json!({
                "id": "vm-rust-quar",
                "status": "running",
                "unschedulable": { "reason": "organization_disabled" },
                "claude": { "email": "rq@example.com", "authenticated": true }
            }))
            .unwrap(),
        )
        .unwrap();
        let q_out = judge_auto
            .quarantine_with_mode(
                "vm-rust-quar",
                "slot-judge",
                "organization_disabled",
                None,
                false,
            )
            .await;
        assert!(q_out["lifecycle"]["recheck"]["due_at"].is_string());
        // Backdate `due_at` so `run_once` executes the stored recheck producer immediately.
        let mut rq_vm = judge_auto.read_vm("vm-rust-quar").unwrap();
        rq_vm["lifecycle"]["recheck"]["due_at"] = json!(old_since);
        std::fs::write(
            tmp.join("vms/vm-rust-quar.json"),
            serde_json::to_string(&rq_vm).unwrap(),
        )
        .unwrap();
        *rt.probe_response.lock() = json!({
            "ok": true,
            "data": { "ok": false, "error": "403 organization_disabled", "via": "oauth-api" }
        });
        judge_auto.run_once().await;
        let rq_after = judge_auto.read_vm("vm-rust-quar").unwrap();
        assert_eq!(rq_after["lifecycle"]["recheck"]["result"], json!("dead"));
        assert_eq!(
            rq_after["lifecycle"]["recheck"]["death_level"],
            json!("account"),
            "P1-D: Rust quarantine flow must produce stored lifecycle.recheck metadata"
        );

        // (h) Hourly cap (`RETIRE_MAX_PER_HOUR = 6`): fill cap and confirm next eligible slot is held!
        {
            let mut g = judge_auto.inner.lock();
            let now_ts = judge_auto.now_ms();
            while g.auto_retired_ts.len() < RETIRE_MAX_PER_HOUR {
                g.auto_retired_ts.push_back(now_ts);
            }
        }
        std::fs::write(
            tmp.join("vms/vm-over-cap.json"),
            serde_json::to_string(&json!({
                "id": "vm-over-cap",
                "status": "running",
                "unschedulable": { "reason": "organization_disabled" },
                "claude": { "email": "cap@example.com", "authenticated": true },
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_since,
                    "reason": "organization_disabled",
                    "recheck": { "result": "dead", "death_level": "account", "done_at": old_since }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        judge_auto.run_once().await;
        assert!(
            !is_retiring(&judge_auto.read_vm("vm-over-cap").unwrap()),
            "hourly cap (6/hr) must block auto-retirement when already reached"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p0_n1_p1_4_p1_6_manual_quarantine_restore_race_drop_guard_and_budget() {
        use std::sync::atomic::AtomicUsize;

        struct GateProbeRuntime {
            probe_calls: AtomicUsize,
            unrest_calls: AtomicUsize,
            gate_entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            gate_release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }

        #[async_trait]
        impl SlotJudgeRuntime for GateProbeRuntime {
            async fn live_nodes(&self) -> HashMap<String, Value> {
                HashMap::new()
            }
            async fn probe_slot(&self, _vm_id: &str) -> Value {
                self.probe_calls.fetch_add(1, Ordering::AcqRel);
                if let Some(tx) = self.gate_entered.lock().take() {
                    let _ = tx.send(());
                }
                let rx = self.gate_release.lock().await.take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                json!({ "ok": true, "data": { "ok": true, "via": "oauth-api" } })
            }
            async fn refresh_slot(&self, _vm_id: &str) -> Value {
                json!({ "ok": true })
            }
            async fn unrest_node(&self, _vm_id: &str) {
                self.unrest_calls.fetch_add(1, Ordering::AcqRel);
            }
            async fn record_event(&self, _event: Value) {}
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-judge-r5-{}-{}",
            std::process::id(),
            vm2_panel::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let settings = Arc::new(vm2_panel::store::MemorySettings::new());
        // Exact claudeify production setting!
        settings
            .set(
                "slot_lifecycle",
                &json!({ "reconcile": { "autofix": { "A2_full": false } } }),
                "2026-01-01T00:00:00Z",
            )
            .await
            .unwrap();

        let rt = Arc::new(GateProbeRuntime {
            probe_calls: AtomicUsize::new(0),
            unrest_calls: AtomicUsize::new(0),
            gate_entered: Mutex::new(None),
            gate_release: tokio::sync::Mutex::new(None),
        });
        let judge = Arc::new(SlotJudge::new(
            lc.clone(),
            settings.clone(),
            rt.clone(),
            None,
        ));

        // 1. P0 (N1): Mounted Node-format manual quarantine (`manual: {by,at,note}`, `recheck: null`)
        // AND `review: "flapping"` slot must NEVER be probed, released, cleared, or unrested!
        let old_iso = "2025-01-01T00:00:00Z";
        std::fs::write(
            tmp.join("vms/vm-node-manual.json"),
            serde_json::to_string(&json!({
                "id": "vm-node-manual",
                "status": "running",
                "schedule_off": true,
                "unschedulable": { "reason": "quarantined", "at": old_iso },
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_iso,
                    "reason": "manual",
                    "manual": { "by": "admin", "at": old_iso, "note": "hold for audit" },
                    "recheck": null
                }
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            tmp.join("vms/vm-review-hold.json"),
            serde_json::to_string(&json!({
                "id": "vm-review-hold",
                "status": "running",
                "schedule_off": true,
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_iso,
                    "reason": "account_disabled",
                    "review": "flapping",
                    "recheck": { "due_at": old_iso }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        // Non-manual quarantined slot with `recheck: null` (missing deadline) must ALSO NEVER be due!
        std::fs::write(
            tmp.join("vms/vm-null-recheck.json"),
            serde_json::to_string(&json!({
                "id": "vm-null-recheck",
                "status": "running",
                "schedule_off": true,
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_iso,
                    "reason": "account_disabled",
                    "manual": false,
                    "recheck": null
                }
            }))
            .unwrap(),
        )
        .unwrap();

        judge.run_once().await;
        assert_eq!(
            rt.probe_calls.load(Ordering::Acquire),
            0,
            "P0/N1: Node manual quarantine, review-flagged, and recheck=null slots must NOT be probed"
        );
        assert_eq!(
            rt.unrest_calls.load(Ordering::Acquire),
            0,
            "P0/N1: must NOT call unrest_node on Node manual quarantine"
        );
        let after_manual = judge.read_vm("vm-node-manual").unwrap();
        assert_eq!(after_manual["lifecycle"]["state"], json!("quarantined"));
        assert_eq!(after_manual["schedule_off"], json!(true));
        assert!(after_manual["unschedulable"].is_object());

        // 2. P1-4 (P1-H): Starting retirement DURING a restore probe MUST cause `restore` to refuse
        // 409 `slot_retiring` inside the shared executor WITHOUT clobbering `run_id` or `schedule_off`!
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *rt.gate_entered.lock() = Some(entered_tx);
        *rt.gate_release.lock().await = Some(release_rx);
        let j_clone = Arc::clone(&judge);
        let restore_task =
            tokio::spawn(async move { j_clone.restore("vm-node-manual", "op", false).await });
        entered_rx.await.unwrap();
        // While restore's probe is in flight, slot enters retirement under the shared executor!
        let _ = lc
            .run_exclusive_op("vm-node-manual", || async {
                let _ = lc.deps.store.patch("vm-node-manual", |rec| {
                    rec.set(
                        "lifecycle",
                        from_serde(&json!({
                            "state": "retiring",
                            "since": "2026-01-02T00:00:00Z",
                            "retire": { "run_id": "run-live-999" }
                        })),
                    );
                    rec.set("schedule_off", JsValue::Bool(true));
                    Patch::Mutated
                });
            })
            .await;
        let _ = release_tx.send(());
        let restore_out = restore_task.await.unwrap();
        assert_eq!(restore_out["ok"], json!(false));
        assert_eq!(restore_out["status"], json!(409));
        assert_eq!(restore_out["code"], json!("slot_retiring"));
        let post_race = judge.read_vm("vm-node-manual").unwrap();
        assert_eq!(post_race["lifecycle"]["state"], json!("retiring"));
        assert_eq!(
            post_race["lifecycle"]["retire"]["run_id"],
            json!("run-live-999"),
            "P1-4: restore must NEVER clobber concurrent retirement run_id"
        );
        assert_eq!(post_race["schedule_off"], json!(true));

        // Clean up earlier fixtures before testing N2 drop guard & 10-check tick budget.
        for f in ["vm-node-manual", "vm-review-hold", "vm-null-recheck"] {
            let _ = std::fs::remove_file(tmp.join(format!("vms/{f}.json")));
        }

        // 3. P1-6 (N2): Mid-flight abort/drop of `run_once` MUST reset `running = false` via
        // RunningGuard so the very next tick runs cleanly!
        std::fs::write(
            tmp.join("vms/vm-abort-1.json"),
            serde_json::to_string(&json!({
                "id": "vm-abort-1",
                "status": "running",
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_iso,
                    "reason": "account_disabled",
                    "manual": false,
                    "recheck": { "due_at": old_iso }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let (entered2_tx, entered2_rx) = tokio::sync::oneshot::channel();
        let (_release2_tx, release2_rx) = tokio::sync::oneshot::channel();
        *rt.gate_entered.lock() = Some(entered2_tx);
        *rt.gate_release.lock().await = Some(release2_rx);
        let j_abort = Arc::clone(&judge);
        let tick_handle = tokio::spawn(async move { j_abort.run_once().await });
        entered2_rx.await.unwrap();
        tick_handle.abort();
        let _ = tick_handle.await;
        assert!(
            !judge.running.load(Ordering::Acquire),
            "P1-6/N2: aborting run_once mid-flight MUST release running flag via RAII Drop guard"
        );

        // 4. P1-6 (N2) + P0 (N1) + P2-3 (N6): 10-check per-tick budget, SINGLE probe per alive
        // decision, PRESERVING independent operator `schedule_off=true` + reason on release, AND
        // returning `running: false` in completion stats!
        let _ = std::fs::remove_file(tmp.join("vms/vm-abort-1.json"));
        rt.probe_calls.store(0, Ordering::Release);
        for i in 0..15 {
            std::fs::write(
                tmp.join(format!("vms/vm-due-{i:02}.json")),
                serde_json::to_string(&json!({
                    "id": format!("vm-due-{i:02}"),
                    "status": "running",
                    "schedule_off": true,
                    "schedule_off_reason": "operator_maintenance_hold",
                    "unschedulable": { "reason": "quarantined", "at": old_iso },
                    "lifecycle": {
                        "state": "quarantined",
                        "since": old_iso,
                        "reason": "account_disabled",
                        "manual": false,
                        "recheck": { "due_at": old_iso }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
        }
        let completion_stats = judge.run_once().await;
        assert_eq!(
            completion_stats["running"],
            json!(false),
            "P2-3/N6: completion stats() must report running=false"
        );
        assert_eq!(
            rt.probe_calls.load(Ordering::Acquire),
            MAX_CHECKS_PER_TICK,
            "P1-6/N2: tick must cap checks at MAX_CHECKS_PER_TICK=10 AND run only 1 probe per alive decision"
        );
        // P0 (N1): Verify released due slots cleared quarantine (`state=active`, `unschedulable`
        // cleared) while PRESERVING independent operator `schedule_off=true` + reason!
        let mut released_count = 0usize;
        for i in 0..15 {
            let v = judge.read_vm(&format!("vm-due-{i:02}")).unwrap();
            if v["lifecycle"]["state"] == json!("active") {
                released_count += 1;
                assert_eq!(
                    v["schedule_off"],
                    json!(true),
                    "P0/N1: quarantine release MUST preserve independent operator schedule_off=true"
                );
                assert_eq!(
                    v["schedule_off_reason"],
                    json!("operator_maintenance_hold"),
                    "P0/N1: quarantine release MUST preserve operator schedule_off_reason"
                );
                assert!(
                    v.get("unschedulable").is_none() || v["unschedulable"].is_null(),
                    "quarantine unschedulable restriction should be cleared"
                );
            }
        }
        assert_eq!(released_count, MAX_CHECKS_PER_TICK);

        // 5. P0 (N1) + P2-3 (N6): `enabled: false` disables background judge tick completely AND
        // returns `running: false` in stats!
        rt.probe_calls.store(0, Ordering::Release);
        settings
            .set(
                "slot_lifecycle",
                &json!({ "enabled": false }),
                "2026-01-02T00:00:00Z",
            )
            .await
            .unwrap();
        let disabled_stats = judge.run_once().await;
        assert_eq!(disabled_stats["running"], json!(false));
        assert_eq!(
            rt.probe_calls.load(Ordering::Acquire),
            0,
            "P0/N1: enabled=false must skip background judge probes"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn p1_5_p1_6_p1_7_judge_persist_fail_closed_auto_retire_revalidation_and_settings_err() {
        use std::sync::atomic::AtomicUsize;

        struct ErrSettings;
        #[async_trait]
        impl SettingsStore for ErrSettings {
            async fn get(&self, _key: &str) -> Result<Option<Value>, vm2_panel::store::StoreError> {
                Err(vm2_panel::store::StoreError::Unavailable(
                    "pg_settings_down".into(),
                ))
            }
            async fn set(
                &self,
                _key: &str,
                _value: &Value,
                _at_iso: &str,
            ) -> Result<(), vm2_panel::store::StoreError> {
                Ok(())
            }
            async fn remove(&self, _key: &str) -> Result<(), vm2_panel::store::StoreError> {
                Ok(())
            }
        }

        struct RaceRuntime {
            probe_calls: AtomicUsize,
            unrest_calls: AtomicUsize,
            events: Mutex<Vec<Value>>,
            probe_resp: Mutex<Value>,
            gate_entered: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
            gate_release: tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
        }
        #[async_trait]
        impl SlotJudgeRuntime for RaceRuntime {
            async fn live_nodes(&self) -> HashMap<String, Value> {
                HashMap::new()
            }
            async fn probe_slot(&self, _vm_id: &str) -> Value {
                self.probe_calls.fetch_add(1, Ordering::AcqRel);
                if let Some(tx) = self.gate_entered.lock().take() {
                    let _ = tx.send(());
                }
                let rx = self.gate_release.lock().await.take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                self.probe_resp.lock().clone()
            }
            async fn refresh_slot(&self, _vm_id: &str) -> Value {
                json!({ "ok": true })
            }
            async fn unrest_node(&self, _vm_id: &str) {
                self.unrest_calls.fetch_add(1, Ordering::AcqRel);
            }
            async fn record_event(&self, event: Value) {
                self.events.lock().push(event);
            }
        }

        struct DummyRetireRt(std::path::PathBuf);
        #[async_trait]
        impl crate::slot_retire::SlotRetireRuntime for DummyRetireRt {
            fn project_root(&self) -> std::path::PathBuf {
                self.0.clone()
            }
            fn data_dir(&self) -> std::path::PathBuf {
                self.0.join("data")
            }
            fn active_vm_id(&self) -> Option<String> {
                None
            }
            fn proxy_row(&self, _proxy_id: &str) -> Option<Value> {
                None
            }
            async fn wait_drain(&self, _vm_id: &str, _timeout_ms: u64) -> (bool, u64) {
                (true, 0)
            }
            async fn export_package(&self, vm_id: &str) -> Result<Value, String> {
                Ok(json!({ "vm": { "id": vm_id } }))
            }
            async fn teardown_slot(
                &self,
                _vm_id: &str,
                _vm: &Value,
                _force: bool,
            ) -> Result<Value, String> {
                Ok(json!({ "ok": true }))
            }
            async fn release_proxy(
                &self,
                _vm_id: &str,
                _vm: &Value,
                _only_if_lost: bool,
            ) -> Result<Value, String> {
                Ok(json!({ "ok": true }))
            }
            async fn remove_slot_files(&self, _vm_id: &str, _actor: &str) -> Result<Value, String> {
                Ok(json!({ "ok": true }))
            }
            async fn delete_vm_db(&self, _vm_id: &str) -> Result<(), String> {
                Ok(())
            }
            async fn cleanup_after_retire(&self, _vm_id: &str, _vm_snapshot: &Value) {}
            async fn record_event(&self, _event: Value) {}
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-judge-r6-{}-{}",
            std::process::id(),
            vm2_panel::jscompat_local::now_ms()
        ));
        let _ = std::fs::create_dir_all(tmp.join("vms"));
        let _ = std::fs::create_dir_all(tmp.join("data"));
        let lc = crate::test_support::stub_lifecycle_for_test(&tmp);
        let old_iso = "2025-01-01T00:00:00Z";

        // 1. P1-7 (N4): Settings read failure MUST skip tick fail-closed with ZERO probes/mutations
        // AND report `running: false` + non-null `last_error`!
        std::fs::write(
            tmp.join("vms/vm-err-settings.json"),
            serde_json::to_string(&json!({
                "id": "vm-err-settings",
                "status": "running",
                "lifecycle": {
                    "state": "quarantined",
                    "since": old_iso,
                    "reason": "account_disabled",
                    "manual": false,
                    "recheck": { "due_at": old_iso }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let rt_err = Arc::new(RaceRuntime {
            probe_calls: AtomicUsize::new(0),
            unrest_calls: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
            probe_resp: Mutex::new(
                json!({ "ok": true, "data": { "ok": true, "via": "oauth-api" } }),
            ),
            gate_entered: Mutex::new(None),
            gate_release: tokio::sync::Mutex::new(None),
        });
        let judge_err = SlotJudge::new(lc.clone(), Arc::new(ErrSettings), rt_err.clone(), None);
        let err_stats = judge_err.run_once().await;
        assert_eq!(err_stats["running"], json!(false));
        assert!(
            err_stats["last_error"]
                .as_str()
                .is_some_and(|s| s.contains("lifecycle_config_read_failed")),
            "P1-7/N4: settings read failure must surface in stats.last_error: {err_stats}"
        );
        assert_eq!(
            rt_err.probe_calls.load(Ordering::Acquire),
            0,
            "P1-7/N4: settings read failure must make ZERO probes/mutations"
        );
        assert_eq!(
            judge_err.read_vm("vm-err-settings").unwrap()["lifecycle"]["state"],
            json!("quarantined")
        );

        // 2. P1-5 (N2): Failed persistence during manual quarantine, restore, AND background
        // release MUST fail closed (non-2xx / stats.last_error) with ZERO events and ZERO unrest_node!
        let settings = Arc::new(vm2_panel::store::MemorySettings::new());
        settings
            .set(
                "slot_lifecycle",
                &json!({ "judge": { "auto_retire": "account_level" } }),
                "2026-01-01T00:00:00Z",
            )
            .await
            .unwrap();
        let retirer = Arc::new(SlotRetirer::new(
            lc.clone(),
            Arc::new(DummyRetireRt(tmp.clone())),
        ));
        let rt = Arc::new(RaceRuntime {
            probe_calls: AtomicUsize::new(0),
            unrest_calls: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
            probe_resp: Mutex::new(
                json!({ "ok": true, "data": { "ok": true, "via": "oauth-api" } }),
            ),
            gate_entered: Mutex::new(None),
            gate_release: tokio::sync::Mutex::new(None),
        });
        let judge = Arc::new(SlotJudge::new(
            lc.clone(),
            settings.clone(),
            rt.clone(),
            Some(retirer),
        ));

        // 2a. Manual quarantine write failure -> 500, no event, slot remains unchanged.
        std::fs::write(
            tmp.join("vms/vm-persist-fail.json"),
            serde_json::to_string(&json!({ "id": "vm-persist-fail", "status": "running" }))
                .unwrap(),
        )
        .unwrap();
        judge.fail_next_patch.store(true, Ordering::Release);
        let q_fail = judge
            .quarantine("vm-persist-fail", "op", Some("hold"))
            .await;
        assert_eq!(q_fail["ok"], json!(false));
        assert_eq!(q_fail["status"], json!(500));
        assert_eq!(q_fail["code"], json!("lifecycle_persist_failed"));
        assert!(rt.events.lock().is_empty());

        // 2b. Restore write failure -> 500, NO unrest_node, NO lifecycle_active event!
        let q_ok = judge
            .quarantine("vm-persist-fail", "op", Some("hold"))
            .await;
        assert_eq!(q_ok["ok"], json!(true));
        rt.events.lock().clear();
        judge.fail_next_patch.store(true, Ordering::Release);
        let r_fail = judge.restore("vm-persist-fail", "op", false).await;
        assert_eq!(r_fail["ok"], json!(false));
        assert_eq!(r_fail["status"], json!(500));
        assert_eq!(r_fail["code"], json!("lifecycle_persist_failed"));
        assert_eq!(
            rt.unrest_calls.load(Ordering::Acquire),
            0,
            "P1-5/N2: failed restore persistence must NOT call unrest_node"
        );
        assert!(
            rt.events.lock().is_empty(),
            "P1-5/N2: failed restore persistence must NOT emit lifecycle_active event"
        );

        // 2c. Background due release write failure -> surfaces in stats.last_error, NO unrest_node!
        let _ = std::fs::remove_file(tmp.join("vms/vm-persist-fail.json"));
        judge.fail_next_patch.store(true, Ordering::Release);
        let bg_stats = judge.run_once().await;
        assert_eq!(bg_stats["running"], json!(false));
        assert!(
            bg_stats["last_error"]
                .as_str()
                .is_some_and(|s| s.contains("injected_lifecycle_patch_failure")),
            "P1-5/N2: background release persistence failure must surface in stats.last_error: {bg_stats}"
        );
        assert_eq!(rt.unrest_calls.load(Ordering::Acquire), 0);
        let _ = std::fs::remove_file(tmp.join("vms/vm-err-settings.json"));

        // 3. P1-6 (N3): Pause final account-dead pre-retire probe, switch slot to manual
        // quarantine (case A) or restore to active (case B) while probe is in flight, then let
        // probe return account-dead -> auto-retirement MUST abort without calling `begin_locked`!
        for case in ["manual_switch", "restored_active"] {
            let sid = format!("vm-autoretire-race-{case}");
            std::fs::write(
                tmp.join(format!("vms/{sid}.json")),
                serde_json::to_string(&json!({
                    "id": sid,
                    "status": "running",
                    "unschedulable": { "reason": "organization_disabled" },
                    "lifecycle": {
                        "state": "quarantined",
                        "since": old_iso,
                        "reason": "organization_disabled",
                        "manual": false,
                        "recheck": { "result": "dead", "death_level": "account", "done_at": old_iso }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            *rt.probe_resp.lock() = json!({
                "ok": true,
                "data": { "ok": false, "error": "403 organization_disabled", "via": "oauth-api" }
            });
            let (etx, erx) = tokio::sync::oneshot::channel();
            let (rtx, rrx) = tokio::sync::oneshot::channel();
            *rt.gate_entered.lock() = Some(etx);
            *rt.gate_release.lock().await = Some(rrx);
            let j_run = Arc::clone(&judge);
            let tick = tokio::spawn(async move { j_run.run_once().await });
            erx.await.unwrap();
            // Mutate slot WHILE the final account-dead probe is in flight!
            if case == "manual_switch" {
                let mq = judge
                    .quarantine(&sid, "op", Some("operator manual hold"))
                    .await;
                assert_eq!(mq["ok"], json!(true));
            } else {
                let _ = lc
                    .run_exclusive_op(&sid, || async {
                        let _ = lc.deps.store.patch(&sid, |rec| {
                            rec.set(
                                "lifecycle",
                                from_serde(
                                    &json!({ "state": "active", "since": "2026-01-03T00:00:00Z" }),
                                ),
                            );
                            Patch::Mutated
                        });
                    })
                    .await;
            }
            let _ = rtx.send(());
            let _ = tick.await.unwrap();
            let after = judge.read_vm(&sid).unwrap();
            assert!(
                !is_retiring(&after),
                "P1-6/N3 ({case}): slot mutated during pre-retire probe MUST NOT enter retirement: {after}"
            );
            let _ = std::fs::remove_file(tmp.join(format!("vms/{sid}.json")));
        }

        // 4. P1-5 (N1): Gate automatic quarantine right at shared executor lock acquisition,
        // commit an operator manual hold first while holding the executor lock, then let
        // automatic quarantine acquire the lock -> manual hold (`manual` object + `recheck: null`)
        // MUST be preserved intact and skipped cleanly (NOT recorded as an error)!
        settings
            .set(
                "slot_lifecycle",
                &json!({ "judge": { "auto_quarantine": true, "auto_retire": "account_level" } }),
                "2026-01-01T00:00:00Z",
            )
            .await
            .unwrap();
        let autoq_id = "vm-autoq-manual-race";
        std::fs::write(
            tmp.join(format!("vms/{autoq_id}.json")),
            serde_json::to_string(&json!({
                "id": autoq_id,
                "status": "running",
                "unschedulable": { "reason": "organization_disabled" },
                "claude": { "last_error": "organization_disabled" }
            }))
            .unwrap(),
        )
        .unwrap();
        let (hold_entered_tx, hold_entered_rx) = tokio::sync::oneshot::channel();
        let (hold_release_tx, hold_release_rx) = tokio::sync::oneshot::channel();
        let lc_hold = lc.clone();
        let hold_task = tokio::spawn(async move {
            let lc_inner = lc_hold.clone();
            let _ = lc_hold
                .run_exclusive_op(autoq_id, || async move {
                    let _ = hold_entered_tx.send(());
                    let _ = hold_release_rx.await;
                    // Commit operator manual hold while holding the shared executor!
                    let _ = lc_inner.deps.store.patch(autoq_id, |rec| {
                        rec.set(
                            "lifecycle",
                            from_serde(&json!({
                                "state": "quarantined",
                                "since": "2026-01-04T00:00:00Z",
                                "reason": "manual_quarantine",
                                "manual": { "by": "admin", "at": "2026-01-04T00:00:00Z", "note": "keep hold" },
                                "recheck": Value::Null,
                            })),
                        );
                        Patch::Mutated
                    });
                })
                .await;
        });
        hold_entered_rx.await.unwrap();
        let j_autoq = Arc::clone(&judge);
        let autoq_tick = tokio::spawn(async move { j_autoq.run_once().await });
        // Yield so `run_once` reads the terminal non-quarantined VM and blocks at `run_exclusive_op`.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !autoq_tick.is_finished(),
            "auto_quarantine must wait on shared SlotLifecycle executor"
        );
        let _ = hold_release_tx.send(());
        hold_task.await.unwrap();
        let autoq_stats = autoq_tick.await.unwrap();
        assert_eq!(autoq_stats["running"], json!(false));
        assert_eq!(
            autoq_stats["last_error"],
            Value::Null,
            "P1-5/P2-3: expected stale-state skip must NOT pollute last_error: {autoq_stats}"
        );
        let after_autoq = judge.read_vm(autoq_id).unwrap();
        assert!(
            after_autoq
                .pointer("/lifecycle/manual")
                .unwrap()
                .is_object(),
            "P1-5/N1: operator manual hold object must be preserved intact: {after_autoq}"
        );
        assert_eq!(
            after_autoq.pointer("/lifecycle/recheck"),
            Some(&Value::Null),
            "P1-5/N1: operator manual hold recheck=null must NOT be overwritten: {after_autoq}"
        );
        let _ = std::fs::remove_file(tmp.join(format!("vms/{autoq_id}.json")));

        // 5. P2-3 (N7): Injected automatic quarantine write failure MUST be recorded in
        // `stats.last_error` and `stats.last_error_count`!
        let wf_id = "vm-autoq-write-fail";
        std::fs::write(
            tmp.join(format!("vms/{wf_id}.json")),
            serde_json::to_string(&json!({
                "id": wf_id,
                "status": "running",
                "unschedulable": { "reason": "organization_disabled" },
                "claude": { "last_error": "organization_disabled" }
            }))
            .unwrap(),
        )
        .unwrap();
        judge.fail_next_patch.store(true, Ordering::Release);
        let wf_stats = judge.run_once().await;
        assert_eq!(wf_stats["running"], json!(false));
        assert!(
            wf_stats["last_error"]
                .as_str()
                .is_some_and(|s| s.contains("injected_lifecycle_patch_failure")),
            "P2-3/N7: failed automatic quarantine write must surface in stats.last_error: {wf_stats}"
        );
        assert_eq!(wf_stats["last_error_count"], json!(1));
        let _ = std::fs::remove_file(tmp.join(format!("vms/{wf_id}.json")));

        // 6. Round 8 P2-3 (N7): Consecutive tick snapshots keep `last_error` and
        // `last_error_count` consistent across early returns!
        // (a) Disabled tick after failed tick clears BOTH `last_error` AND `last_error_count`!
        let _ = settings
            .set(
                "slot_lifecycle",
                &json!({ "enabled": false }),
                "2026-01-01T00:00:00Z",
            )
            .await;
        let disabled_stats = judge.run_once().await;
        assert_eq!(
            disabled_stats["last_error"],
            Value::Null,
            "P2-3/N7: disabled tick must clear last_error: {disabled_stats}"
        );
        assert_eq!(
            disabled_stats["last_error_count"],
            json!(0),
            "P2-3/N7: disabled tick must clear last_error_count to 0: {disabled_stats}"
        );

        // (b) Settings-read-error tick after clean/disabled tick sets BOTH `last_error` AND
        // `last_error_count == 1`!
        let err_judge = SlotJudge::new(
            Arc::clone(&lc),
            Arc::new(ErrSettings),
            Arc::clone(&rt) as Arc<dyn SlotJudgeRuntime>,
            None,
        );
        let err_stats = err_judge.run_once().await;
        assert!(
            err_stats["last_error"]
                .as_str()
                .is_some_and(|s| s.contains("lifecycle_config_read_failed")),
            "P2-3/N7: settings-read-error tick must set last_error: {err_stats}"
        );
        assert_eq!(
            err_stats["last_error_count"],
            json!(1),
            "P2-3/N7: settings-read-error tick must set last_error_count to 1: {err_stats}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// Runtime whose probe always succeeds, so `restore` can release.
    struct AliveRt;
    #[async_trait]
    impl SlotJudgeRuntime for AliveRt {
        async fn live_nodes(&self) -> HashMap<String, Value> {
            HashMap::new()
        }
        async fn unrest_node(&self, _vm_id: &str) {}
        async fn probe_slot(&self, vm_id: &str) -> Value {
            json!({ "ok": true, "slot_id": vm_id })
        }
        async fn refresh_slot(&self, vm_id: &str) -> Value {
            json!({ "ok": true, "slot_id": vm_id })
        }
        async fn record_event(&self, _event: Value) {}
    }

    fn judge_with_slot(tag: &str, claude: Value) -> SlotJudge {
        let tmp = std::env::temp_dir().join(format!("vm2-judge-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        std::fs::write(
            tmp.join("vms/vm-iso.json"),
            serde_json::to_string(
                &json!({ "id": "vm-iso", "status": "running", "claude": claude }),
            )
            .unwrap(),
        )
        .unwrap();
        SlotJudge::new(
            crate::test_support::stub_lifecycle_for_test(&tmp),
            Arc::new(vm2_panel::store::MemorySettings::default()),
            Arc::new(AliveRt),
            None,
        )
    }

    fn stored_object(judge: &SlotJudge) -> vm2_slot::jscompat_local::json::JsObject {
        match from_serde(&judge.read_vm("vm-iso").unwrap()) {
            JsValue::Object(o) => o,
            _ => panic!("vm record is not an object"),
        }
    }

    fn view(o: &vm2_slot::jscompat_local::json::JsObject) -> Value {
        to_serde(&JsValue::Object(o.clone()))
    }

    fn assert_dispatch_blocked(vm: &Value) {
        assert_eq!(vm["schedulable"], json!(false), "{vm}");
        assert_eq!(
            vm.pointer("/unschedulable/reason"),
            Some(&json!("quarantined")),
            "{vm}"
        );
    }

    #[tokio::test]
    async fn quarantine_blocks_dispatch_until_released() {
        use vm2_slot::schedule_state::{apply_clear_unschedulable, apply_schedule_off};
        let judge = judge_with_slot(
            "iso-manual",
            json!({ "email": "iso@example.com", "authenticated": true }),
        );

        let q = judge.quarantine("vm-iso", "op", None).await;
        assert_eq!(q["ok"], json!(true), "{q}");
        assert_dispatch_blocked(&judge.read_vm("vm-iso").unwrap());

        // Turning the schedule switch off and on again must not wash out the quarantine.
        let mut rec = stored_object(&judge);
        apply_schedule_off(&mut rec, true, None, 1_000, true);
        apply_schedule_off(&mut rec, false, None, 2_000, true);
        assert_dispatch_blocked(&view(&rec));

        // Neither may a system or operator restriction clear.
        for by in [
            "operator",
            "recover_ok",
            "runtime_recovered",
            "proxy_rebind",
        ] {
            let _ = apply_clear_unschedulable(&mut rec, by, 3_000);
            assert_dispatch_blocked(&view(&rec));
        }

        let r = judge.restore("vm-iso", "op", false).await;
        assert_eq!(r["ok"], json!(true), "{r}");
        let vm = judge.read_vm("vm-iso").unwrap();
        assert!(vm.get("unschedulable").is_none(), "{vm}");
        assert_ne!(vm["schedulable"], json!(false), "{vm}");
    }

    #[tokio::test]
    async fn auto_quarantine_blocks_dispatch() {
        let judge = judge_with_slot(
            "iso-auto",
            json!({ "email": "iso@example.com", "refresh_error": "account_disabled" }),
        );

        let q = judge
            .auto_quarantine_if_eligible("vm-iso", None, None, "account_disabled", None)
            .await;
        assert_eq!(q["ok"], json!(true), "{q}");
        assert_dispatch_blocked(&judge.read_vm("vm-iso").unwrap());
    }

    #[tokio::test]
    async fn operator_reimport_ends_quarantine() {
        use vm2_slot::schedule_state::apply_clear_unschedulable;
        let judge = judge_with_slot(
            "iso-import",
            json!({ "email": "iso@example.com", "authenticated": true }),
        );
        let q = judge.quarantine("vm-iso", "op", None).await;
        assert_eq!(q["ok"], json!(true), "{q}");

        let mut rec = stored_object(&judge);
        apply_clear_unschedulable(&mut rec, "credential_import", 1_000).unwrap();
        let vm = view(&rec);
        assert_eq!(
            vm.pointer("/lifecycle/state"),
            Some(&json!("active")),
            "{vm}"
        );
        assert!(vm.get("unschedulable").is_none(), "{vm}");
        assert_ne!(vm["schedulable"], json!(false), "{vm}");
    }
}
