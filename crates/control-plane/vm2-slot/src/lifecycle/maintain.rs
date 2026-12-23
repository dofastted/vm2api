//! `SlotCmd::Maintain`: one slot of `vm-maintain`, executed on the slot's queue.
//!
//! Record changes go through [`SlotLifecycle::patch_record`] and are decided on the record read
//! inside the record lock. A disk expansion or a rebuild runs under `with_maintenance` (hold,
//! watchdog hold, drain) and never goes through the stop / restart routes: those record 关机 and would
//! turn scheduling back on at the next start.

use std::fs;
use std::path::Path;
use std::time::Duration;

use super::ports::MaintainPort;
use super::power::exit_error;
use super::{Done, SlotLifecycle, StartBy, StepError};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::json_bridge::from_serde;
use crate::kind::{is_codex_vm, is_host_runtime, is_kvm_runtime, str_or_empty};
use crate::machine_spec::SystemRandom;
use crate::maintain::{
    ConfigCtx, ContainerFacts, DiskKind, Finding, HostDisk, Item, Options, df_probes, disk_target,
    fix_record, inspect_host_disk, parse_df, record_drift, remove_rollback_dirs, rerun_command,
    runtime_drift,
};
use crate::vm_file::Patch;

const EXPAND_POLL: Duration = Duration::from_secs(1);

/// What the inspection decided beyond the report.
struct Plan {
    host: HostDisk,
    container: Result<Option<ContainerFacts>, String>,
    routing: JsValue,
    resize: bool,
    needs_recreate: bool,
    status: Option<&'static str>,
}

impl SlotLifecycle {
    pub(crate) async fn maintain_route(
        &self,
        id: &str,
        options: &Options,
    ) -> Result<Done, StepError> {
        let port = self.deps.runtime.maintain().ok_or_else(|| {
            StepError::new(
                503,
                "slot_runtime_unwired",
                "slot maintenance is not available",
            )
        })?;
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let (mut item, plan) = self.maintain_inspect(port, &vm, options).await;
        if options.apply {
            self.maintain_apply(port, id, options, &mut item, &plan)
                .await;
            item.status = self
                .read(id)
                .map(|vm| str_or_empty(vm.get("status")))
                .filter(|s| !s.is_empty());
        }
        let mut extra = JsObject::new();
        extra.set("item", from_serde(&item.to_json()));
        Ok(Done {
            vm: self.read(id),
            extra,
            status: 200,
        })
    }

    async fn maintain_inspect(
        &self,
        port: &dyn MaintainPort,
        vm: &JsObject,
        options: &Options,
    ) -> (Item, Plan) {
        let env = &self.deps.env;
        let value = JsValue::Object(vm.clone());
        let local = !vm.get("node_id").is_some_and(JsValue::truthy);
        let hosted = is_host_runtime(&value);
        let kvm = is_kvm_runtime(&value);
        let routing = port.routing();
        let container = if local && !hosted {
            port.container(vm).await
        } else {
            Ok(None)
        };
        let facts = container.as_ref().ok().and_then(Option::as_ref);
        let host = inspect_host_disk(&self.deps.project_root, &value, env);
        let mut item = Item::of(&value, env);
        item.target_gb = kvm.then(|| crate::capacity::slot_disk_gb(&value, &routing));
        if options.has("config") {
            let random = SystemRandom;
            let ctx = ConfigCtx {
                project_root: &self.deps.project_root,
                routing: &routing,
                env,
                container: facts.map(|f| &f.inspected),
                host: &host,
                random: &random,
            };
            if kvm {
                let target = disk_target(&value, &routing, &host, env);
                item.target_gb = Some(target.gb);
                if let Some(f) = target.finding {
                    item.push(f, Some("fix_disk_gb_config"));
                }
            } else {
                // Node reports no target for a slot without a host disk.
                item.target_gb = None;
            }
            for (finding, action) in record_drift(vm, &ctx) {
                item.push(finding, action);
            }
        }
        let mut resize = false;
        if options.has("disk") && local {
            let mut df = None;
            if facts.is_some_and(|f| f.inspected.info.running) {
                for path in df_probes(&value, env) {
                    df = port.guest_df(vm, &path).await.and_then(|o| parse_df(&o));
                    if df.is_some() {
                        break;
                    }
                }
            }
            resize = item.inspect_disk(&host, df, options.disk_warn_pct);
        }
        let mut needs_recreate = false;
        let mut status = None;
        if options.has("runtime") && local && !hosted {
            let drift = runtime_drift(&value, &container, item.target_gb, env);
            item.findings.extend(drift.findings);
            for action in drift.planned {
                item.plan(action);
            }
            needs_recreate = drift.needs_recreate;
            status = drift.status;
            if !is_codex_vm(&value) && port.wrap_cli_missing(vm) {
                item.push(
                    Finding {
                        code: "wrap_cli_missing",
                        severity: "fixable",
                        detail: "wrap CLI payload missing or incomplete".into(),
                    },
                    Some("materialize_wrap_cli"),
                );
            }
            if needs_recreate {
                if options.recreate_outdated || resize {
                    item.plan("recreate_container");
                } else {
                    item.plan("needs_recreate");
                    item.deferred = true;
                }
            }
        }
        let plan = Plan {
            host,
            container,
            routing,
            resize,
            needs_recreate,
            status,
        };
        (item, plan)
    }

    async fn maintain_apply(
        &self,
        port: &dyn MaintainPort,
        id: &str,
        options: &Options,
        item: &mut Item,
        plan: &Plan,
    ) {
        let grow = options.has("disk")
            && item.kvm_mode.is_some()
            && item
                .target_gb
                .is_some_and(|t| t > item.config_gb.unwrap_or(0.0));
        if options.has("config") || grow {
            self.maintain_fix_record(id, options, item, plan).await;
            // A record that was not written must not be followed by a disk or runner change.
            if item.error.is_some() {
                return;
            }
        }
        if options.has("runtime") && item.planned.contains(&"materialize_wrap_cli") {
            match self.read(id).map(|vm| port.materialize_wrap_cli(&vm)) {
                Some(Ok(())) => item.done("materialize_wrap_cli"),
                Some(Err(e)) => item.error = Some(e),
                None => item.error = Some("vm not found".into()),
            }
        }
        if item.error.is_some() {
            return;
        }
        let info = plan
            .container
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|f| &f.inspected.info);
        let running = info.is_some_and(|i| i.running || i.restarting);
        let recorded_running = self
            .read(id)
            .is_some_and(|vm| str_or_empty(vm.get("status")) == "running");
        if options.has("disk") && plan.resize && !options.no_resize {
            // custom-erofs expands only while booting, and an interrupted expansion leaves the
            // runner stopped with the slot still recorded running: the rerun boots it again.
            let start_after =
                running || (recorded_running && plan.host.kind == DiskKind::StateExt4);
            if plan.host.kind == DiskKind::StateExt4 && !start_after {
                item.deferred = true;
                return;
            }
            if plan.host.kind == DiskKind::StateExt4 && !self.runner_expands(port, id, item).await {
                return;
            }
            if start_after {
                if let Err(e) = self.maintain_boot_check(id) {
                    defer_refused_boot(item, &e);
                    return;
                }
            }
            let target = item.target_gb.map_or(0, |g| g as u64);
            let out = self
                .with_maintenance(id, |_tag| {
                    self.maintain_resize(port, id, plan.host.clone(), target, running, start_after)
                })
                .await;
            match out {
                Ok(()) => {
                    item.done(if plan.host.kind == DiskKind::StateExt4 {
                        "resize_state_ext4"
                    } else {
                        "resize_qcow2"
                    });
                    if start_after {
                        item.done("recreate_container");
                    }
                }
                Err(e) => window_failed(item, e),
            }
        } else if options.has("runtime") && plan.needs_recreate && options.recreate_outdated {
            // A stopped slot stays stopped; its next start evaluates the same drift.
            if !running && !recorded_running {
                item.deferred = true;
            } else if let Err(e) = self.maintain_boot_check(id) {
                defer_refused_boot(item, &e);
            } else {
                match self
                    .with_maintenance(id, |_tag| self.maintain_rebuild(id))
                    .await
                {
                    Ok(()) => item.done("recreate_container"),
                    Err(e) => window_failed(item, e),
                }
            }
        }
        if let Some(status) = plan.status {
            if item.error.is_none() && !item.applied.contains(&"recreate_container") {
                let written = self
                    .patch_record(id, |record| {
                        record.set("status", status);
                        Patch::Mutated
                    })
                    .await;
                match record_written(written) {
                    Ok(()) => item.done(if status == "stopped" {
                        "sync_stopped_status"
                    } else {
                        "sync_running_status"
                    }),
                    Err(e) => item.error = Some(e),
                }
            }
        }
    }

    async fn maintain_fix_record(&self, id: &str, options: &Options, item: &mut Item, plan: &Plan) {
        let env = &self.deps.env;
        if let Some(vm) = self.read(id) {
            if remove_rollback_dirs(&self.deps.project_root, &JsValue::Object(vm)) {
                item.done("cleanup_rollback_dirs");
            }
        }
        let random = SystemRandom;
        let ctx = ConfigCtx {
            project_root: &self.deps.project_root,
            routing: &plan.routing,
            env,
            container: plan
                .container
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .map(|f| &f.inspected),
            host: &plan.host,
            random: &random,
        };
        let config = options.has("config");
        let measured = item.df.clone();
        let mut applied = Vec::new();
        let mut stored_gb = None;
        let written = self
            .patch_record(id, |record| {
                (applied, stored_gb) = fix_record(
                    record,
                    &ctx,
                    config,
                    measured.as_ref(),
                    options.disk_warn_pct,
                );
                if applied.is_empty() {
                    Patch::Skip
                } else {
                    Patch::Mutated
                }
            })
            .await;
        if let Err(e) = record_written(written) {
            item.error = Some(e);
            return;
        }
        for action in applied {
            item.done(action);
        }
        // What the record now says is what the disk is expanded to.
        if let Some(gb) = stored_gb {
            item.target_gb = Some(gb);
        }
    }

    async fn maintain_resize(
        &self,
        port: &dyn MaintainPort,
        id: &str,
        host: HostDisk,
        target_gb: u64,
        running: bool,
        start_after: bool,
    ) -> Result<(), StepError> {
        if running {
            self.maintain_stop(id).await?;
        }
        if host.kind == DiskKind::Qcow2 {
            if let Err(mut e) = self.maintain_grow_overlay(port, id, &host, target_gb).await {
                // The slot was stopped for this: whatever went wrong, boot it again (qemu-img
                // leaves a readable image behind). Not while a guest still holds the disk.
                if start_after && e.code != "slot_still_running" {
                    if let Err(again) = self.maintain_start(id, false).await {
                        e.message = format!(
                            "{}; restart after failed resize also failed: {}",
                            e.message, again.message
                        );
                    }
                }
                return Err(e);
            }
        }
        if !start_after {
            return Ok(());
        }
        // custom-erofs: the rebuild decision of a stopped runner carries the new disk size and
        // `kin-kvm-entry` expands the filesystem before the guest starts.
        let started = self.maintain_start(id, false).await;
        if host.kind != DiskKind::StateExt4 {
            return started;
        }
        let out = match started {
            Ok(()) => self.wait_expanded(id, target_gb, port.expand_wait()).await,
            Err(e) => Err(e),
        };
        out.map_err(|mut e| {
            e.message = format!(
                "{}; the state disk is not expanded yet and data is kept. Rerun: {}",
                e.message,
                rerun_command(&self.deps.env, "disk", id)
            );
            e
        })
    }

    /// `qemu-img resize` of a stopped slot's overlay, then its recorded size.
    async fn maintain_grow_overlay(
        &self,
        port: &dyn MaintainPort,
        id: &str,
        host: &HostDisk,
        target_gb: u64,
    ) -> Result<(), StepError> {
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        // Never resize a disk a guest may still have open.
        if port
            .container(&vm)
            .await
            .map_err(|e| StepError::new(502, "docker_inspect_error", &e))?
            .is_some_and(|c| c.inspected.info.running || c.inspected.info.restarting)
        {
            return Err(StepError::new(
                409,
                "slot_still_running",
                "slot is still running; disk left unchanged",
            ));
        }
        match port.resize_overlay(&vm, target_gb).await {
            Ok(()) => write_overlay_size(host, target_gb),
            Err(e) => Err(e),
        }
        .map_err(|e| StepError::new(500, "disk_resize_failed", &e))
    }

    /// Whether a slot stopped now would boot again: the refusals a boot gives before the runner
    /// starts. Read only (`exit.boot` itself marks the slot `proxy_required` when it refuses).
    pub(super) fn maintain_boot_check(&self, id: &str) -> Result<(), StepError> {
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let value = JsValue::Object(vm.clone());
        if !is_kvm_runtime(&value) && !is_host_runtime(&value) {
            self.deps.runtime.validate_machine(&vm)?;
        }
        if !is_codex_vm(&value) {
            self.deps.runtime.check_crag_license(&vm)?;
        }
        let owner = vm
            .get("owner_user_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        self.deps
            .exit
            .check_boot(id, owner.as_deref())
            .map_err(exit_error)
    }

    /// Whether the boot would expand the state disk. Runners built before `kin-kvm-entry` learned
    /// to expand keep the old size however often they are restarted, so such a slot is left alone.
    async fn runner_expands(&self, port: &dyn MaintainPort, id: &str, item: &mut Item) -> bool {
        let Some(vm) = self.read(id) else {
            item.error = Some("vm not found".into());
            return false;
        };
        match port.runner_without_boot_expand(&vm).await {
            Ok(None) => true,
            Ok(Some(image)) => {
                item.deferred = true;
                item.findings.push(Finding {
                    code: "state_disk_runner_too_old",
                    severity: "warn",
                    detail: format!(
                        "运行镜像 {image} 太旧，不支持开机扩容；槽没有停机，状态盘保持原大小"
                    ),
                });
                false
            }
            Err(e) => {
                item.error = Some(format!("runner image check failed: {e}"));
                false
            }
        }
    }

    /// A started runner container does not mean the filesystem was expanded.
    async fn wait_expanded(
        &self,
        id: &str,
        target_gb: u64,
        wait: Duration,
    ) -> Result<(), StepError> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let vm = self
                .read(id)
                .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
            let host = inspect_host_disk(
                &self.deps.project_root,
                &JsValue::Object(vm),
                &self.deps.env,
            );
            if !host.resize_pending && host.bytes.is_some_and(|b| b >= target_gb << 30) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(StepError::new(
                    500,
                    "disk_resize_unconfirmed",
                    "the runner did not finish expanding the state disk",
                ));
            }
            tokio::time::sleep(EXPAND_POLL).await;
        }
    }

    async fn maintain_rebuild(&self, id: &str) -> Result<(), StepError> {
        self.maintain_stop(id).await?;
        self.maintain_start(id, true).await
    }

    async fn maintain_stop(&self, id: &str) -> Result<(), StepError> {
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let halt = self.deps.runtime.stop(&vm).await;
        if halt.ok {
            Ok(())
        } else {
            Err(StepError::new(
                500,
                "runtime_stop_failed",
                halt.error.as_deref().unwrap_or("runtime stop failed"),
            ))
        }
    }

    /// Boot as the watchdog would (`StartBy::Auto`): the slot's scheduling switches stay as the
    /// operator left them.
    async fn maintain_start(&self, id: &str, rebuild: bool) -> Result<(), StepError> {
        if rebuild {
            self.power_on_rebuilt(id, StartBy::Auto).await?;
        } else {
            self.power_on(id, StartBy::Auto, false).await?;
        }
        Ok(())
    }
}

/// The slot would not come back: leave it and its disk alone, and say why.
fn defer_refused_boot(item: &mut Item, e: &StepError) {
    item.deferred = true;
    item.findings.push(Finding {
        code: "maintain_boot_refused",
        severity: "warn",
        detail: format!(
            "{}: {}; nothing was stopped or resized, fix this and rerun",
            e.code, e.message
        ),
    });
}

/// A maintenance window that could not be used. A drain timeout means nothing was touched:
/// the next run does it.
fn window_failed(item: &mut Item, e: StepError) {
    if e.code == "slot_drain_timeout" {
        item.deferred = true;
        item.findings.push(Finding {
            code: "slot_drain_timeout",
            severity: "warn",
            detail: format!("{}; nothing was stopped or resized, rerun later", e.message),
        });
    } else {
        item.error = Some(format!("{}: {}", e.code, e.message));
    }
}

fn record_written(out: Result<Option<JsObject>, String>) -> Result<(), String> {
    match out {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err("vm not found".into()),
        Err(e) => Err(format!("vm record write failed: {e}")),
    }
}

/// `kin-kvm-entry` rebuilds (erases) the overlay when this file is missing or unreadable:
/// write it only after a successful resize, whole.
fn write_overlay_size(host: &HostDisk, target_gb: u64) -> Result<(), String> {
    let dir = host
        .path
        .as_deref()
        .and_then(Path::parent)
        .ok_or("overlay directory unknown")?;
    let tmp = dir.join(".overlay.size.tmp");
    fs::write(&tmp, format!("{target_gb}\n"))
        .and_then(|()| fs::rename(&tmp, dir.join("overlay.size")))
        .map_err(|e| format!("overlay.size write failed: {e}"))
}
