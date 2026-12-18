//! Six-step idempotent slot retirement pipeline (`lock -> drain -> archive -> destroy_and_release
//! -> proxy -> records`), including:
//! - Per-slot serialization lock across explicit calls and leader `sweep_in_flight`
//! - Persisted `opts` (`force`, `skip_drain`, `drain_timeout_sec`) reused on retry/sweep
//! - Package export archival (`archive_slot_from_package`) requiring verified credentials when expected
//! - Fail-closed teardown (`teardown_slot`) and file removal (`remove_slot_files`) before any 7-table
//!   PG record deletion (`delete_vm_db`)
//! - `2.0.214-retire-recheck` egress release verification (`only_if_lost: true`) before erasing records.

use crate::slot_archive::{
    archive_slot_from_package, is_retiring, lifecycle_view, slot_expects_credential,
};
use async_trait::async_trait;
use parking_lot::Mutex as SyncMutex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::schedule_state::{apply_schedule_off, apply_unschedulable};
use vm2_slot::vm_file::Patch;

pub const DEFAULT_DRAIN_TIMEOUT_SEC: u64 = 15;

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for retiring a slot.
#[async_trait]
pub trait SlotRetireRuntime: Send + Sync {
    fn project_root(&self) -> PathBuf;
    fn data_dir(&self) -> PathBuf;
    /// Active slot pointer read via the canonical `active_vm` field in `vms/active.json`.
    fn active_vm_id(&self) -> Option<String>;
    fn proxy_row(&self, proxy_id: &str) -> Option<Value>;
    /// Check / wait for in-flight requests on `vm_id` to drain (`timeout_ms == 0` is a single check).
    async fn wait_drain(&self, vm_id: &str, timeout_ms: u64) -> (bool, u64);
    /// Export the portable slot package (`vm2_slot::package::export_vm_package`) before archiving.
    async fn export_package(&self, vm_id: &str) -> Result<Value, String>;
    /// Teardown the slot's runtime (local docker/kvm/codex/crag or remote node; `force` is only
    /// valid for unreachable remote nodes). Must return `Err` if teardown did not succeed.
    async fn teardown_slot(&self, vm_id: &str, vm: &Value, force: bool) -> Result<Value, String>;
    /// Release the slot's exit binding and reserve `retired_for` for the retired account,
    /// persisting to PG *before* committing in-memory mutations and stopping the proxy egress
    /// when no other slot remains bound.
    ///
    /// When `only_if_lost` is true (`2.0.214-retire-recheck`), verifies BOTH that `vm_id` is not
    /// bound to any proxy AND that `retired_for` still retains this slot's reservation (when the
    /// slot has an account on a non-local proxy). If either was lost (e.g. across a blue/green
    /// colour switch), repairs both idempotently, persists to PG, and stops egress if empty.
    async fn release_proxy(
        &self,
        vm_id: &str,
        vm: &Value,
        only_if_lost: bool,
    ) -> Result<Value, String>;
    /// Atomically move/remove `vms/<id>.json` and `vms/<id>/` from the active slot directory
    /// (e.g. into the recycle bin). Must fail if files cannot be removed so PG rows are never
    /// deleted while the slot record file still exists.
    async fn remove_slot_files(&self, vm_id: &str, actor: &str) -> Result<Value, String>;
    /// Atomically remove the slot across all PG tables (7-table CTE).
    async fn delete_vm_db(&self, vm_id: &str) -> Result<(), String>;
    /// Remove supplier tags, test schedules, active pointer (if pointing to `vm_id`), quota/runtime
    /// state and refresh scheduler caches.
    async fn cleanup_after_retire(&self, vm_id: &str, vm_snapshot: &Value);
    /// Persist lifecycle audit event (PG `credential_lifecycle_events` + structured log).
    async fn record_event(&self, event: Value);
}

#[derive(Clone, Debug)]
pub struct RetireOptions {
    pub actor: String,
    pub source: String,
    pub force: bool,
    pub skip_drain: bool,
    pub drain_timeout_sec: u64,
}

impl Default for RetireOptions {
    fn default() -> Self {
        Self {
            actor: "operator".into(),
            source: "api".into(),
            force: false,
            skip_drain: false,
            drain_timeout_sec: DEFAULT_DRAIN_TIMEOUT_SEC,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RetireOutcome {
    pub ok: bool,
    pub finished: bool,
    pub archived: bool,
    pub status: u16,
    pub code: Option<String>,
    pub error: Option<String>,
    pub retire: Option<Value>,
}

impl RetireOutcome {
    pub fn err(status: u16, code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            ok: false,
            finished: false,
            archived: false,
            status,
            code: Some(code.into()),
            error: Some(error.into()),
            retire: None,
        }
    }
}

fn is_remote_slot(vm: &Value) -> bool {
    vm.get("node_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
}

pub struct SlotRetirer {
    lifecycle: Arc<SlotLifecycle>,
    runtime: Arc<dyn SlotRetireRuntime>,
    slot_locks: SyncMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl SlotRetirer {
    pub fn new(lifecycle: Arc<SlotLifecycle>, runtime: Arc<dyn SlotRetireRuntime>) -> Self {
        Self {
            lifecycle,
            runtime,
            slot_locks: SyncMutex::new(HashMap::new()),
        }
    }

    fn slot_lock(&self, id: &str) -> Arc<AsyncMutex<()>> {
        let mut g = self.slot_locks.lock();
        Arc::clone(
            g.entry(id.to_owned())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn now_ms(&self) -> i64 {
        self.lifecycle.deps.clock.now_ms()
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

    fn other_slot_exists(&self, id: &str) -> bool {
        vm2_slot::vm_file::list_vm_record_files(&self.lifecycle.deps.store.vms_dir())
            .iter()
            .any(|f| f.trim_end_matches(".json") != id)
    }

    fn set_step(&self, id: &str, step: &str, info: Value) {
        let now_iso = crate::jscompat_local::iso_from_ms(self.now_ms());
        let _ = self.lifecycle.deps.store.patch(id, |vm| {
            let mut cur = to_serde(&JsValue::Object(vm.clone()));
            let lc = cur
                .as_object_mut()
                .unwrap()
                .entry("lifecycle")
                .or_insert_with(|| json!({ "state": "retiring", "since": now_iso }));
            if let Some(lc_obj) = lc.as_object_mut() {
                let retire = lc_obj
                    .entry("retire")
                    .or_insert_with(|| json!({ "steps": {} }));
                if let Some(r_obj) = retire.as_object_mut() {
                    let steps = r_obj.entry("steps").or_insert_with(|| json!({}));
                    if let Some(s_obj) = steps.as_object_mut() {
                        s_obj.insert(step.to_owned(), info.clone());
                    }
                    r_obj.insert("updated_at".into(), json!(now_iso));
                }
            }
            if let JsValue::Object(updated) = from_serde(&cur) {
                if let Some(lc_js) = updated.get("lifecycle").cloned() {
                    vm.set("lifecycle", lc_js);
                }
            }
            Patch::Mutated
        });
    }

    fn effective_opts(&self, vm: &Value, fallback: Option<&RetireOptions>) -> RetireOptions {
        let r = vm.pointer("/lifecycle/retire");
        let persisted_opts = r.and_then(|x| x.get("opts"));
        let actor = r
            .and_then(|x| x.get("actor"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback.map(|o| o.actor.clone()))
            .unwrap_or_else(|| "operator".into());
        let source = r
            .and_then(|x| x.get("source"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| fallback.map(|o| o.source.clone()))
            .unwrap_or_else(|| "api".into());
        let force = persisted_opts
            .and_then(|o| o.get("force"))
            .or_else(|| r.and_then(|x| x.get("force")))
            .and_then(Value::as_bool)
            .or_else(|| fallback.map(|o| o.force))
            .unwrap_or(false);
        let skip_drain = persisted_opts
            .and_then(|o| o.get("skip_drain"))
            .and_then(Value::as_bool)
            .or_else(|| fallback.map(|o| o.skip_drain))
            .unwrap_or(false);
        let drain_timeout_sec = persisted_opts
            .and_then(|o| o.get("drain_timeout_sec"))
            .and_then(Value::as_u64)
            .or_else(|| fallback.map(|o| o.drain_timeout_sec))
            .unwrap_or(DEFAULT_DRAIN_TIMEOUT_SEC);
        RetireOptions {
            actor,
            source,
            force,
            skip_drain,
            drain_timeout_sec,
        }
    }

    fn pending_outcome(
        &self,
        id: &str,
        archived: bool,
        code: Option<&str>,
        error: String,
    ) -> RetireOutcome {
        RetireOutcome {
            ok: true,
            finished: false,
            archived,
            status: 202,
            code: code.map(str::to_owned),
            error: Some(error),
            retire: self
                .read_vm(id)
                .and_then(|v| lifecycle_view(&v))
                .and_then(|l| l.get("retire").cloned()),
        }
    }

    async fn begin_locked(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        let Some(vm) = self.read_vm(id) else {
            return RetireOutcome::err(404, "vm_not_found", "vm not found");
        };
        if opts.force && !is_remote_slot(&vm) {
            return RetireOutcome::err(400, "force_delete_local_slot", "本机槽位不能强制删除");
        }
        if !opts.force
            && self.runtime.active_vm_id().as_deref() == Some(id)
            && self.other_slot_exists(id)
        {
            return RetireOutcome::err(
                409,
                "active_vm",
                "cannot delete active VM, switch active first",
            );
        }
        let now = self.now_ms();
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        if !is_retiring(&vm) {
            let retire_meta = json!({
                "started_at": now_iso,
                "updated_at": now_iso,
                "actor": opts.actor,
                "source": opts.source,
                "force": opts.force,
                "opts": {
                    "force": opts.force,
                    "skip_drain": opts.skip_drain,
                    "drain_timeout_sec": opts.drain_timeout_sec,
                },
                "steps": {
                    "lock": { "ok": true, "at": now_iso }
                }
            });
            let lc_val = json!({
                "state": "retiring",
                "since": now_iso,
                "reason": format!("retire:{}", opts.source),
                "retire": retire_meta,
            });
            let lc_js = from_serde(&lc_val);
            let reason = format!("retire:{}", opts.source);
            let _ = self.lifecycle.deps.store.patch(id, |rec| {
                rec.set("lifecycle", lc_js.clone());
                apply_schedule_off(rec, true, Some("retiring"), now, true);
                let _ =
                    apply_unschedulable(rec, "retiring", Some(JsValue::from(reason.as_str())), now);
                Patch::Mutated
            });
            self.runtime
                .record_event(json!({
                    "slotId": id,
                    "eventType": "lifecycle_retiring",
                    "actor": opts.actor,
                    "reason": opts.source,
                    "meta": {
                        "force": opts.force,
                        "skip_drain": opts.skip_drain,
                        "drain_timeout_sec": opts.drain_timeout_sec,
                    }
                }))
                .await;
        }
        let updated = self.read_vm(id);
        RetireOutcome {
            ok: true,
            finished: false,
            archived: false,
            status: 202,
            code: None,
            error: None,
            retire: updated
                .as_ref()
                .and_then(lifecycle_view)
                .and_then(|l| l.get("retire").cloned()),
        }
    }

    /// Step 1: mark the slot `retiring` and lock scheduling.
    pub async fn begin(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        let lock = self.slot_lock(id);
        let _guard = lock.lock().await;
        self.begin_locked(id, opts).await
    }

    /// Cancel an in-flight retirement if the `archive` step has not completed yet.
    pub async fn cancel(&self, id: &str, actor: &str) -> RetireOutcome {
        let lock = self.slot_lock(id);
        let _guard = lock.lock().await;
        let Some(vm) = self.read_vm(id) else {
            return RetireOutcome::err(404, "vm_not_found", "vm not found");
        };
        if !is_retiring(&vm) {
            return RetireOutcome::err(409, "not_retiring", "slot is not retiring");
        }
        let archived = vm
            .pointer("/lifecycle/retire/steps/archive/ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if archived {
            return RetireOutcome::err(
                409,
                "retire_past_point_of_no_return",
                "slot retirement already archived; cannot cancel",
            );
        }
        let now = self.now_ms();
        let now_iso = crate::jscompat_local::iso_from_ms(now);
        let lc_js = from_serde(&json!({
            "state": "active",
            "since": now_iso,
            "reason": "retire_cancelled",
            "note": format!("cancelled by {actor}"),
        }));
        let _ = self.lifecycle.deps.store.patch(id, |rec| {
            rec.set("lifecycle", lc_js.clone());
            if rec
                .get("unschedulable")
                .and_then(|u| u.get("reason"))
                .and_then(JsValue::as_str)
                == Some("retiring")
            {
                rec.remove("unschedulable");
            }
            Patch::Mutated
        });
        RetireOutcome {
            ok: true,
            finished: true,
            archived: false,
            status: 200,
            code: None,
            error: None,
            retire: None,
        }
    }

    /// Execute the full 6-step idempotent retirement pipeline for `id`.
    pub async fn retire_now(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        let lock = self.slot_lock(id);
        let _guard = lock.lock().await;
        let begin = self.begin_locked(id, opts.clone()).await;
        if !begin.ok {
            return begin;
        }
        self.advance_locked(id, Some(&opts)).await
    }

    /// Advance a slot already in `retiring` state through remaining steps, using persisted
    /// `lifecycle.retire.opts` (with optional fallback when a legacy record lacks `opts`).
    pub async fn advance(&self, id: &str, fallback_opts: &RetireOptions) -> RetireOutcome {
        let lock = self.slot_lock(id);
        let _guard = lock.lock().await;
        self.advance_locked(id, Some(fallback_opts)).await
    }

    async fn advance_locked(&self, id: &str, fallback: Option<&RetireOptions>) -> RetireOutcome {
        let Some(mut vm) = self.read_vm(id) else {
            return RetireOutcome {
                ok: true,
                finished: true,
                archived: true,
                status: 200,
                code: None,
                error: None,
                retire: None,
            };
        };
        if !is_retiring(&vm) {
            return RetireOutcome::err(409, "not_retiring", "slot is not retiring");
        }
        let opts = self.effective_opts(&vm, fallback);
        let step_done = |v: &Value, name: &str| {
            v.pointer(&format!("/lifecycle/retire/steps/{name}/ok"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let proxy_id = vm
            .pointer("/proxy/id")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        // Step 2: drain (never overrides persisted skip_drain / drain_timeout_sec).
        if !step_done(&vm, "drain") {
            if opts.skip_drain {
                self.set_step(
                    id,
                    "drain",
                    json!({ "ok": true, "drained": true, "inflight": 0, "skipped": true }),
                );
            } else {
                let started_ms = vm
                    .pointer("/lifecycle/retire/started_at")
                    .and_then(Value::as_str)
                    .and_then(crate::jscompat_local::parse_iso_ms)
                    .unwrap_or_else(|| self.now_ms());
                let timeout_ms = opts.drain_timeout_sec.saturating_mul(1000);
                let elapsed_ms = (self.now_ms() - started_ms).max(0) as u64;
                let remaining_ms = timeout_ms.saturating_sub(elapsed_ms);
                let (drained, inflight) = self.runtime.wait_drain(id, remaining_ms).await;
                let elapsed_after = (self.now_ms() - started_ms).max(0) as u64;
                if !drained && elapsed_after < timeout_ms {
                    self.set_step(
                        id,
                        "drain",
                        json!({ "ok": false, "pending": true, "inflight": inflight }),
                    );
                    return self.pending_outcome(
                        id,
                        false,
                        Some("slot_draining"),
                        format!("在途请求未结束（{inflight}）"),
                    );
                }
                self.set_step(
                    id,
                    "drain",
                    json!({
                        "ok": true,
                        "drained": drained,
                        "inflight": inflight,
                        "timed_out": !drained,
                    }),
                );
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 3: archive — export via package export service and verify expected credential.
        let mut archived = step_done(&vm, "archive");
        if !archived {
            let pkg = match self.runtime.export_package(id).await {
                Ok(p) => p,
                Err(err) => {
                    self.set_step(
                        id,
                        "archive",
                        json!({ "ok": false, "code": "archive_export_failed", "error": err }),
                    );
                    return self.pending_outcome(id, false, Some("archive_export_failed"), err);
                }
            };
            let proxy_row = proxy_id
                .as_deref()
                .and_then(|pid| self.runtime.proxy_row(pid));
            let retire_meta = vm
                .pointer("/lifecycle/retire")
                .cloned()
                .unwrap_or_else(|| json!({ "actor": opts.actor, "source": opts.source }));
            let expect_cred = slot_expects_credential(&vm);
            match archive_slot_from_package(
                &self.runtime.data_dir(),
                &vm,
                &pkg,
                proxy_row.as_ref().or_else(|| vm.get("proxy")),
                &retire_meta,
                expect_cred,
                self.now_ms(),
            ) {
                Ok(res) => {
                    archived = true;
                    self.set_step(
                        id,
                        "archive",
                        json!({
                            "ok": true,
                            "dir": res.dir.display().to_string(),
                            "sha256": res.package_sha256,
                            "record_sha256": res.record_sha256,
                            "credential_sha256": res.credential_sha256,
                            "bytes": res.bytes,
                            "missing": res.missing,
                        }),
                    );
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "archive",
                        json!({ "ok": false, "code": "archive_failed", "error": err }),
                    );
                    return self.pending_outcome(id, false, Some("archive_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 4: destroy_and_release — fail-closed teardown before any proxy release or DB delete.
        if !step_done(&vm, "destroy_and_release") {
            let effective_force = opts.force && is_remote_slot(&vm);
            match self.runtime.teardown_slot(id, &vm, effective_force).await {
                Ok(info) => {
                    self.set_step(
                        id,
                        "destroy_and_release",
                        json!({ "ok": true, "teardown": info }),
                    );
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "destroy_and_release",
                        json!({ "ok": false, "code": "vm_destroy_failed", "error": err }),
                    );
                    return self.pending_outcome(id, archived, Some("vm_destroy_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 5: proxy — reserve `retired_for` + unbind + PG persist + stop egress if empty.
        if !step_done(&vm, "proxy") {
            match self.runtime.release_proxy(id, &vm, false).await {
                Ok(info) => {
                    self.set_step(id, "proxy", json!({ "ok": true, "release": info }));
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "proxy",
                        json!({ "ok": false, "code": "proxy_release_failed", "error": err }),
                    );
                    return self.pending_outcome(id, archived, Some("proxy_release_failed"), err);
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 6: records — CRUCIAL `2.0.214-retire-recheck` delta: re-check egress binding &
        // `retired_for` reservation (`only_if_lost: true`), repair & persist to PG + stop egress
        // if lost, then atomically remove slot files and confirm they are gone BEFORE deleting
        // 7-table PG records.
        if let Err(err) = self.runtime.release_proxy(id, &vm, true).await {
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "proxy_recheck_failed", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("proxy_recheck_failed"), err);
        }

        if let Err(err) = self.runtime.remove_slot_files(id, &opts.actor).await {
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "slot_files_remove_failed", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("slot_files_remove_failed"), err);
        }

        // Confirm the slot record file is actually gone before erasing 7-table PG state.
        if self.read_vm(id).is_some() {
            let err = format!("slot record file for {id} still present after remove_slot_files");
            self.set_step(
                id,
                "records",
                json!({ "ok": false, "code": "slot_file_still_present", "error": err }),
            );
            return self.pending_outcome(id, archived, Some("slot_file_still_present"), err);
        }

        // Confirm atomic 7-table DB delete.
        if let Err(err) = self.runtime.delete_vm_db(id).await {
            return RetireOutcome {
                ok: true,
                finished: false,
                archived,
                status: 202,
                code: Some("pg_delete_failed".into()),
                error: Some(err),
                retire: lifecycle_view(&vm).and_then(|l| l.get("retire").cloned()),
            };
        }

        self.runtime.cleanup_after_retire(id, &vm).await;
        self.runtime
            .record_event(json!({
                "slotId": id,
                "eventType": "slot_retired",
                "actor": opts.actor,
                "reason": opts.source,
            }))
            .await;

        RetireOutcome {
            ok: true,
            finished: true,
            archived,
            status: 200,
            code: None,
            error: None,
            retire: lifecycle_view(&vm).and_then(|l| l.get("retire").cloned()),
        }
    }

    /// Background sweep for any slots left in `retiring` state. Always reuses each slot's
    /// persisted `lifecycle.retire.opts` (never forces `force: true` or `drain_timeout_sec: 0`).
    pub async fn sweep_in_flight(&self) -> usize {
        let ids: Vec<String> =
            vm2_slot::vm_file::scan_vm_records(&self.lifecycle.deps.store.vms_dir())
                .0
                .into_iter()
                .filter_map(|(id, o)| {
                    let v = to_serde(&JsValue::Object(o));
                    is_retiring(&v).then_some(id)
                })
                .collect();
        let mut advanced = 0;
        for id in ids {
            let lock = self.slot_lock(&id);
            let _guard = lock.lock().await;
            let _ = self.advance_locked(&id, None).await;
            advanced += 1;
        }
        advanced
    }
}

/// Convert `JsObject` to `serde_json::Value` helper.
pub fn js_obj_to_value(o: &JsObject) -> Value {
    let mut m = Map::new();
    for (k, v) in o.iter() {
        m.insert(k.to_owned(), to_serde(v));
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct StubRetireRuntime {
        project_root: PathBuf,
        data_dir: PathBuf,
        active_vm: Option<String>,
        fail_teardown: AtomicBool,
        fail_recheck_proxy: AtomicBool,
        fail_remove_files: AtomicBool,
        inflight: AtomicUsize,
        teardown_force_seen: SyncMutex<Vec<bool>>,
        remove_files_calls: AtomicUsize,
        delete_db_calls: AtomicUsize,
        events: SyncMutex<Vec<Value>>,
    }

    #[async_trait]
    impl SlotRetireRuntime for StubRetireRuntime {
        fn project_root(&self) -> PathBuf {
            self.project_root.clone()
        }
        fn data_dir(&self) -> PathBuf {
            self.data_dir.clone()
        }
        fn active_vm_id(&self) -> Option<String> {
            self.active_vm.clone()
        }
        fn proxy_row(&self, _proxy_id: &str) -> Option<Value> {
            None
        }
        async fn wait_drain(&self, _vm_id: &str, _timeout_ms: u64) -> (bool, u64) {
            let n = self.inflight.load(Ordering::Acquire) as u64;
            (n == 0, n)
        }
        async fn export_package(&self, vm_id: &str) -> Result<Value, String> {
            Ok(json!({
                "type": "vm2api-vm-package",
                "version": 2,
                "vm": { "id": vm_id },
                "credential": { "access_token": "tok" },
            }))
        }
        async fn teardown_slot(
            &self,
            _vm_id: &str,
            _vm: &Value,
            force: bool,
        ) -> Result<Value, String> {
            self.teardown_force_seen.lock().push(force);
            if self.fail_teardown.load(Ordering::Acquire) {
                return Err("docker stop failed".into());
            }
            Ok(json!({ "ok": true }))
        }
        async fn release_proxy(
            &self,
            _vm_id: &str,
            _vm: &Value,
            only_if_lost: bool,
        ) -> Result<Value, String> {
            if only_if_lost && self.fail_recheck_proxy.load(Ordering::Acquire) {
                return Err("proxy_persist_failed".into());
            }
            Ok(json!({ "ok": true, "only_if_lost": only_if_lost }))
        }
        async fn remove_slot_files(&self, vm_id: &str, _actor: &str) -> Result<Value, String> {
            self.remove_files_calls.fetch_add(1, Ordering::AcqRel);
            if self.fail_remove_files.load(Ordering::Acquire) {
                return Err("trash_commit_failed".into());
            }
            let _ =
                std::fs::remove_file(self.project_root.join("vms").join(format!("{vm_id}.json")));
            Ok(json!({ "ok": true }))
        }
        async fn delete_vm_db(&self, _vm_id: &str) -> Result<(), String> {
            self.delete_db_calls.fetch_add(1, Ordering::AcqRel);
            Ok(())
        }
        async fn cleanup_after_retire(&self, _vm_id: &str, _vm_snapshot: &Value) {}
        async fn record_event(&self, event: Value) {
            self.events.lock().push(event);
        }
    }

    fn make_test_lifecycle(root: &std::path::Path) -> Arc<SlotLifecycle> {
        crate::handlers::slots::credw::refresh::admin_refresh_tests::stub_lifecycle_for_test(root)
    }

    fn write_vm_file(root: &std::path::Path, id: &str, doc: Value) {
        let vms = root.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        std::fs::write(
            vms.join(format!("{id}.json")),
            serde_json::to_string_pretty(&doc).unwrap(),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn p0_and_p1_1_retire_guards_teardown_file_removal_and_sweep_opts() {
        let tmp = std::env::temp_dir().join(format!("vm2-retire-p0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let data_dir = tmp.join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        write_vm_file(
            &tmp,
            "vm-local-1",
            json!({
                "id": "vm-local-1",
                "claude": { "email": "u@example.com", "authenticated": true },
                "proxy": { "id": "px-1" }
            }),
        );
        write_vm_file(&tmp, "vm-local-2", json!({ "id": "vm-local-2" }));

        let lc = make_test_lifecycle(&tmp);
        let rt = Arc::new(StubRetireRuntime {
            project_root: tmp.clone(),
            data_dir: data_dir.clone(),
            active_vm: Some("vm-local-1".into()),
            fail_teardown: AtomicBool::new(true),
            fail_recheck_proxy: AtomicBool::new(false),
            fail_remove_files: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
            teardown_force_seen: SyncMutex::new(Vec::new()),
            remove_files_calls: AtomicUsize::new(0),
            delete_db_calls: AtomicUsize::new(0),
            events: SyncMutex::new(Vec::new()),
        });
        let retirer = SlotRetirer::new(lc.clone(), rt.clone());

        // 1. Active slot refused when another slot exists (active_vm check).
        let active_err = retirer
            .retire_now("vm-local-1", RetireOptions::default())
            .await;
        assert!(!active_err.ok);
        assert_eq!(active_err.status, 409);
        assert_eq!(active_err.code.as_deref(), Some("active_vm"));

        // 2. Local slot force=true refused cleanly (400 force_delete_local_slot).
        let force_err = retirer
            .retire_now(
                "vm-local-2",
                RetireOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await;
        assert!(!force_err.ok);
        assert_eq!(force_err.status, 400);
        assert_eq!(force_err.code.as_deref(), Some("force_delete_local_slot"));

        // 3. Teardown failure halts before remove_slot_files & delete_vm_db!
        let rt2 = Arc::new(StubRetireRuntime {
            project_root: tmp.clone(),
            data_dir: data_dir.clone(),
            active_vm: None,
            fail_teardown: AtomicBool::new(true),
            fail_recheck_proxy: AtomicBool::new(false),
            fail_remove_files: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
            teardown_force_seen: SyncMutex::new(Vec::new()),
            remove_files_calls: AtomicUsize::new(0),
            delete_db_calls: AtomicUsize::new(0),
            events: SyncMutex::new(Vec::new()),
        });
        let retirer2 = SlotRetirer::new(lc.clone(), rt2.clone());
        let out = retirer2
            .retire_now(
                "vm-local-1",
                RetireOptions {
                    actor: "op".into(),
                    source: "api".into(),
                    force: false,
                    skip_drain: false,
                    drain_timeout_sec: 30,
                },
            )
            .await;
        assert!(out.ok && !out.finished && out.archived);
        assert_eq!(out.code.as_deref(), Some("vm_destroy_failed"));
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 4. sweep_in_flight reuses persisted opts (force=false, NEVER force=true!).
        rt2.fail_teardown.store(false, Ordering::Release);
        rt2.fail_recheck_proxy.store(true, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert!(
            rt2.teardown_force_seen.lock().iter().all(|&f| !f),
            "sweep must preserve persisted force=false"
        );
        // P1-1: failed proxy only_if_lost recheck blocks file removal & DB delete!
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 0);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 5. Failed remove_slot_files MUST NOT call delete_vm_db!
        rt2.fail_recheck_proxy.store(false, Ordering::Release);
        rt2.fail_remove_files.store(true, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert_eq!(rt2.remove_files_calls.load(Ordering::Acquire), 1);
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 0);

        // 6. Once file removal succeeds, 7-table DB delete runs and slot finishes cleanly.
        rt2.fail_remove_files.store(false, Ordering::Release);
        retirer2.sweep_in_flight().await;
        assert_eq!(rt2.delete_db_calls.load(Ordering::Acquire), 1);
        assert!(!tmp.join("vms/vm-local-1.json").exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
