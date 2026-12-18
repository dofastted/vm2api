//! Six-step idempotent slot retirement pipeline (`lock -> drain -> archive -> destroy_and_release
//! -> proxy -> records`), including the `2.0.214-retire-recheck` egress re-check guard right
//! before deleting slot records.

use crate::slot_archive::{archive_slot, is_retiring, lifecycle_view};
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::{SlotCmd, SlotLifecycle};
use vm2_slot::schedule_state::{apply_schedule_off, apply_unschedulable};
use vm2_slot::vm_file::Patch;

pub const DEFAULT_DRAIN_TIMEOUT_SEC: u64 = 15;

/// Runtime hooks implemented by `kin-gateway` (`cp_wire`) for retiring a slot.
#[async_trait]
pub trait SlotRetireRuntime: Send + Sync {
    fn project_root(&self) -> PathBuf;
    fn data_dir(&self) -> PathBuf;
    fn active_vm_id(&self) -> Option<String>;
    fn proxy_row(&self, proxy_id: &str) -> Option<Value>;
    async fn wait_drain(&self, vm_id: &str, timeout_ms: u64) -> (bool, u64);
    /// Release the slot's egress container/network if needed. When `only_if_lost` is true
    /// (`2.0.214-retire-recheck`), verifies egress wasn't orphaned by a blue/green colour switch.
    async fn release_proxy(
        &self,
        vm_id: &str,
        proxy_id: Option<&str>,
        only_if_lost: bool,
    ) -> Result<Value, String>;
    /// Reserve the exit (`proxies.retired_for`) for the retired account and confirm PG flush.
    async fn mark_proxy_retired(&self, proxy_id: &str, entry: Value) -> Result<Value, String>;
    /// Unbind `vm_id` from all proxy rows and confirm PG flush.
    async fn unbind_proxy(&self, vm_id: &str) -> Result<(), String>;
    /// Atomically remove the slot across all PG tables (7-table CTE).
    async fn delete_vm_db(&self, vm_id: &str) -> Result<(), String>;
    /// Remove supplier tags, test schedules, quota/runtime state and refresh scheduler caches.
    async fn cleanup_after_retire(&self, vm_id: &str, vm_snapshot: &Value);
    /// Record lifecycle audit event.
    fn record_event(&self, event: Value);
}

#[derive(Clone, Debug)]
pub struct RetireOptions {
    pub actor: String,
    pub source: String,
    pub force: bool,
    pub drain_timeout_sec: u64,
}

impl Default for RetireOptions {
    fn default() -> Self {
        Self {
            actor: "operator".into(),
            source: "api".into(),
            force: false,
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

pub struct SlotRetirer {
    lifecycle: Arc<SlotLifecycle>,
    runtime: Arc<dyn SlotRetireRuntime>,
}

impl SlotRetirer {
    pub fn new(lifecycle: Arc<SlotLifecycle>, runtime: Arc<dyn SlotRetireRuntime>) -> Self {
        Self { lifecycle, runtime }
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

    /// Step 1: mark the slot `retiring` and lock scheduling.
    pub async fn begin(&self, id: &str, opts: RetireOptions) -> RetireOutcome {
        let Some(vm) = self.read_vm(id) else {
            return RetireOutcome::err(404, "vm_not_found", "vm not found");
        };
        if !opts.force && self.runtime.active_vm_id().as_deref() == Some(id) {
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

    /// Cancel an in-flight retirement if the `archive` step has not completed yet.
    pub async fn cancel(&self, id: &str, actor: &str) -> RetireOutcome {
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
        let begin = self.begin(id, opts.clone()).await;
        if !begin.ok {
            return begin;
        }
        self.advance(id, &opts).await
    }

    /// Advance a slot already in `retiring` state through remaining steps.
    pub async fn advance(&self, id: &str, opts: &RetireOptions) -> RetireOutcome {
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

        // Step 2: drain
        if !step_done(&vm, "drain") {
            let timeout_ms = if opts.force {
                0
            } else {
                opts.drain_timeout_sec * 1000
            };
            let (drained, inflight) = if timeout_ms > 0 {
                self.runtime.wait_drain(id, timeout_ms).await
            } else {
                (true, 0)
            };
            self.set_step(
                id,
                "drain",
                json!({ "ok": true, "drained": drained, "inflight": inflight }),
            );
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 3: archive
        let mut archived = step_done(&vm, "archive");
        if !archived {
            let proxy_row = proxy_id
                .as_deref()
                .and_then(|pid| self.runtime.proxy_row(pid));
            let retire_meta = vm
                .pointer("/lifecycle/retire")
                .cloned()
                .unwrap_or_else(|| json!({ "actor": opts.actor, "source": opts.source }));
            match archive_slot(
                &self.runtime.project_root(),
                &self.runtime.data_dir(),
                &vm,
                proxy_row.as_ref().or_else(|| vm.get("proxy")),
                &retire_meta,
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
                            "bytes": res.bytes,
                            "missing": res.missing,
                        }),
                    );
                }
                Err(err) => {
                    self.set_step(id, "archive", json!({ "ok": false, "error": err }));
                    return RetireOutcome {
                        ok: true,
                        finished: false,
                        archived: false,
                        status: 202,
                        code: None,
                        error: Some(err),
                        retire: self
                            .read_vm(id)
                            .and_then(|v| lifecycle_view(&v))
                            .and_then(|l| l.get("retire").cloned()),
                    };
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 4: destroy_and_release
        if !step_done(&vm, "destroy_and_release") {
            let _ = self
                .lifecycle
                .execute(
                    id,
                    SlotCmd::Stop {
                        actor: opts.actor.clone(),
                    },
                )
                .await;
            let rel = self
                .runtime
                .release_proxy(id, proxy_id.as_deref(), false)
                .await;
            match rel {
                Ok(info) => {
                    self.set_step(
                        id,
                        "destroy_and_release",
                        json!({ "ok": true, "release": info }),
                    );
                }
                Err(err) => {
                    self.set_step(
                        id,
                        "destroy_and_release",
                        json!({ "ok": false, "error": err }),
                    );
                    return RetireOutcome {
                        ok: true,
                        finished: false,
                        archived,
                        status: 202,
                        code: None,
                        error: Some(err),
                        retire: self
                            .read_vm(id)
                            .and_then(|v| lifecycle_view(&v))
                            .and_then(|l| l.get("retire").cloned()),
                    };
                }
            }
            if let Some(fresh) = self.read_vm(id) {
                vm = fresh;
            }
        }

        // Step 5: proxy (mark retired_for + unbind)
        if !step_done(&vm, "proxy") {
            if let Some(pid) = proxy_id.as_deref() {
                let email = vm
                    .pointer("/claude/email")
                    .or_else(|| vm.pointer("/codex/email"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let account_uuid = vm
                    .pointer("/claude/account_uuid")
                    .or_else(|| vm.pointer("/codex/account_id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if email.is_some() || account_uuid.is_some() {
                    let is_codex = vm.get("platform").and_then(Value::as_str) == Some("openai")
                        || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true);
                    let entry = json!({
                        "provider": if is_codex { "openai" } else { "anthropic" },
                        "email": email,
                        "account_uuid": account_uuid,
                        "slot_id": id,
                        "at": crate::jscompat_local::iso_from_ms(self.now_ms()),
                    });
                    if let Err(err) = self.runtime.mark_proxy_retired(pid, entry).await {
                        self.set_step(id, "proxy", json!({ "ok": false, "error": err }));
                        return RetireOutcome {
                            ok: true,
                            finished: false,
                            archived,
                            status: 202,
                            code: None,
                            error: Some(err),
                            retire: self
                                .read_vm(id)
                                .and_then(|v| lifecycle_view(&v))
                                .and_then(|l| l.get("retire").cloned()),
                        };
                    }
                }
            }
            if let Err(err) = self.runtime.unbind_proxy(id).await {
                self.set_step(id, "proxy", json!({ "ok": false, "error": err }));
                return RetireOutcome {
                    ok: true,
                    finished: false,
                    archived,
                    status: 202,
                    code: None,
                    error: Some(err),
                    retire: self
                        .read_vm(id)
                        .and_then(|v| lifecycle_view(&v))
                        .and_then(|l| l.get("retire").cloned()),
                };
            }
            self.set_step(id, "proxy", json!({ "ok": true }));
        }

        // Step 6: records — CRUCIAL `2.0.214-retire-recheck` delta: re-check egress release
        // (`only_if_lost: true`) before removing files & DB rows.
        if let Err(err) = self
            .runtime
            .release_proxy(id, proxy_id.as_deref(), true)
            .await
        {
            self.set_step(id, "records", json!({ "ok": false, "error": err }));
            return RetireOutcome {
                ok: true,
                finished: false,
                archived,
                status: 202,
                code: None,
                error: Some(err),
                retire: self
                    .read_vm(id)
                    .and_then(|v| lifecycle_view(&v))
                    .and_then(|l| l.get("retire").cloned()),
            };
        }

        // Remove slot files via SlotLifecycle::Delete (force: true since we already checked active).
        let _ = self
            .lifecycle
            .execute(
                id,
                SlotCmd::Delete {
                    force: true,
                    actor: opts.actor.clone(),
                },
            )
            .await;

        // Confirm atomic 7-table DB delete.
        if let Err(err) = self.runtime.delete_vm_db(id).await {
            self.set_step(id, "records", json!({ "ok": false, "error": err }));
            return RetireOutcome {
                ok: true,
                finished: false,
                archived,
                status: 202,
                code: None,
                error: Some(err),
                retire: self
                    .read_vm(id)
                    .and_then(|v| lifecycle_view(&v))
                    .and_then(|l| l.get("retire").cloned()),
            };
        }

        self.runtime.cleanup_after_retire(id, &vm).await;
        self.runtime.record_event(json!({
            "slotId": id,
            "eventType": "slot_retired",
            "actor": opts.actor,
            "reason": opts.source,
        }));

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

    /// Background sweep for any slots left in `retiring` state.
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
            let opts = RetireOptions {
                actor: "retire-sweep".into(),
                source: "sweep".into(),
                force: true,
                drain_timeout_sec: 0,
            };
            let _ = self.advance(&id, &opts).await;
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
