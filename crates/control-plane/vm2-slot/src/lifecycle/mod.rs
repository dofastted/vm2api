pub mod create;
pub mod exit_adapter;
pub mod kernel_op;
pub mod kernel_switch;
pub mod maintain;
pub mod patch;
pub mod ports;
pub mod power;
pub mod remove;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use crate::env::SlotEnv;
use crate::executor::{ExecError, SlotExecutor};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::{is_codex_vm, str_or_empty};
use crate::schedule_state::{apply_unschedulable, migrate_schedule_record};
use crate::state::migration_blocks;
use crate::trash::SlotTrash;
use crate::util::{Clock, iso_from_ms};
use crate::vm_file::{Patch, VmStore};

pub use ports::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartBy {
    Start,
    RecoverOk,
    Migration,
    Auto,
    Restart,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResetMode {
    Keep,
    Traits,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SlotCmd {
    Start {
        by: StartBy,
        bind_subscription: bool,
        actor: String,
    },
    Stop {
        actor: String,
    },
    Recover {
        internal: bool,
    },
    Reload,
    Delete {
        force: bool,
        actor: String,
    },
    Reset {
        mode: ResetMode,
        actor: String,
    },
    Patch {
        body: JsObject,
    },
    Restart {
        bind_subscription: bool,
    },
    /// Watchdog KVM reboot: stops runner and auto-boots without marking the record stopped.
    Reboot,
    Maintain {
        options: crate::maintain::Options,
    },
}

impl SlotCmd {
    pub fn name(&self) -> &'static str {
        match self {
            SlotCmd::Start { .. } => "start",
            SlotCmd::Stop { .. } => "stop",
            SlotCmd::Recover { .. } => "recover",
            SlotCmd::Reload => "reload",
            SlotCmd::Delete { .. } => "delete",
            SlotCmd::Reset { .. } => "reset",
            SlotCmd::Patch { .. } => "patch",
            SlotCmd::Restart { .. } => "restart",
            SlotCmd::Reboot => "reboot",
            SlotCmd::Maintain { .. } => "maintain",
        }
    }

    pub fn exclusive(&self) -> bool {
        matches!(self, SlotCmd::Reset { .. })
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Done {
    pub vm: Option<JsObject>,
    pub extra: JsObject,
    pub status: u16,
}

pub type CmdResult = Result<Done, StepError>;

pub struct Deps {
    pub project_root: String,
    pub store: Arc<VmStore>,
    pub trash: Arc<SlotTrash>,
    pub runtime: Arc<dyn SlotRuntime>,
    pub exit: Arc<dyn ExitPort>,
    pub mirror: Arc<dyn VmPgMirror>,
    pub events: Arc<dyn LifecycleSink>,
    pub scheduler: Arc<dyn SchedulerPort>,
    pub watchdog: Arc<dyn WatchdogPort>,
    pub credentials: Arc<dyn CredentialPort>,
    pub panel: Arc<dyn PanelPort>,
    pub identity: Arc<dyn remove::IdentitySource>,
    pub clock: Arc<dyn Clock>,
    pub env: SlotEnv,
    pub recover_settle_ms: u64,
    pub cluster: Option<Arc<dyn ClusterPort>>,
}

pub struct SlotLifecycle {
    pub policy: std::sync::OnceLock<Arc<dyn LifecyclePolicy>>,
    pub deps: Arc<Deps>,
    pub exec: SlotExecutor,
    recovering: Mutex<BTreeSet<String>>,
    reserved: Mutex<BTreeSet<String>>,
    mirror_failures: std::sync::atomic::AtomicU64,
    /// One-shot `destroyed` action from the last failed post-destroy reset, consumed by panel error reporting.
    reset_failures: Mutex<std::collections::BTreeMap<String, String>>,
}

pub trait LifecyclePolicy: Send + Sync {
    fn check(&self, _record: &JsObject, _command: &SlotCmd) -> Result<(), StepError> {
        Ok(())
    }
    fn state(&self, _record: &JsObject) -> Option<JsObject> {
        None
    }
}

impl SlotLifecycle {
    pub fn new(deps: Deps) -> Arc<Self> {
        Arc::new(Self {
            policy: std::sync::OnceLock::new(),
            deps: Arc::new(deps),
            exec: SlotExecutor::new(),
            recovering: Mutex::new(BTreeSet::new()),
            reserved: Mutex::new(BTreeSet::new()),
            mirror_failures: std::sync::atomic::AtomicU64::new(0),
            reset_failures: Mutex::new(std::collections::BTreeMap::new()),
        })
    }

    pub(crate) fn note_reset_failure(&self, id: &str, destroyed: &str) {
        if let Ok(mut m) = self.reset_failures.lock() {
            m.insert(id.to_string(), destroyed.to_string());
        }
    }

    pub fn take_reset_failure(&self, id: &str) -> Option<String> {
        self.reset_failures.lock().ok()?.remove(id)
    }

    pub fn mirror_failures(&self) -> u64 {
        self.mirror_failures
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub async fn execute(self: &Arc<Self>, vm_id: &str, cmd: SlotCmd) -> CmdResult {
        let this = self.clone();
        let id = vm_id.to_string();
        let exclusive = cmd.exclusive();
        let job = move || async move { this.run(&id, cmd).await };
        let r = if exclusive {
            self.exec.run_exclusive(vm_id, job).await
        } else {
            self.exec.run(vm_id, job).await
        };
        r.unwrap_or_else(|e| match e {
            ExecError::MigrationBusy => Err(StepError::new(
                409,
                "migration_busy",
                "slot migration in progress",
            )),
            other => Err(StepError::new(500, "slot_job_failed", &other.to_string())),
        })
    }

    /// Runs exclusively on `vm_id`'s slot queue to serialize teardown/cleanup with create/restore.
    pub async fn run_exclusive_op<F, Fut, T>(
        &self,
        vm_id: &str,
        f: F,
    ) -> Result<T, crate::executor::ExecError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let _guard = self.exec.acquire_exclusive(vm_id).await?;
        Ok(f().await)
    }

    pub async fn restore_from_trash(
        &self,
        entry: &str,
    ) -> Result<crate::trash::TrashEntry, crate::trash::TrashError> {
        self.deps
            .trash
            .restore_with_executor(entry, &self.exec)
            .await
    }

    pub async fn run(&self, vm_id: &str, cmd: SlotCmd) -> CmdResult {
        if let Some(vm) = self.read(vm_id) {
            if migration_blocks(&vm) {
                return Err(StepError::new(
                    409,
                    "migration_busy",
                    "slot migration in progress",
                ));
            }
            if let Some(policy) = self.policy.get() {
                policy.check(&vm, &cmd)?;
            }
        }
        match cmd {
            SlotCmd::Start {
                by,
                bind_subscription,
                actor,
            } => self.start_route(vm_id, by, bind_subscription, &actor).await,
            SlotCmd::Stop { actor } => self.stop_route(vm_id, &actor).await,
            SlotCmd::Recover { internal } => self.recover_route(vm_id, internal).await,
            SlotCmd::Reload => self.reload_route(vm_id).await,
            SlotCmd::Delete { force, actor } => self.delete_route(vm_id, force, &actor).await,
            SlotCmd::Reset { mode, actor } => self.reset_route(vm_id, mode, &actor).await,
            SlotCmd::Patch { body } => self.patch_route(vm_id, &body).await,
            SlotCmd::Restart { bind_subscription } => {
                self.restart_route(vm_id, bind_subscription).await
            }
            SlotCmd::Reboot => self.reboot_route(vm_id).await,
            SlotCmd::Maintain { options } => self.maintain_route(vm_id, &options).await,
        }
    }

    pub(crate) fn now(&self) -> i64 {
        self.deps.clock.now_ms()
    }

    pub(crate) fn read(&self, id: &str) -> Option<JsObject> {
        self.deps.store.read(id).ok().flatten()
    }

    pub(crate) async fn mirror_upsert(&self, vm: &JsObject) {
        if self.deps.mirror.upsert(vm).await.is_err() {
            self.mirror_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    pub(crate) async fn write(&self, id: &str, vm: &JsObject) -> Result<(), StepError> {
        // Mirror the exact record that landed on disk (disk write may have preserved the existing exit).
        let written = self
            .deps
            .store
            .write_kept(id, vm)
            .map_err(|e| StepError::new(500, "vm_write_failed", &e.to_string()))?;
        self.mirror_upsert(&written).await;
        Ok(())
    }

    pub(crate) async fn patch<F>(&self, id: &str, f: F) -> Option<JsObject>
    where
        F: FnOnce(&mut JsObject) -> Patch,
    {
        let out = self.deps.store.patch(id, f).ok().flatten();
        if let Some(vm) = &out {
            self.mirror_upsert(vm).await;
        }
        out
    }

    pub fn read_record(&self, id: &str) -> Option<JsObject> {
        self.read(id)
    }

    pub async fn patch_record<F>(&self, id: &str, f: F) -> Result<Option<JsObject>, String>
    where
        F: FnOnce(&mut JsObject) -> Patch,
    {
        let out = self.deps.store.patch(id, f).map_err(|e| e.to_string())?;
        if let Some(vm) = &out {
            self.mirror_upsert(vm).await;
        }
        Ok(out)
    }

    /// Non-terminal unschedulable reasons only (no `updated_at` stamp, no auto-stop arming).
    pub async fn mark_unschedulable(&self, id: &str, reason: &str, detail: Option<JsValue>) {
        let Some(mut vm) = self.read(id) else {
            return;
        };
        migrate_schedule_record(&mut vm);
        let same = vm
            .get("unschedulable")
            .and_then(|u| u.get("reason"))
            .and_then(JsValue::as_str)
            == Some(reason)
            && detail.as_ref().is_none_or(|d| !d.truthy());
        if !same {
            let _ = apply_unschedulable(&mut vm, reason, detail, self.now());
        }
        let _ = self.write(id, &vm).await;
    }

    pub(crate) fn provider_of(vm: &JsObject) -> &'static str {
        if is_codex_vm(&JsValue::Object(vm.clone())) {
            "openai"
        } else {
            "anthropic"
        }
    }

    pub(crate) fn auto_close_cancelled(
        &self,
        vm: &JsObject,
        id: &str,
        pending: &JsObject,
        reason: &str,
        actor: &str,
    ) {
        let mut meta = JsObject::new();
        meta.set(
            "death_reason",
            pending.get("reason").cloned().unwrap_or(JsValue::Null),
        );
        meta.set(
            "detected_at",
            pending.get("detected_at").cloned().unwrap_or(JsValue::Null),
        );
        meta.set(
            "previous_due_at",
            pending.get("due_at").cloned().unwrap_or(JsValue::Null),
        );
        let mut ev = JsObject::new();
        ev.set("slotId", id);
        ev.set("provider", Self::provider_of(vm));
        ev.set(
            "slotCode",
            vm.get("slot_code")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        ev.set("email", vm_email(vm));
        ev.set("ownerUserId", normalize_owner_id(vm.get("owner_user_id")));
        ev.set("eventType", "auto_close_cancelled");
        ev.set("reason", reason);
        ev.set(
            "detail",
            pending.get("reason").cloned().unwrap_or(JsValue::Null),
        );
        ev.set("actor", actor);
        ev.set("meta", meta);
        ev.set(
            "idempotencyKey",
            format!(
                "auto_close_cancelled:{id}:{}:{reason}",
                str_or_empty(pending.get("detected_at"))
            ),
        );
        self.deps.events.record_event(ev);
    }

    pub(crate) fn iso_now(&self) -> String {
        iso_from_ms(self.now())
    }
}

pub fn vm_email(vm: &JsObject) -> JsValue {
    let v = JsValue::Object(vm.clone());
    let primary = if is_codex_vm(&v) {
        vm.get("codex").and_then(|c| c.get("email"))
    } else {
        vm.get("claude").and_then(|c| c.get("email"))
    };
    primary
        .filter(|e| e.truthy())
        .or_else(|| vm.get("email").filter(|e| e.truthy()))
        .cloned()
        .unwrap_or(JsValue::Null)
}

pub fn normalize_owner_id(v: Option<&JsValue>) -> JsValue {
    match v.filter(|v| v.truthy()) {
        None => JsValue::Null,
        Some(v) => {
            let s = crate::jscompat_local::json::js_trim(&v.to_js_string()).to_string();
            if s.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(s)
            }
        }
    }
}

fn iso_or_null(v: Option<&JsValue>) -> Option<String> {
    match v {
        Some(JsValue::String(s)) => {
            parse_iso_ms(crate::jscompat_local::json::js_trim(s)).map(iso_from_ms)
        }
        Some(JsValue::Number(n)) if n.is_finite() && *n > 0.0 => {
            Some(iso_from_ms(n.floor() as i64))
        }
        _ => None,
    }
}

pub fn parse_iso_ms(s: &str) -> Option<i64> {
    if !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        (!t.is_empty() && t.bytes().all(|c| c.is_ascii_digit())).then(|| t.parse().ok())?
    };
    let y = num(0..4)?;
    if b.get(4) != Some(&b'-') || b.get(7) != Some(&b'-') {
        return None;
    }
    let mo = num(5..7)?;
    let d = num(8..10)?;
    let max_day = days_in_month(y, mo)?;
    if !(1..=max_day).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, mo as u32, d as u32);
    if b.len() == 10 {
        return Some(days * 86_400_000);
    }
    if !matches!(b.get(10), Some(b'T' | b't')) || b.get(13) != Some(&b':') {
        return None;
    }
    let h = num(11..13)?;
    let mi = num(14..16)?;
    let (sec, mut i) = if b.get(16) == Some(&b':') {
        (num(17..19)?, 19)
    } else {
        (0, 16)
    };
    if h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let mut ms = 0i64;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        let mut end = start;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        let frac = s.get(start..end)?;
        if frac.is_empty() {
            return None;
        }
        let padded = format!("{frac:0<3}");
        ms = padded[..3].parse().ok()?;
        i = end;
    }
    let offset_min = match b.get(i) {
        Some(b'Z' | b'z') if i + 1 == b.len() => 0,
        Some(c @ (b'+' | b'-')) if b.len() == i + 6 && b[i + 3] == b':' => {
            let oh = num(i + 1..i + 3)?;
            let om = num(i + 4..i + 6)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let sign = if *c == b'+' { 1 } else { -1 };
            sign * (oh * 60 + om)
        }
        _ => return None,
    };
    Some(days * 86_400_000 + ((h * 60 + mi - offset_min) * 60 + sec) * 1000 + ms)
}

fn days_in_month(y: i64, mo: i64) -> Option<i64> {
    let leap = (y % 4 == 0 && y % 100 != 0) || (y % 400 == 0);
    match mo {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap { 29 } else { 28 }),
        _ => None,
    }
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = (m + 9) % 12;
    let doy = (153 * mp as u64 + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

pub fn pending_auto_stop(vm: &JsObject) -> Option<JsObject> {
    let raw = vm.get("auto_stop")?.as_object()?;
    let state = raw
        .get("state")
        .and_then(JsValue::as_str)
        .map(|s| crate::jscompat_local::json::js_trim(s).to_lowercase())?;
    if state != "pending" {
        return None;
    }
    let reason = raw
        .get("reason")
        .and_then(JsValue::as_str)
        .map(|s| crate::jscompat_local::json::js_trim(s).to_lowercase())?;
    let ok_reason = !reason.is_empty()
        && reason.len() <= 64
        && reason.as_bytes()[0].is_ascii_alphanumeric()
        && reason.bytes().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-')
        });
    if !ok_reason {
        return None;
    }
    let detected = iso_or_null(raw.get("detected_at"))?;
    let due = iso_or_null(raw.get("due_at"))?;
    let mut out = JsObject::new();
    out.set("state", "pending");
    out.set("reason", reason);
    out.set("detected_at", detected);
    out.set("due_at", due);
    Some(out)
}
