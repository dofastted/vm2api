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
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{
    apply_clear_unschedulable, apply_schedule_off, apply_unschedulable,
};
use vm2_slot::vm_file::Patch;
use vm2_store::repos::settings::SettingsRepo;

const BREAKER_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Runtime hooks used by [`SlotJudge`].
#[async_trait]
pub trait SlotJudgeRuntime: Send + Sync {
    async fn live_nodes(&self) -> HashMap<String, Value>;
    async fn unrest_node(&self, vm_id: &str);
    async fn probe_slot(&self, vm_id: &str) -> Value;
    async fn refresh_slot(&self, vm_id: &str) -> Value;
    fn record_event(&self, event: Value);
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
        || lower.contains("account_suspended")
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
                reason: Some(reason),
                detail: None,
                terminal_account_level: true,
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
    let refresh_exclusive = vm
        .pointer("/claude/refresh_error_detail/exclusive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let combined = format!("{unsched} {refresh_err}");

    if is_terminal_reason(&combined) {
        let exclusive_or_ban = refresh_exclusive
            || combined.to_ascii_lowercase().contains("ban")
            || combined.to_ascii_lowercase().contains("suspended")
            || combined
                .to_ascii_lowercase()
                .contains("organization_disabled")
            || combined.to_ascii_lowercase().contains("revoked");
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
            terminal_account_level: exclusive_or_ban,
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
    breaker_tripped: bool,
    breaker_tripped_at: Option<String>,
    breaker_reason: Option<String>,
    breaker_reset_at: Option<String>,
    breaker_reset_by: Option<String>,
    last_run_at: Option<String>,
    last_tick_ms: u64,
    total_runs: u64,
    last_counts: Map<String, Value>,
}

pub struct SlotJudge {
    lifecycle: Arc<SlotLifecycle>,
    settings: SettingsRepo,
    runtime: Arc<dyn SlotJudgeRuntime>,
    retirer: Option<Arc<SlotRetirer>>,
    running: AtomicBool,
    inner: Mutex<JudgeInner>,
}

impl SlotJudge {
    pub fn new(
        lifecycle: Arc<SlotLifecycle>,
        settings: SettingsRepo,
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
        let now_iso = crate::jscompat_local::iso_from_ms(self.now_ms());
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

    async fn lifecycle_config(&self) -> Value {
        self.settings
            .get("slot_lifecycle")
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}))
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
                g.breaker_tripped_at = Some(crate::jscompat_local::iso_from_ms(now_ms));
                g.breaker_reason = Some(format!(
                    "{} incidents in 1h exceeded threshold {threshold}",
                    g.incident_times_ms.len()
                ));
            }
            return true;
        }
        g.breaker_tripped
    }

    /// Manually quarantine a slot.
    pub fn quarantine(&self, id: &str, actor: &str, note: Option<&str>) -> Value {
        let Some(vm) = self.read_vm(id) else {
            return json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" });
        };
        if is_retiring(&vm) {
            return json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot is retiring" });
        }
        let now = self.now_ms();
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let lc_val = json!({
            "state": "quarantined",
            "since": now_iso,
            "reason": "manual_quarantine",
            "note": note,
            "actor": actor,
            "evidence": vm.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
        });
        let lc_js = from_serde(&lc_val);
        let _ = self.lifecycle.deps.store.patch(id, |rec| {
            rec.set("lifecycle", lc_js.clone());
            let _ = apply_unschedulable(rec, "quarantined", note.map(JsValue::from), now);
            Patch::Mutated
        });
        self.runtime.record_event(json!({
            "slotId": id,
            "eventType": "slot_quarantined",
            "actor": actor,
            "reason": "manual_quarantine",
            "detail": note,
        }));
        json!({ "ok": true, "lifecycle": lc_val })
    }

    /// Restore a quarantined slot back to active (optional `dry_run` checks probe without mutating).
    pub async fn restore(&self, id: &str, actor: &str, dry_run: bool) -> Value {
        let Some(vm) = self.read_vm(id) else {
            return json!({ "ok": false, "status": 404, "code": "vm_not_found", "error": "vm not found" });
        };
        if is_retiring(&vm) {
            return json!({ "ok": false, "status": 409, "code": "slot_retiring", "error": "slot is retiring" });
        }
        let recheck = self.runtime.probe_slot(id).await;
        if dry_run {
            return json!({ "ok": true, "dry_run": true, "recheck": recheck });
        }
        let now = self.now_ms();
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let lc_val = json!({
            "state": "active",
            "since": now_iso,
            "reason": "restored",
            "actor": actor,
            "evidence": vm.pointer("/lifecycle/evidence").cloned().unwrap_or_else(|| json!([])),
        });
        let lc_js = from_serde(&lc_val);
        let _ = self.lifecycle.deps.store.patch(id, |rec| {
            rec.set("lifecycle", lc_js.clone());
            let _ = apply_clear_unschedulable(rec, "lifecycle", now);
            apply_schedule_off(rec, false, None, now, true);
            Patch::Mutated
        });
        self.runtime.unrest_node(id).await;
        self.runtime.record_event(json!({
            "slotId": id,
            "eventType": "slot_restored",
            "actor": actor,
            "reason": "restored",
        }));
        json!({ "ok": true, "lifecycle": lc_val, "recheck": recheck })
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
                .map(|&ms| crate::jscompat_local::iso_from_ms(ms))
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
    pub async fn run_once(&self) -> Value {
        if self.running.swap(true, Ordering::AcqRel) {
            return self.stats();
        }
        let started = self.now_ms();
        let cfg = self.lifecycle_config().await;
        let auto_quarantine = cfg
            .pointer("/judge/auto_quarantine")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let auto_retire_mode = cfg
            .pointer("/judge/auto_retire")
            .and_then(Value::as_str)
            .unwrap_or("off")
            .to_owned();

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

            if verdict.class == "terminal" && !is_quarantined(&vm) && !is_retiring(&vm) {
                let tripped = self.record_incident_and_check_breaker(total, started);
                if !tripped && auto_quarantine {
                    let _ = self.quarantine(id, "slot-judge", verdict.reason.as_deref());
                }
                if !tripped
                    && auto_retire_mode == "account_level"
                    && verdict.terminal_account_level
                    && let Some(retirer) = self.retirer.as_ref()
                {
                    let _ = retirer
                        .begin(
                            id,
                            RetireOptions {
                                actor: "slot-judge".into(),
                                source: "auto_retire".into(),
                                force: false,
                                drain_timeout_sec: 15,
                            },
                        )
                        .await;
                }
            }
        }

        let elapsed = (self.now_ms() - started).max(0) as u64;
        {
            let mut g = self.inner.lock();
            g.last_run_at = Some(crate::jscompat_local::iso_from_ms(self.now_ms()));
            g.last_tick_ms = elapsed;
            g.total_runs += 1;
            g.last_counts = class_counts;
        }
        self.running.store(false, Ordering::Release);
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
}
