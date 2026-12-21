//! Dead-slot reaper, VM half (vm/dead-slot-reaper.mjs `createDeadSlotReaper` :493, `reapVm` :838-1037,
//! `runOnce` :1210-1263; leader-only, `scan_interval_sec` 30 s, concurrency 2). A slot whose account died
//! for a terminal reason (`oauth_revoked`, `oauth_invalid_grant`, `organization_disabled`,
//! `oauth_no_refresh`) carries a pending `auto_stop`; once it is due the slot is drained and stopped
//! (never deleted). A failed stop is retried with 60/300/900/1800 s back-off. The Gemini environment half
//! belongs to G4.
//!
//! Each slot is processed on its serial queue (`withVmLock`). The stop port must therefore stop the
//! runtime directly (vm2-slot `SlotRuntime::stop`), not submit a `SlotCmd::Stop` to the same queue.
//!
//! Skips: not due / in back-off; migrating, `needs_attention` or a maintenance hold (Node); held by the
//! watchdog or queued for PG deletion (Rust additions, DIFFERENCES S9-1).

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Semaphore;
use vm2_oauth::revocation::{
    is_terminal_account_death_reason, normalize_dead_slot_reap_config, sanitize_auto_stop,
};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::jscompat_local::time::iso_from_ms;
use vm2_slot::json_bridge::{object_from_serde, to_serde};
use vm2_slot::kind::{normalize_vm_kind, str_or_empty};
use vm2_slot::lifecycle::{Halt, LifecycleSink, normalize_owner_id, parse_iso_ms};
use vm2_slot::schedule_state::{derive_schedule_fields, migrate_schedule_record};
use vm2_slot::vm_file::Patch;

use crate::common::{ActionLog, Holds, hard_down, migrating, owner_tag, vm_id};
use crate::world::{BoxFut, SchedulerHooks, SlotRecords};

/// `DEAD_SLOT_RETRY_BACKOFF_SEC`.
pub const RETRY_BACKOFF_SEC: [i64; 4] = [60, 300, 900, 1800];
pub const CONCURRENCY: usize = 2;
pub const DRAIN_TIMEOUT_MS: u64 = 15_000;

/// Stops a slot's runtime (already on the slot's queue).
pub trait StopPort: Send + Sync {
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt>;
}

/// `watchdog.reset(id)` after a completed stop.
pub trait WatchdogReset: Send + Sync {
    fn reset(&self, vm_id: &str);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReapResult {
    pub id: String,
    pub status: &'static str,
    pub reason: Option<String>,
}

pub struct ReaperDeps {
    pub records: Arc<dyn SlotRecords>,
    pub stop: Arc<dyn StopPort>,
    pub scheduler: Arc<dyn SchedulerHooks>,
    pub events: Arc<dyn LifecycleSink>,
    pub watchdog: Arc<dyn WatchdogReset>,
    pub holds: Arc<Holds>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// Slots reaped at once (Node `concurrency`, default [`CONCURRENCY`]).
    pub concurrency: usize,
}

pub struct DeadSlotReaper {
    d: ReaperDeps,
}

fn sanitize(v: Option<&JsValue>) -> Option<JsObject> {
    let raw = v.map(to_serde);
    sanitize_auto_stop(raw.as_ref())
        .as_ref()
        .and_then(object_from_serde)
}

fn s(o: &JsObject, k: &str) -> String {
    str_or_empty(o.get(k))
}

fn retry_backoff_ms(attempts: f64) -> i64 {
    if !attempts.is_finite() || attempts <= 0.0 {
        return 0;
    }
    let idx = ((attempts.floor() as usize).saturating_sub(1)).min(RETRY_BACKOFF_SEC.len() - 1);
    RETRY_BACKOFF_SEC[idx] * 1000
}

/// `inRetryBackoff(autoStop, nowMs)`.
fn in_retry_backoff(a: &JsObject, now: i64) -> bool {
    let attempts = a.get("attempts").and_then(JsValue::as_f64).unwrap_or(0.0);
    if attempts <= 0.0 {
        return false;
    }
    let Some(last) = a
        .get("last_attempt_at")
        .and_then(JsValue::as_str)
        .and_then(parse_iso_ms)
    else {
        return false;
    };
    now < last + retry_backoff_ms(attempts)
}

fn pending_due(a: &JsObject, now: i64) -> bool {
    s(a, "state") == "pending"
        && a.get("due_at")
            .and_then(JsValue::as_str)
            .and_then(parse_iso_ms)
            .is_some_and(|d| now >= d)
}

fn provider(vm: &JsObject) -> &'static str {
    normalize_vm_kind(&JsValue::Object(vm.clone())).platform()
}

fn clean(v: Option<&JsValue>, max: usize) -> JsValue {
    match v.filter(|v| !v.is_null()) {
        None => JsValue::Null,
        Some(v) => {
            let t = vm2_slot::jscompat_local::json::js_trim(&v.to_js_string()).to_string();
            if t.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(t.chars().take(max).collect::<String>())
            }
        }
    }
}

fn email_of(vm: &JsObject) -> JsValue {
    let pick = vm
        .get("codex")
        .and_then(|c| c.get("email"))
        .filter(|v| v.truthy())
        .or_else(|| {
            vm.get("claude")
                .and_then(|c| c.get("email"))
                .filter(|v| v.truthy())
        })
        .or_else(|| vm.get("email").filter(|v| v.truthy()));
    clean(pick, 254)
}

impl DeadSlotReaper {
    pub fn new(d: ReaperDeps) -> Arc<Self> {
        Arc::new(Self { d })
    }

    fn now(&self) -> i64 {
        (self.d.now)()
    }

    #[allow(clippy::too_many_arguments)]
    fn event(
        &self,
        vm: &JsObject,
        id: &str,
        ty: &str,
        reason: &JsValue,
        detail: JsValue,
        meta: JsObject,
        key: String,
        at: &str,
    ) {
        let mut ev = JsObject::new();
        ev.set("slotId", id);
        ev.set("provider", provider(vm));
        ev.set("slotCode", clean(vm.get("slot_code"), 32));
        ev.set("email", email_of(vm));
        ev.set("ownerUserId", clean(vm.get("owner_user_id"), 128));
        ev.set("eventType", ty);
        ev.set("reason", reason.clone());
        ev.set("detail", detail);
        ev.set("actor", "system");
        ev.set("meta", meta);
        ev.set("idempotencyKey", key);
        ev.set("createdAt", at);
        self.d
            .log
            .log(format!("event {ty} {id} {}", reason.to_js_string()));
        self.d.events.record_event(ev);
    }

    /// `reapVm(stub)` (the part on the slot's queue).
    async fn reap_locked(self: Arc<Self>, id: String) -> ReapResult {
        let r = |status, reason: &str| ReapResult {
            id: id.clone(),
            status,
            reason: Some(reason.to_string()),
        };
        let Some(vm) = self.d.records.get(&id) else {
            return r("skipped", "vm_not_found");
        };
        let Some(auto) = sanitize(vm.get("auto_stop")).filter(|a| s(a, "state") == "pending")
        else {
            return r("skipped", "not_pending");
        };
        let ts = self.now();
        if !pending_due(&auto, ts) {
            return r("skipped", "not_due");
        }
        if in_retry_backoff(&auto, ts) {
            return r("deferred", "retry_backoff");
        }
        let prov = provider(&vm);
        if hard_down(&vm) {
            let at = iso_from_ms(ts);
            let mut a = auto.clone();
            a.set("state", "completed");
            a.set("stopped_at", at.clone());
            a.set("last_error", JsValue::Null);
            self.d
                .records
                .patch(
                    &id,
                    Box::new(move |rec| {
                        rec.set("auto_stop", a);
                        rec.set("updated_at", at);
                        Patch::Mutated
                    }),
                )
                .await;
            return r("completed", "already_stopped");
        }
        let unsched = vm
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        if unsched
            .as_deref()
            .is_none_or(|u| !is_terminal_account_death_reason(prov, u))
        {
            let at = iso_from_ms(ts);
            let at2 = at.clone();
            self.d
                .records
                .patch(
                    &id,
                    Box::new(move |rec| {
                        rec.remove("auto_stop");
                        rec.set("updated_at", at2);
                        Patch::Mutated
                    }),
                )
                .await;
            let mut meta = JsObject::new();
            meta.set(
                "death_reason",
                auto.get("reason").cloned().unwrap_or(JsValue::Null),
            );
            meta.set(
                "detected_at",
                auto.get("detected_at").cloned().unwrap_or(JsValue::Null),
            );
            meta.set(
                "previous_due_at",
                auto.get("due_at").cloned().unwrap_or(JsValue::Null),
            );
            self.event(
                &vm,
                &id,
                "auto_close_cancelled",
                &JsValue::from("recovered_before_due"),
                auto.get("reason").cloned().unwrap_or(JsValue::Null),
                meta,
                format!(
                    "auto_close_cancelled:{id}:{}:recovered",
                    s(&auto, "detected_at")
                ),
                &at,
            );
            return r("cancelled", "recovered_before_due");
        }
        let maintenance = vm
            .get("schedule_hold")
            .and_then(|h| h.get("reason"))
            .and_then(JsValue::as_str)
            == Some("maintenance");
        if migrating(&vm) || maintenance {
            return r("deferred", "maintenance_or_migration");
        }
        if self.d.holds.is_held(&id) {
            return r("deferred", "watchdog_hold");
        }
        let owner = owner_tag("dead-slot-reaper");
        self.d.log.log(format!("hold {id} dead-slot-reaper"));
        self.d.holds.hold(&id, &owner).await;
        let out = self.reap_held(&id, &vm, &auto).await;
        self.d.holds.release(&id, &owner);
        self.d.log.log(format!("release {id} dead-slot-reaper"));
        out
    }

    async fn reap_held(&self, id: &str, vm: &JsObject, auto: &JsObject) -> ReapResult {
        let r = |status, reason: &str| ReapResult {
            id: id.to_string(),
            status,
            reason: Some(reason.to_string()),
        };
        let drained = self.d.scheduler.wait_drained(id, DRAIN_TIMEOUT_MS).await;
        self.d.log.log(format!(
            "drain {id} -> {}",
            if drained { "ok" } else { "timeout" }
        ));
        if !drained {
            return r("deferred", "drain_timeout");
        }
        let halt = self.d.stop.stop(vm).await;
        let what = if halt.ok {
            if halt.action.is_empty() {
                "stopped".to_string()
            } else {
                halt.action.clone()
            }
        } else {
            halt.error.clone().unwrap_or_else(|| "failed".into())
        };
        self.d.log.log(format!("stop {id} -> {what}"));
        let fallback = auto.clone();
        if !halt.ok {
            let err = halt
                .error
                .clone()
                .filter(|e| !e.trim().is_empty())
                .unwrap_or_else(|| "stop_failed".into());
            let err: String = err.trim().chars().take(300).collect();
            let at = iso_from_ms(self.now());
            let e2 = err.clone();
            self.d
                .records
                .patch(
                    id,
                    Box::new(move |rec| {
                        let latest = sanitize(rec.get("auto_stop")).unwrap_or(fallback);
                        if s(&latest, "state") != "pending" {
                            return Patch::Skip;
                        }
                        let attempts = latest
                            .get("attempts")
                            .and_then(JsValue::as_f64)
                            .unwrap_or(0.0);
                        let mut a = latest;
                        a.set("attempts", attempts + 1.0);
                        a.set("last_attempt_at", at.clone());
                        a.set("last_error", e2);
                        rec.set("auto_stop", a);
                        rec.set("updated_at", at);
                        Patch::Mutated
                    }),
                )
                .await;
            tracing::warn!(vm = %id, "dead-slot-reaper stop failed: {err}");
            return ReapResult {
                id: id.to_string(),
                status: "failed",
                reason: Some(err),
            };
        }
        let stopped_at = iso_from_ms(self.now());
        let at = stopped_at.clone();
        let halt_rt = halt.runtime.clone();
        let latest = self
            .d
            .records
            .patch(
                id,
                Box::new(move |rec| {
                    let latest_stop = sanitize(rec.get("auto_stop")).unwrap_or(fallback);
                    rec.set("status", "stopped");
                    let mut rt = rec
                        .get("runtime")
                        .and_then(JsValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(h) = &halt_rt {
                        rt.assign(h);
                    }
                    rt.set("stopped", true);
                    rt.set("pid", JsValue::Null);
                    rt.set("ip", JsValue::Null);
                    rec.set("runtime", rt);
                    migrate_schedule_record(rec);
                    derive_schedule_fields(rec, true);
                    let mut a = latest_stop;
                    a.set("state", "completed");
                    a.set("stopped_at", at.clone());
                    a.set("last_attempt_at", at.clone());
                    a.set("last_error", JsValue::Null);
                    rec.set("auto_stop", a);
                    rec.set("updated_at", at);
                    Patch::Mutated
                }),
            )
            .await
            .unwrap_or_else(|| vm.clone());
        let latest_stop = sanitize(latest.get("auto_stop")).unwrap_or_else(|| auto.clone());
        let node_type = if provider(&latest) == "openai" {
            "codex_vm"
        } else {
            "claude_vm"
        };
        let reason = latest
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| s(&latest_stop, "reason"));
        let key = format!("{node_type}:{id}");
        self.d.log.log(format!("telemetry {key}:false:{reason}"));
        self.d.scheduler.push_unschedulable(&key, &reason);
        self.d.log.log(format!("watchdog_reset {id}"));
        self.d.watchdog.reset(id);
        let mut meta = JsObject::new();
        meta.set(
            "detected_at",
            latest_stop
                .get("detected_at")
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        meta.set(
            "due_at",
            latest_stop.get("due_at").cloned().unwrap_or(JsValue::Null),
        );
        meta.set("stopped_at", stopped_at.clone());
        meta.set(
            "halt_action",
            if halt.action.is_empty() {
                "stopped".to_string()
            } else {
                halt.action.clone()
            },
        );
        self.event(
            &latest,
            id,
            "auto_closed",
            &latest_stop.get("reason").cloned().unwrap_or(JsValue::Null),
            latest_stop
                .get("detail")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or(JsValue::Null),
            meta,
            format!("auto_closed:{id}:{}", s(&latest_stop, "detected_at")),
            &stopped_at,
        );
        ReapResult {
            id: id.to_string(),
            status: "completed",
            reason: None,
        }
    }

    /// `reapVm(stub)`: cheap pre-checks on the listed record, then the queued part.
    async fn reap(self: Arc<Self>, stub: Arc<JsObject>) -> ReapResult {
        let id = vm_id(&stub);
        let pending = self.d.records.pending_deletes();
        if pending.contains(&id) {
            return ReapResult {
                id,
                status: "deferred",
                reason: Some("pending_delete".into()),
            };
        }
        let Some(a) = sanitize(stub.get("auto_stop")).filter(|a| s(a, "state") == "pending") else {
            return ReapResult {
                id,
                status: "skipped",
                reason: Some("not_pending".into()),
            };
        };
        if in_retry_backoff(&a, self.now()) {
            return ReapResult {
                id,
                status: "deferred",
                reason: Some("retry_backoff".into()),
            };
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let me = self.clone();
        let id2 = id.clone();
        let job: BoxFut<'static, ()> = Box::pin(async move {
            let _ = tx.send(me.reap_locked(id2).await);
        });
        if !self.d.records.run_serial(&id, job).await {
            return ReapResult {
                id,
                status: "deferred",
                reason: Some("slot_busy".into()),
            };
        }
        rx.await.unwrap_or(ReapResult {
            id,
            status: "failed",
            reason: Some("cancelled".into()),
        })
    }

    /// `runOnce()`.
    pub async fn run_once(self: &Arc<Self>) -> Vec<ReapResult> {
        let routing = self.d.records.routing();
        let cfg_raw = routing
            .get("dead_slot_reap")
            .map(to_serde)
            .unwrap_or(Value::Null);
        if !normalize_dead_slot_reap_config(Some(&cfg_raw)).enabled {
            return Vec::new();
        }
        let started = self.now();
        let due: Vec<Arc<JsObject>> = self
            .d
            .records
            .list()
            .iter()
            .filter(|vm| {
                vm.get("lifecycle")
                    .and_then(|l| l.get("state"))
                    .and_then(JsValue::as_str)
                    != Some("retiring")
                    && sanitize(vm.get("auto_stop")).is_some_and(|a| pending_due(&a, started))
            })
            .cloned()
            .collect();
        if self.d.concurrency <= 1 {
            let mut out = Vec::with_capacity(due.len());
            for vm in due {
                out.push(self.clone().reap(vm).await);
            }
            return out;
        }
        let sem = Arc::new(Semaphore::new(self.d.concurrency));
        let mut set = tokio::task::JoinSet::new();
        for (i, vm) in due.into_iter().enumerate() {
            let me = self.clone();
            let sem = sem.clone();
            set.spawn(async move {
                let _p = sem.acquire_owned().await;
                (i, me.reap(vm).await)
            });
        }
        let mut out: Vec<(usize, ReapResult)> = Vec::new();
        while let Some(r) = set.join_next().await {
            if let Ok(r) = r {
                out.push(r);
            }
        }
        out.sort_by_key(|(i, _)| *i);
        out.into_iter().map(|(_, r)| r).collect()
    }

    /// `normalizeDeadSlotReapConfig(routing.dead_slot_reap).scan_interval_sec`.
    pub fn scan_interval_sec(routing: &JsValue) -> f64 {
        let raw = routing
            .get("dead_slot_reap")
            .map(to_serde)
            .unwrap_or(Value::Null);
        normalize_dead_slot_reap_config(Some(&raw)).scan_interval_sec
    }
}

/// `normalizeOwnerId` re-exported for the event shape tests.
pub fn owner_id(v: Option<&JsValue>) -> JsValue {
    normalize_owner_id(v)
}
