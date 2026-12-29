//! Start, stop, recover, reload.
//!
//! * start — `POST /vms/:id/start` (panel-routes.mjs:9629) around
//!   `powerOnSlot` (slot-recovery.mjs:451);
//! * stop — `POST /vms/:id/stop` (:9781);
//! * recover — `POST /vms/:id/recover` (:9738) around `recoverSlot`
//!   (slot-recovery.mjs:562) and `withSlotMaintenance` (slot-maintenance.mjs:70);
//! * reload — `POST /vms/:id/reload` (:6205).
//!
//! The only change against Node is the exit rule: a boot keeps the recorded
//! exit or stops with `proxy_unavailable` (DIFFERENCES.md D1/D13); Node's
//! `ensureBoundToVm` may move the slot to another proxy.

use crate::exit::ExitError;
use crate::exit_control::{BootKind, ControlError};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::{is_codex_vm, is_host_codex_slot, is_host_runtime, is_kvm_runtime, str_or_empty};
use crate::schedule_state::{
    HOLD_MAINTENANCE, apply_clear_unschedulable, apply_hold, apply_schedule_off,
    apply_unschedulable, derive_schedule_fields, migrate_schedule_record, panel_hold_id,
    runtime_hold_tag, take_suspended_panel_hold,
};
use crate::vm_file::Patch;

use super::{Done, SlotLifecycle, StartBy, StartOpts, StepError, pending_auto_stop};

/// What `powerOnSlot` returns on success.
pub struct PoweredOn {
    pub vm: JsObject,
    pub boot: super::Boot,
}

/// `beforeStop(getVm(projectRoot, id))` of `recoverSlot` (slot-recovery.mjs:600): runs under the
/// maintenance hold, after the drain, before anything is stopped. `Err` aborts the recover with
/// that error (Node's `{ ok: false, status, code, error }`; nothing was stopped).
pub type RecoverBeforeStop =
    Box<dyn FnOnce(Option<JsObject>) -> super::BoxFut<'static, Result<(), StepError>> + Send>;

/// `verifyAfter(getVm(projectRoot, id) || current)` (slot-recovery.mjs:699): only after a fully
/// successful recover; its value is the result's `post_verify`.
pub type RecoverVerifyAfter =
    Box<dyn FnOnce(Option<JsObject>) -> super::BoxFut<'static, JsValue> + Send>;

/// `recoverSlot({ internal, clearUnschedulable, beforeStop, verifyAfter })` options. The panel route
/// uses the defaults (`clearUnschedulable: true`, no hooks); the CRAG zombie guard (vm2-slotjobs)
/// passes `internal`, `keep_unschedulable` and both hooks.
#[derive(Default)]
pub struct RecoverOpts {
    pub internal: bool,
    /// `clearUnschedulable: false`: a successful recover leaves 不可调度 as it was.
    pub keep_unschedulable: bool,
    pub before_stop: Option<RecoverBeforeStop>,
    pub verify_after: Option<RecoverVerifyAfter>,
}

/// `{ ok: true, report, post_verify? }` of `recoverSlot`.
pub struct Recovered {
    pub report: JsObject,
    pub post_verify: Option<JsValue>,
}

fn changed_grant() -> StepError {
    StepError::new(409, "account_changed", "授权已变更，请刷新后重试")
}

fn same_owner(original: &JsObject, current: &JsObject) -> bool {
    let codex = is_codex_vm(&JsValue::Object(original.clone()));
    codex == is_codex_vm(&JsValue::Object(current.clone()))
        && (!codex
            || (original.get("id") == current.get("id")
                && ["_token_version", "chatgpt_account_id"].iter().all(|key| {
                    original.get("codex").and_then(|v| v.get(key))
                        == current.get("codex").and_then(|v| v.get(key))
                })))
}

fn boot_kind(by: StartBy) -> BootKind {
    match by {
        StartBy::Start => BootKind::Start,
        StartBy::RecoverOk => BootKind::Recover,
        StartBy::Migration => BootKind::MigrationStart,
        StartBy::Auto => BootKind::Revive,
        StartBy::Restart => BootKind::Restart,
    }
}

/// Map an exit refusal to Node's response (`proxy_required`) or the Rust-only
/// `proxy_unavailable` (bound exit unusable, never replaced).
pub fn exit_error(e: ControlError) -> StepError {
    match e {
        ControlError::VmNotFound => StepError::new(404, "vm_not_found", "vm not found"),
        ControlError::ProxyRequired => StepError::new(
            409,
            "proxy_required",
            "No SOCKS5 is bound or free for this VM",
        ),
        ControlError::Exit(ExitError::ProxyUnavailable { proxy_id, reason }) => StepError::new(
            409,
            "proxy_unavailable",
            &format!("bound proxy {proxy_id} is unavailable ({reason}); rebind it explicitly"),
        ),
        other => StepError::new(409, "proxy_required", &other.to_string()),
    }
}

fn manual_boot_error(mut error: StepError, internal: bool) -> StepError {
    let reason = match error.code.as_str() {
        "proxy_unavailable" => "绑定的代理不可用，请检查或重新绑定代理",
        "proxy_required" => "缺少可用的代理，请先绑定代理",
        _ => return error,
    };
    error.message = if internal {
        format!("{reason}（{}）", error.message)
    } else {
        format!("{reason}，详情请联系管理员查看")
    };
    error
}

/// Keys of the runtime object that changed between two snapshots
/// (`isDeepStrictEqual` per key, insertion order of `new Set([...a, ...b])`).
fn runtime_keys(a: &JsObject, b: &JsObject) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for k in a.keys().chain(b.keys()) {
        if !keys.iter().any(|x| x == k) {
            keys.push(k.to_string());
        }
    }
    keys
}

impl SlotLifecycle {
    /// `powerOnSlot({ projectRoot, id, proxyPool, routing, fillTimezone, by, runtimeOptions })`.
    pub async fn power_on(
        &self,
        id: &str,
        by: StartBy,
        bind_subscription: bool,
    ) -> Result<PoweredOn, StepError> {
        self.power_on_with(id, by, bind_subscription, None).await
    }

    /// `powerOnSlot({ ..., runtimeOptions: { pinnedImageId } })`: a cold migration boots the
    /// node slot on the exact image id it was checked against (vm2-cluster S10b).
    pub async fn power_on_with(
        &self,
        id: &str,
        by: StartBy,
        bind_subscription: bool,
        pinned_image_id: Option<String>,
    ) -> Result<PoweredOn, StepError> {
        self.power_on_checked(id, by, bind_subscription, pinned_image_id, None, false)
            .await
    }

    /// [`Self::power_on`] with a forced container rebuild (slot maintenance).
    pub(crate) async fn power_on_rebuilt(
        &self,
        id: &str,
        by: StartBy,
    ) -> Result<PoweredOn, StepError> {
        self.power_on_checked(id, by, false, None, None, true).await
    }

    async fn power_on_checked(
        &self,
        id: &str,
        by: StartBy,
        bind_subscription: bool,
        pinned_image_id: Option<String>,
        recovery: Option<&JsObject>,
        recreate: bool,
    ) -> Result<PoweredOn, StepError> {
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        if recovery.is_some_and(|old| !same_owner(old, &vm)) {
            return Err(changed_grant());
        }
        let vm_val = JsValue::Object(vm.clone());
        if !is_kvm_runtime(&vm_val) && !is_host_runtime(&vm_val) {
            self.deps.runtime.validate_machine(&vm)?;
        }
        let owner = vm
            .get("owner_user_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        if let Err(e) = self.deps.exit.boot(id, boot_kind(by), owner.as_deref()) {
            // The controller may have marked `proxy_required`; mirror it to PG as is.
            if let Some(cur) = self.read(id) {
                self.mirror_upsert(&cur).await;
            }
            return Err(exit_error(e));
        }
        // Node `bindVmProxy` always rewrites the record (same exit → same fields).
        self.patch(id, |record| {
            if recovery.is_some_and(|old| !same_owner(old, record)) {
                return Patch::Skip;
            }
            Patch::Mutated
        })
        .await;
        self.deps.runtime.fill_timezone(id).await;
        let vm = self.read(id).unwrap_or(vm);
        if recovery.is_some_and(|old| !same_owner(old, &vm)) {
            return Err(changed_grant());
        }
        let runtime_before = vm
            .get("runtime")
            .and_then(JsValue::as_object)
            .cloned()
            .unwrap_or_default();
        let boot = self
            .deps
            .runtime
            .start_ready(
                &vm,
                StartOpts {
                    recreate,
                    bind_subscription,
                    by: "power_on",
                    pinned_image_id,
                    allow_missing_credential: false,
                    use_installed_crag: false,
                },
            )
            .await;
        if !boot.ok || boot.kernel_ok == Some(false) {
            return Err(StepError {
                status: boot.status.unwrap_or(500),
                code: boot
                    .code
                    .clone()
                    .or_else(|| boot.kernel_code.clone())
                    .unwrap_or_else(|| "runtime_start_failed".into()),
                message: boot
                    .error
                    .clone()
                    .or_else(|| boot.kernel_error.clone())
                    .unwrap_or_else(|| "runtime start failed".into()),
            });
        }
        let has_cred = self.deps.credentials.has_schedulable_credential(&vm);
        let now = self.now();
        let runtime = boot.runtime.clone();
        let updated = self
            .patch(id, |record| {
                if recovery.is_some_and(|old| !same_owner(old, record)) {
                    return Patch::Skip;
                }
                migrate_schedule_record(record);
                if matches!(by, StartBy::Start | StartBy::Restart)
                    && record.get("schedule_off_reason").and_then(JsValue::as_str)
                        == Some("stopped")
                {
                    record.remove("schedule_off");
                    record.remove("schedule_off_reason");
                }
                let reason =
                    str_or_empty(record.get("unschedulable").and_then(|u| u.get("reason")));
                if !has_cred {
                    let _ = apply_unschedulable(record, "no_credential", None, now);
                } else if by == StartBy::RecoverOk {
                    let _ = apply_clear_unschedulable(record, "recover_ok", now);
                } else if matches!(by, StartBy::Start | StartBy::Restart)
                    && reason == "runtime_start_failed"
                {
                    let _ = apply_clear_unschedulable(record, "operator", now);
                } else if by != StartBy::Migration {
                    let _ = apply_clear_unschedulable(record, "credential_present", now);
                }
                derive_schedule_fields(record, true);
                let mut next = JsObject::new();
                next.set("status", "running");
                if let Some(rt) = &runtime {
                    let current = record
                        .get("runtime")
                        .and_then(JsValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut merged = rt.clone();
                    for k in runtime_keys(&runtime_before, &current) {
                        if current.get(&k) == runtime_before.get(&k) {
                            continue;
                        }
                        match current.get(&k) {
                            Some(v) => merged.set(k.as_str(), v.clone()),
                            None => {
                                merged.remove(&k);
                            }
                        }
                    }
                    next.set("runtime", merged);
                }
                Patch::Assign(next)
            })
            .await
            .unwrap_or(vm);
        if recovery.is_some_and(|old| !same_owner(old, &updated)) {
            return Err(changed_grant());
        }
        Ok(PoweredOn { vm: updated, boot })
    }

    /// `POST /vms/:id/start`.
    pub(crate) async fn start_route(
        &self,
        id: &str,
        by: StartBy,
        bind_subscription: bool,
        actor: &str,
    ) -> Result<Done, StepError> {
        // H11-WDSTALE: an automatic boot (watchdog / activation revive) decides from a record
        // snapshot taken before it queued; an operator stop that ran on this queue in between has
        // already recorded `stopped`. Re-read here, on the slot's queue, and boot only a slot that
        // is still recorded `running`. Recover's own power-on calls `power_on` directly and is not
        // affected.
        if by == StartBy::Auto {
            let status = self
                .read(id)
                .map(|vm| str_or_empty(vm.get("status")).to_lowercase());
            if status.as_deref() != Some("running") {
                let now = status.as_deref().unwrap_or("missing").to_owned();
                return Err(StepError::new(
                    409,
                    "revive_not_running",
                    &format!("slot is recorded {now:?}; automatic boot skipped"),
                ));
            }
        }
        let started = self.power_on(id, by, bind_subscription).await?;
        self.deps.watchdog.release_install_hold(id);
        if let Some(pending) = pending_auto_stop(&started.vm) {
            // deadSlotReaper.cancelVmAutoStop({ clear: true }) / the inline fallback.
            if let Some(mut cur) = self.read(id) {
                if pending_auto_stop(&cur).is_some() {
                    cur.remove("auto_stop");
                    cur.set("updated_at", self.iso_now());
                    let _ = self.write(id, &cur).await;
                    self.auto_close_cancelled(&cur, id, &pending, "manual_start", actor);
                }
            }
        }
        let vm = self.read(id).unwrap_or(started.vm);
        let mut ev = JsObject::new();
        ev.set("slotId", id);
        ev.set("provider", Self::provider_of(&vm));
        ev.set(
            "isHealthy",
            vm.get("schedulable") != Some(&JsValue::Bool(false))
                && !vm.get("unschedulable").is_some_and(JsValue::truthy),
        );
        ev.set("state", "started");
        ev.set("reason", "manual_start");
        ev.set("actor", actor);
        self.deps.events.credential_state_change(ev);
        let mut extra = JsObject::new();
        extra.set("boot_ok", started.boot.ok);
        if let Some(b) = &started.boot.public_view {
            extra.set("boot", b.clone());
        }
        Ok(Done {
            vm: Some(vm),
            extra,
            status: 200,
        })
    }

    /// `POST /vms/:id/stop`.
    pub(crate) async fn stop_route(&self, id: &str, actor: &str) -> Result<Done, StepError> {
        let initial = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let halt = self.deps.runtime.stop(&initial).await;
        if !halt.ok {
            return Err(StepError::new(
                500,
                "runtime_stop_failed",
                halt.error.as_deref().unwrap_or("runtime stop failed"),
            ));
        }
        // Re-read after the await: hot-path writes during the stop are kept.
        let mut vm = self.read(id).unwrap_or(initial);
        vm.set("status", "stopped");
        let have_rt = matches!(vm.get("runtime"), Some(JsValue::Object(_)));
        if have_rt || halt.runtime.is_some() {
            let mut rt = vm
                .get("runtime")
                .and_then(JsValue::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(h) = &halt.runtime {
                rt.assign(h);
            }
            rt.set("stopped", true);
            rt.set("pid", JsValue::Null);
            rt.set("ip", JsValue::Null);
            vm.set("runtime", rt);
        }
        let pending = pending_auto_stop(&vm);
        if pending.is_some() {
            vm.remove("auto_stop");
        }
        migrate_schedule_record(&mut vm);
        apply_schedule_off(&mut vm, true, Some("stopped"), self.now(), true);
        self.write(id, &vm).await?;
        if let Some(p) = &pending {
            self.auto_close_cancelled(&vm, id, p, "manual_stop", actor);
        }
        self.deps.runtime.release_stopped_seat(&vm).await;
        let mut ev = JsObject::new();
        ev.set("slotId", id);
        ev.set("provider", Self::provider_of(&vm));
        ev.set("isHealthy", false);
        ev.set("state", "stopped");
        ev.set("reason", "manual_stop");
        ev.set("actor", actor);
        self.deps.events.credential_state_change(ev);
        let mut extra = JsObject::new();
        extra.set("halt", halt.action.clone());
        if let Some(h) = &halt.public_view {
            extra.set("halt_view", h.clone());
        }
        Ok(Done {
            vm: Some(vm),
            extra,
            status: 200,
        })
    }

    fn check_boot_exit(&self, id: &str, vm: &JsObject) -> Result<(), StepError> {
        let owner = vm
            .get("owner_user_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        self.deps
            .exit
            .check_boot(id, owner.as_deref())
            .map_err(exit_error)
    }

    pub(super) fn check_boot_before_stop(
        &self,
        id: &str,
        vm: &JsObject,
        bind_subscription: bool,
    ) -> Result<(), StepError> {
        let value = JsValue::Object(vm.clone());
        if !is_kvm_runtime(&value) && !is_host_runtime(&value) {
            self.deps.runtime.validate_machine(vm)?;
        }
        // Runtime admission can bind a missing CRAG license during an authorized restart.
        if !bind_subscription && !is_codex_vm(&value) {
            self.deps.runtime.check_crag_license(vm)?;
        }
        self.check_boot_exit(id, vm)
    }

    /// `POST /vms/:id/restart` (afo/integration-ext.mjs:610-690): stop, record 关机
    /// (`status: stopped`, runtime stopped, `schedule_off` reason `stopped` unless already
    /// manually off), then `powerOnSlot({ by: 'restart' })` and release the kernel-install safety
    /// hold. Unlike `/stop` it leaves a pending auto-stop and the lifecycle events alone.
    pub(crate) async fn restart_route(
        &self,
        id: &str,
        bind_subscription: bool,
    ) -> Result<Done, StepError> {
        let existing = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        self.check_boot_before_stop(id, &existing, bind_subscription)
            .map_err(|e| manual_boot_error(e, false))?;
        let halt = self.deps.runtime.stop(&existing).await;
        if !halt.ok {
            return Err(StepError::new(
                500,
                "runtime_stop_failed",
                halt.error.as_deref().unwrap_or("runtime stop failed"),
            ));
        }
        let now = self.now();
        let halt_rt = halt.runtime.clone();
        self.patch(id, |record| {
            record.set("status", "stopped");
            let have_rt = matches!(record.get("runtime"), Some(JsValue::Object(_)));
            if have_rt || halt_rt.is_some() {
                let mut rt = record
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
                record.set("runtime", rt);
            }
            migrate_schedule_record(record);
            // Preserve an existing manual `schedule_off` (e.g. `manual` or default `disabled`)
            // so the subsequent `power_on(StartBy::Restart)` does not mistake it for a transient
            // restart-induced `stopped` off-state and silently re-enable scheduling.
            if record.get("schedule_off") != Some(&JsValue::Bool(true)) {
                apply_schedule_off(record, true, Some("stopped"), now, true);
            } else {
                derive_schedule_fields(record, true);
            }
            Patch::Mutated
        })
        .await;
        let started = self
            .power_on(id, StartBy::Restart, bind_subscription)
            .await?;
        self.deps.watchdog.release_install_hold(id);
        let mut extra = JsObject::new();
        extra.set("boot_ok", started.boot.ok);
        if let Some(b) = &started.boot.public_view {
            extra.set("boot", b.clone());
        }
        Ok(Done {
            vm: Some(started.vm),
            extra,
            status: 200,
        })
    }

    /// H12-KVMREBOOT: the kernel watchdog's full VM reboot of a local KVM slot whose container runs
    /// but whose guest kernel did not come back from a kernel restart (Node has no such step; its
    /// watchdog only boots a slot whose container is gone). On the slot's queue:
    ///
    /// * re-read the record; not recorded `running` (an operator stop got in first) → 409
    ///   `revive_not_running`, nothing touched (same rule as H11-WDSTALE);
    /// * run the same read-only boot check as maintenance. If it refuses, keep the VM running
    ///   and return the original error so the watchdog can log it and retry later;
    /// * runtime stop (fails → 500 `runtime_stop_failed`). Unlike [`Self::restart_route`] the record
    ///   is not marked `stopped` and `schedule_off` is left alone;
    /// * `power_on(StartBy::Auto)`: the exit port's `boot(BootKind::Revive)` keeps the bound exit or
    ///   refuses the boot, never rebinds; on success the kernel-install safety hold is released
    ///   like a start;
    /// * a failed check or power-on leaves the slot 不可调度 `runtime_start_failed` (detail: error code)
    ///   unless it already carries a reason, so no traffic goes to a dead slot; the watchdog's
    ///   healthy branch lifts that lock once the kernel answers again (`STALE_RUNTIME_LOCK_MS`).
    pub(crate) async fn reboot_route(&self, id: &str) -> Result<Done, StepError> {
        let existing = self.read(id);
        let status = existing
            .as_ref()
            .map(|vm| str_or_empty(vm.get("status")).to_lowercase());
        let Some(existing) = existing.filter(|_| status.as_deref() == Some("running")) else {
            let now = status.as_deref().unwrap_or("missing").to_owned();
            return Err(StepError::new(
                409,
                "revive_not_running",
                &format!("slot is recorded {now:?}; automatic reboot skipped"),
            ));
        };
        if let Err(e) = self.maintain_boot_check(id) {
            self.mark_reboot_failure(id, &e.code).await;
            return Err(e);
        }
        let halt = self.deps.runtime.stop(&existing).await;
        if !halt.ok {
            return Err(StepError::new(
                500,
                "runtime_stop_failed",
                halt.error.as_deref().unwrap_or("runtime stop failed"),
            ));
        }
        match self.power_on(id, StartBy::Auto, false).await {
            Ok(started) => {
                self.deps.watchdog.release_install_hold(id);
                let mut extra = JsObject::new();
                extra.set("halt", halt.action.clone());
                extra.set("boot_ok", started.boot.ok);
                Ok(Done {
                    vm: Some(started.vm),
                    extra,
                    status: 200,
                })
            }
            Err(e) => {
                self.mark_reboot_failure(id, &e.code).await;
                Err(e)
            }
        }
    }

    async fn mark_reboot_failure(&self, id: &str, code: &str) {
        let now = self.now();
        let mut detail = JsObject::new();
        detail.set("code", code);
        self.patch(id, |record| {
            migrate_schedule_record(record);
            if record.get("unschedulable").is_some_and(JsValue::truthy) {
                return Patch::Skip;
            }
            let _ = apply_unschedulable(
                record,
                "runtime_start_failed",
                Some(JsValue::Object(detail)),
                now,
            );
            Patch::Mutated
        })
        .await;
    }

    /// `POST /vms/:id/reload` — the execution layer rewrites worker/kernel
    /// configs and bounces the kernel; no record write here.
    pub(crate) async fn reload_route(&self, id: &str) -> Result<Done, StepError> {
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let r = self.deps.runtime.reload(&vm).await;
        if !r.ok {
            return Err(StepError::new(
                500,
                r.code.as_deref().unwrap_or("reload_failed"),
                r.error.as_deref().unwrap_or("reload failed"),
            ));
        }
        let mut extra = JsObject::new();
        extra.set("id", id);
        extra.set("action", r.action.clone());
        // `reloadSlotReady`'s runtime view, for the panel's `{ id, reload }` answer.
        if let Some(rt) = &r.runtime {
            extra.set("runtime", rt.clone());
        }
        Ok(Done {
            vm: Some(vm),
            extra,
            status: 200,
        })
    }

    /// `POST /vms/:id/recover`: stop → boot under a maintenance hold, then
    /// diagnose, reset the watchdog budget and reopen 不可调度.
    pub(crate) async fn recover_route(&self, id: &str, internal: bool) -> Result<Done, StepError> {
        let r = self
            .recover_with(
                id,
                RecoverOpts {
                    internal,
                    ..RecoverOpts::default()
                },
            )
            .await?;
        Ok(Done {
            vm: self.read(id),
            extra: r.report,
            status: 200,
        })
    }

    /// `recoverSlot` with its options (call it on the slot's queue, like `withVmLock`). After a
    /// successful report whose `post_verify` is not `{ ok: false }`, the scheduler is told and the
    /// kernel-install safety hold released (the route's `resetVmCircuit` /
    /// `releaseKernelInstallSafetyHold`, server.mjs:2056-2059).
    pub async fn recover_with(&self, id: &str, opts: RecoverOpts) -> Result<Recovered, StepError> {
        let RecoverOpts {
            internal,
            keep_unschedulable,
            before_stop,
            verify_after,
        } = opts;
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        {
            let mut set = self.recovering.lock().expect("recovering lock");
            if set.contains(id) {
                return Err(StepError::new(
                    409,
                    "recover_in_progress",
                    "该槽位正在恢复中，请稍候",
                ));
            }
            set.insert(id.to_string());
        }
        struct Guard<'a>(&'a SlotLifecycle, String);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                if let Ok(mut s) = self.0.recovering.lock() {
                    s.remove(&self.1);
                }
            }
        }
        let _guard = Guard(self, id.to_string());
        let vm_val = JsValue::Object(vm.clone());
        if !is_kvm_runtime(&vm_val) && !is_host_runtime(&vm_val) {
            self.deps.runtime.validate_machine(&vm)?;
        }
        if !is_codex_vm(&vm_val) {
            if let Err(mut e) = self.deps.runtime.check_crag_license(&vm) {
                e.status = 403;
                return Err(e);
            }
        }
        self.check_boot_exit(id, &vm)
            .map_err(|e| manual_boot_error(e, internal))?;
        let hooks = RecoverHooks {
            keep_unschedulable,
            before_stop,
            verify_after,
        };
        let (report, post_verify) = self
            .with_maintenance(id, |tag| {
                self.recover_operation(id, vm.clone(), internal, hooks, tag)
            })
            .await?;
        let verified = post_verify
            .as_ref()
            .is_none_or(|p| p.get("ok") != Some(&JsValue::Bool(false)));
        if report.get("ok") == Some(&JsValue::Bool(true)) && verified {
            let recovered = self.read(id);
            let is_codex = is_codex_vm(&vm_val);
            if recovered.as_ref().is_some_and(|cur| !same_owner(&vm, cur)) {
                return Err(changed_grant());
            }
            if is_codex {
                if recovered.is_none() || !self.deps.scheduler.unrest_codex(id, &vm) {
                    return Err(changed_grant());
                }
            } else {
                self.deps.scheduler.unrest_node(&format!("claude_vm:{id}"));
            }
            let key = recovered
                .as_ref()
                .and_then(|v| {
                    if is_codex {
                        v.get("codex").and_then(|c| c.get("chatgpt_account_id"))
                    } else {
                        v.get("claude").and_then(|c| c.get("account_uuid"))
                    }
                })
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_else(|| id.to_string());
            self.deps.scheduler.notify_capacity(&key);
            self.deps.watchdog.release_install_hold(id);
        }
        Ok(Recovered {
            report,
            post_verify,
        })
    }

    /// `withSlotMaintenance`: maintenance hold with a unique tag, watchdog
    /// hold, drain, the operation, then the previous hold restored.
    pub(crate) async fn with_maintenance<'a, F, Fut, T>(
        &'a self,
        id: &'a str,
        op: F,
    ) -> Result<T, StepError>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<T, StepError>> + 'a,
    {
        let (tag, previous) = self.maintenance_enter(id).await?;
        let result = match self.read(id) {
            Some(cur) => match self.deps.runtime.wait_drained(&cur).await {
                Ok(()) => op(tag.clone()).await,
                Err(e) => Err(e),
            },
            None => Err(StepError::new(404, "vm_not_found", "vm not found")),
        };
        self.maintenance_leave(id, &tag, previous).await;
        result
    }

    /// First half of `withSlotMaintenance`: the tagged maintenance hold and the
    /// watchdog hold. Returns the tag and the hold it replaced.
    pub async fn maintenance_enter(
        &self,
        id: &str,
    ) -> Result<(String, Option<JsValue>), StepError> {
        let tag = format!("slot-runtime:{}", uuid_v4());
        let now = self.now();
        let mut previous: Option<JsValue> = None;
        let tag_v = tag.clone();
        let saved = self
            .patch(id, |record| {
                migrate_schedule_record(record);
                let current = record.get("schedule_hold").filter(|h| h.truthy());
                previous = if current.and_then(runtime_hold_tag).is_some()
                    && !self.deps.watchdog.is_held(id)
                {
                    take_suspended_panel_hold(record)
                } else {
                    current.cloned()
                };
                // Cancellation must be able to revoke this snapshot, even across restart.
                if let Some(hold) = previous.as_ref().filter(|h| panel_hold_id(h).is_some()) {
                    record.set(
                        "suspended_panel_hold",
                        JsObject::new()
                            .with("runtime_tag", tag_v.as_str())
                            .with("hold", hold.clone()),
                    );
                }
                let mut d = JsObject::new();
                d.set("tag", tag_v.as_str());
                let _ = apply_hold(record, HOLD_MAINTENANCE, Some(JsValue::Object(d)), now);
                Patch::Mutated
            })
            .await;
        if saved.is_none() {
            return Err(StepError::new(404, "vm_not_found", "vm not found"));
        }
        self.deps.watchdog.hold(id, &tag);
        Ok((tag, previous))
    }

    /// Second half: restore the previous hold (only if ours is still there) and
    /// release the watchdog.
    pub async fn maintenance_leave(&self, id: &str, tag: &str, previous: Option<JsValue>) {
        let held = self.read(id).and_then(|v| {
            v.get("schedule_hold")
                .and_then(|h| h.get("detail"))
                .and_then(|d| d.get("tag"))
                .cloned()
        });
        if held.as_ref().and_then(JsValue::as_str) == Some(tag) {
            self.patch(id, |record| {
                let still = record
                    .get("schedule_hold")
                    .and_then(|h| h.get("detail"))
                    .and_then(|d| d.get("tag"))
                    .and_then(JsValue::as_str)
                    == Some(tag);
                if !still {
                    return Patch::Skip;
                }
                let restore = if previous.as_ref().and_then(panel_hold_id).is_some() {
                    take_suspended_panel_hold(record)
                } else {
                    previous
                };
                match restore {
                    Some(p) => record.set("schedule_hold", p),
                    None => {
                        record.remove("schedule_hold");
                    }
                }
                derive_schedule_fields(record, true);
                Patch::Mutated
            })
            .await;
        }
        self.deps.watchdog.release(id, tag);
    }

    /// Leave nested maintenance in reverse order (innermost first, like Node's nesting).
    pub(crate) async fn maintenance_leave_all(&self, held: Vec<(String, String, Option<JsValue>)>) {
        for (id, tag, prev) in held.into_iter().rev() {
            self.maintenance_leave(&id, &tag, prev).await;
        }
    }

    async fn recover_operation(
        &self,
        id: &str,
        vm: JsObject,
        internal: bool,
        hooks: RecoverHooks,
        _tag: String,
    ) -> Result<(JsObject, Option<JsValue>), StepError> {
        let RecoverHooks {
            keep_unschedulable,
            before_stop,
            verify_after,
        } = hooks;
        // `beforeStop(getVm(projectRoot, id))` before the node / stop / start steps.
        if let Some(guard) = before_stop {
            guard(self.read(id)).await?;
        }
        let mut steps: Vec<JsObject> = Vec::new();
        // `started` / per-step `ms` / `duration_ms` of the report (slot-recovery.mjs:575-704).
        let started = self.now();
        let mut step_t0 = started;
        let step = |steps: &mut Vec<JsObject>,
                    t0: &mut i64,
                    sid: &str,
                    label: &str,
                    r: Result<String, (String, String)>| {
            let mut s = JsObject::new();
            s.set("id", sid);
            s.set("label", label);
            let ok = r.is_ok();
            s.set("ok", ok);
            match r {
                Ok(msg) => {
                    s.set("code", JsValue::Null);
                    s.set("message", msg);
                }
                Err((code, msg)) => {
                    let msg = if internal {
                        msg
                    } else {
                        format!("{label}失败（{code}），详情请联系管理员查看")
                    };
                    s.set("code", code);
                    s.set("message", msg);
                }
            }
            let now = self.now();
            s.set("ms", (now - *t0) as f64);
            *t0 = now;
            steps.push(s);
            ok
        };
        // Node slots (`vm.node_id`, never a host Codex slot): reconnect the link and rebuild the
        // node's Docker bridge and this slot's relays first (`slot-recovery.mjs:636-651`).
        let mut proceed = true;
        let node_id = if is_host_codex_slot(&JsValue::Object(vm.clone())) {
            None
        } else {
            vm.get("node_id")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
        };
        if let Some(node_id) = node_id {
            let linked = match &self.deps.cluster {
                None => Err((
                    "cluster_unavailable".to_string(),
                    "集群未初始化".to_string(),
                )),
                Some(c) => c
                    .ensure_link_ready(&node_id)
                    .await
                    .map(|()| "节点 SSH 已连接".to_string())
                    .map_err(|e| (e.code, e.message)),
            };
            proceed = step(&mut steps, &mut step_t0, "node_link", "连接节点", linked);
            if proceed {
                let healed = match &self.deps.cluster {
                    None => Err((
                        "cluster_unavailable".to_string(),
                        "集群未初始化".to_string(),
                    )),
                    Some(c) => c
                        .heal_slot_bridges(&node_id, id)
                        .await
                        .map(|h| {
                            let names: Vec<&str> = h
                                .iter()
                                .map(|x| {
                                    if x == "bridge" {
                                        "docker 桥"
                                    } else {
                                        "槽位中继"
                                    }
                                })
                                .collect();
                            format!("已重建：{}", names.join("、"))
                        })
                        .map_err(|e| (e.code, e.message)),
                };
                proceed = step(&mut steps, &mut step_t0, "relay", "重建集群桥", healed);
            }
        }
        let after = (keep_unschedulable, verify_after);
        if !proceed {
            return self
                .recover_report(id, vm, steps, false, started, after)
                .await;
        }
        let recovery = is_codex_vm(&JsValue::Object(vm.clone())).then_some(&vm);
        if recovery.is_some() && !self.read(id).is_some_and(|cur| same_owner(&vm, &cur)) {
            return Err(changed_grant());
        }
        let halt = self.deps.runtime.stop(&vm).await;
        proceed = step(
            &mut steps,
            &mut step_t0,
            "stop",
            "关机",
            if halt.ok {
                Ok(match halt.action.as_str() {
                    "absent" => "容器不存在，跳过关机",
                    "already-stopped" => "容器已是停止状态",
                    _ => "已关机",
                }
                .to_string())
            } else {
                Err((
                    "stop_failed".into(),
                    halt.error.clone().unwrap_or_else(|| "关机失败".into()),
                ))
            },
        );
        if proceed {
            let r = match self
                .power_on_checked(id, StartBy::Auto, false, None, recovery, false)
                .await
            {
                Err(e) if e.code == "account_changed" => return Err(e),
                Err(e) => Err((e.code, e.message)),
                Ok(p) => match p.boot.kernel_skipped.as_deref() {
                    Some("no_credential") => Ok("已开机（未导入凭证，内核未启动）".to_string()),
                    _ => Ok("已开机，内核就绪".to_string()),
                },
            };
            proceed = step(&mut steps, &mut step_t0, "start", "开机", r);
            if !proceed {
                let now = self.now();
                self.patch(id, |record| {
                    if !same_owner(&vm, record) {
                        return Patch::Skip;
                    }
                    if !record.get("unschedulable").is_some_and(JsValue::truthy) {
                        let _ = apply_unschedulable(record, "runtime_start_failed", None, now);
                    }
                    Patch::Mutated
                })
                .await;
            }
        }
        self.recover_report(id, vm, steps, proceed, started, after)
            .await
    }

    /// Settle, diagnose, watchdog reset and the report (`recoverSlot` after the steps).
    /// `started` carries the report's `duration_ms` (P6); the one step added here is timed
    /// from just before the watchdog reset, as Node does. `after` = (`!clearUnschedulable`,
    /// `verifyAfter`).
    async fn recover_report(
        &self,
        id: &str,
        vm: JsObject,
        mut steps: Vec<JsObject>,
        proceed: bool,
        started: i64,
        after: (bool, Option<RecoverVerifyAfter>),
    ) -> Result<(JsObject, Option<JsValue>), StepError> {
        let (keep_unschedulable, verify_after) = after;
        let step =
            |steps: &mut Vec<JsObject>, t0: &mut i64, sid: &str, label: &str, msg: String| {
                let mut s = JsObject::new();
                s.set("id", sid);
                s.set("label", label);
                s.set("ok", true);
                s.set("code", JsValue::Null);
                s.set("message", msg);
                let now = self.now();
                s.set("ms", (now - *t0) as f64);
                *t0 = now;
                steps.push(s);
                true
            };
        if proceed && self.deps.recover_settle_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(
                self.deps.recover_settle_ms,
            ))
            .await;
        }
        let current = self.read(id).unwrap_or_else(|| vm.clone());
        if !same_owner(&vm, &current) {
            return Err(changed_grant());
        }
        let diagnosis = self.deps.runtime.diagnose(&current).await;
        if is_codex_vm(&JsValue::Object(vm.clone()))
            && !self.read(id).is_some_and(|cur| same_owner(&vm, &cur))
        {
            return Err(changed_grant());
        }
        let errors: Vec<_> = diagnosis.checks.iter().filter(|c| c.1 == "error").collect();
        let only_old_fault = errors.len() == 1
            && errors[0].0 == "watchdog"
            && errors[0].2.as_deref() == Some("kernel_faulted");
        let mut diag_ok = diagnosis.ok;
        let mut watchdog_reset = false;
        if proceed && (diagnosis.ok || only_old_fault) {
            let faulted = self.deps.watchdog.reset(id);
            let msg = if faulted {
                "已清除内核故障标记与重启计数"
            } else {
                "重启计数已清零"
            };
            // Node times the watchdog step from just before the reset (P6), not from the settle.
            let mut step_t0 = self.now();
            if step(
                &mut steps,
                &mut step_t0,
                "watchdog_reset",
                "重置自动恢复",
                msg.into(),
            ) {
                // The watchdog check is re-read after the reset; the old fault marker is gone.
                diag_ok = !diagnosis
                    .checks
                    .iter()
                    .any(|c| c.1 == "error" && c.0 != "watchdog");
                watchdog_reset = true;
            }
        }
        let ok = steps
            .iter()
            .all(|s| s.get("ok") == Some(&JsValue::Bool(true)))
            && diag_ok;
        if ok && !keep_unschedulable {
            let now = self.now();
            self.patch(id, |record| {
                if !same_owner(&vm, record) {
                    return Patch::Skip;
                }
                let _ = apply_clear_unschedulable(record, "recover_ok", now);
                Patch::Mutated
            })
            .await;
        }
        // `verifyAfter(getVm(projectRoot, id) || current)` only after a fully successful recover.
        let post_verify = match verify_after {
            Some(verify) if ok => Some(verify(Some(self.read(id).unwrap_or(current))).await),
            _ => None,
        };
        let mut report = JsObject::new();
        report.set("vm_id", id);
        report.set("ok", ok);
        report.set(
            "steps",
            JsValue::Array(steps.into_iter().map(JsValue::Object).collect()),
        );
        report.set("diagnosis_ok", diag_ok);
        // The panel answers Node's `{ vm_id, ok, duration_ms, steps, diagnosis }`: after a watchdog
        // reset Node re-derives `ok` / `first_failure` (`{ ...diagnosis, checks, ok, first_failure }`).
        report.set("duration_ms", (self.now() - started) as f64);
        let mut diag = diagnosis.raw.as_object().cloned().unwrap_or_default();
        if watchdog_reset {
            let first = diagnosis
                .checks
                .iter()
                .find(|c| c.1 == "error" && c.0 != "watchdog")
                .map(|c| JsValue::from(c.0.clone()))
                .unwrap_or(JsValue::Null);
            diag.set("ok", diag_ok);
            diag.set("first_failure", first);
        }
        report.set("diagnosis", diag);
        Ok((report, post_verify))
    }
}

/// The recover options that travel into the operation (everything but `internal`).
struct RecoverHooks {
    keep_unschedulable: bool,
    before_stop: Option<RecoverBeforeStop>,
    verify_after: Option<RecoverVerifyAfter>,
}

/// RFC 4122 v4 UUID text (`crypto.randomUUID()`).
pub fn uuid_v4() -> String {
    let mut b = crate::util::random_bytes(16).unwrap_or_else(|_| vec![0u8; 16]);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h = hex::encode(b);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}
