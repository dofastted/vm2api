//! Gateway runtime wiring for the Group B slot lifecycle subsystem:
//! - [`GatewaySlotRetireRuntime`] (`SlotRetireRuntime`)
//! - [`GatewaySlotJudgeRuntime`] (`SlotJudgeRuntime`)
//! - [`GatewaySlotReconcileRuntime`] (`SlotReconcileRuntime`)
//! - [`build_slot_lifecycle_bundle`] + [`register_jobs`] (`slot-judge`, `slot-reconciler`,
//!   `slot-retire-sweep`).

use crate::cp_wire::host::HostPlane;
use crate::cp_wire::p6r::P6Runtime;
use crate::cp_wire::slots::SlotPlane;
use async_trait::async_trait;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_panel::handlers::slots::slot_lifecycle_routes::SlotLifecycleBundle;
use vm2_panel::slot_archive::{
    DEFAULT_ARCHIVE_MAX_AGE_DAYS, DEFAULT_ARCHIVE_MAX_BYTES, prune_slot_archives,
    slot_archive_root, slot_archive_usage,
};
use vm2_panel::slot_judge::{SlotJudge, SlotJudgeRuntime};
use vm2_panel::slot_reconciler::{SlotReconcileRuntime, SlotReconciler};
use vm2_panel::slot_retire::{SlotRetireRuntime, SlotRetirer};
use vm2_slot::exit::{bound_vm_ids_of, parse_retired_for_js};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::trash::TrashReason;
use vm2_store::Store as Vm2Store;
use vm2_store::repos::proxies::ProxiesRepo;
use vm2_store::repos::settings::SettingsRepo;
use vm2_store::repos::vms::VmsRepo;

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
}

fn slot_provider(vm: &Value) -> &'static str {
    if vm.get("platform").and_then(Value::as_str) == Some("openai")
        || vm.get("codex_kernel").and_then(Value::as_bool) == Some(true)
    {
        "openai"
    } else {
        "anthropic"
    }
}

fn slot_email(vm: &Value) -> Option<String> {
    vm.pointer("/claude/email")
        .or_else(|| vm.pointer("/codex/email"))
        .or_else(|| vm.get("email"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase())
}

fn slot_account_uuid(vm: &Value) -> Option<String> {
    vm.pointer("/claude/account_uuid")
        .or_else(|| vm.pointer("/codex/account_id"))
        .or_else(|| vm.get("account_uuid"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

async fn persist_lifecycle_event(store: &Vm2Store, slots: &SlotPlane, mut event: Value) {
    let Some(obj) = event.as_object_mut() else {
        return;
    };
    let slot_id = obj
        .get("slot_id")
        .or_else(|| obj.get("slotId"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(ref sid) = slot_id {
        if let Ok(Some(vm_js)) = slots.vm_store.read(sid) {
            let vm = to_serde(&JsValue::Object(vm_js));
            obj.entry("provider".to_owned())
                .or_insert_with(|| json!(slot_provider(&vm)));
            if !obj.contains_key("email")
                && let Some(em) = slot_email(&vm)
            {
                obj.insert("email".into(), json!(em));
            }
            if !obj.contains_key("slot_code")
                && !obj.contains_key("slotCode")
                && let Some(sc) = vm.get("slot_code").and_then(Value::as_str)
            {
                obj.insert("slot_code".into(), json!(sc));
            }
        }
    }
    obj.entry("provider".to_owned())
        .or_insert_with(|| json!("anthropic"));
    let map = obj.clone();
    if let Err(e) = store
        .credential_lifecycles()
        .insert_events_batch(std::slice::from_ref(&map))
        .await
    {
        tracing::warn!(error = %e, event = %event, "[slot-lifecycle] failed to persist lifecycle event");
    }
}

struct SnapshotPackageProxies(Vec<JsObject>);

impl SnapshotPackageProxies {
    fn row(&self, proxy_id: &str) -> Option<JsObject> {
        self.0
            .iter()
            .find(|r| r.get("id").map(JsValue::to_js_string).as_deref() == Some(proxy_id))
            .cloned()
    }
}

impl vm2_slot::package::PackageProxies for SnapshotPackageProxies {
    fn with_auth(&self, proxy_id: &str) -> Option<JsObject> {
        self.row(proxy_id)
            .map(|r| vm2_slot::exit_control::with_auth(&r))
    }

    fn label_of(&self, proxy_id: &str) -> Option<String> {
        self.row(proxy_id).and_then(|r| {
            r.get("label")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
        })
    }
}

/// Apply unbind (+ optional `retired_for` reservation) on cloned proxy rows, persist to PG FIRST,
/// commit into in-memory pool ONLY after PG succeeds, and stop local proxy egress if empty.
async fn persist_proxy_release_atomic(
    slots: &SlotPlane,
    store: &Vm2Store,
    vm_id: &str,
    proxy_id: Option<&str>,
    reserve_entry: Option<Value>,
    only_if_lost: bool,
) -> Result<Value, String> {
    let pid_opt = proxy_id.map(str::trim).filter(|s| !s.is_empty());
    let is_local = pid_opt.is_some_and(vm2_slot::naming::is_local_egress_id);
    let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms());

    // Read persisted PG proxies first when `only_if_lost` is true so a stale in-memory pool after
    // a blue/green colour switch cannot mask a restored binding or missing `retired_for` entry.
    let pg_proxies: Option<HashMap<String, Value>> = if only_if_lost {
        let repo = ProxiesRepo::new(store.clone());
        match repo.load_all().await {
            Ok(list) => Some(
                list.into_iter()
                    .filter_map(|m| {
                        let id = m.get("id").and_then(Value::as_str)?.to_owned();
                        Some((id, Value::Object(m)))
                    })
                    .collect(),
            ),
            Err(e) => {
                return Err(format!(
                    "proxy_recheck_read_failed: failed to read proxies from PG: {e}"
                ));
            }
        }
    } else {
        None
    };

    // Inspect current state + stage mutated rows on clones WITHOUT modifying in-memory pool yet.
    let (already_ok, staged_rows, pool_cfg, remaining_bound_on_pid) = {
        let ctl = slots.proxies.ctl.lock().await;
        let mem_bound_pids: HashSet<String> = ctl
            .pool
            .rows()
            .iter()
            .filter(|r| bound_vm_ids_of(r).iter().any(|b| b == vm_id))
            .filter_map(|r| r.get("id").map(JsValue::to_js_string))
            .collect();
        let pg_bound_pids: HashSet<String> = pg_proxies
            .as_ref()
            .map(|m| {
                m.iter()
                    .filter(|(_, v)| {
                        v.get("bound_vm_ids")
                            .and_then(Value::as_array)
                            .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(vm_id)))
                            || v.get("bound_vm_id").and_then(Value::as_str) == Some(vm_id)
                    })
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();

        let needs_reserve = pid_opt.is_some() && !is_local && reserve_entry.is_some();
        let mem_reserved = !needs_reserve
            || pid_opt.is_some_and(|pid| {
                ctl.pool.pool.row(pid).is_some_and(|r| {
                    parse_retired_for_js(r.get("retired_for"))
                        .into_iter()
                        .flatten()
                        .any(|e| e.get("slot_id").and_then(JsValue::as_str) == Some(vm_id))
                })
            });
        let pg_reserved = !needs_reserve
            || pg_proxies.as_ref().is_none_or(|m| {
                pid_opt.is_some_and(|pid| {
                    m.get(pid).is_some_and(|v| {
                        let js = from_serde(v.get("retired_for").unwrap_or(&Value::Null));
                        parse_retired_for_js(Some(&js))
                            .into_iter()
                            .flatten()
                            .any(|e| e.get("slot_id").and_then(JsValue::as_str) == Some(vm_id))
                    })
                })
            });

        let bound_anywhere = !mem_bound_pids.is_empty() || !pg_bound_pids.is_empty();
        let reserved_everywhere = mem_reserved && pg_reserved;

        if only_if_lost && !bound_anywhere && reserved_everywhere {
            let rem = pid_opt
                .and_then(|pid| ctl.pool.pool.row(pid))
                .map(|r| bound_vm_ids_of(r).len())
                .unwrap_or(0);
            (true, Vec::new(), ctl.pool.config.clone(), rem)
        } else {
            // Stage changes on a cloned pool so in-memory state stays untouched if PG write fails.
            let mut staged_pool = vm2_slot::exit::ProxyPool::new(
                ctl.pool.rows().to_vec(),
                ctl.pool.pool.config.clone(),
            );
            let mut affected_pids: HashSet<String> = mem_bound_pids;
            affected_pids.extend(pg_bound_pids);
            if let Some(pid) = pid_opt
                && !is_local
                && reserve_entry.is_some()
            {
                affected_pids.insert(pid.to_owned());
            }
            staged_pool.unbind_vm(vm_id);
            if let Some(pid) = pid_opt
                && !is_local
                && let Some(ref entry) = reserve_entry
            {
                let entry_js = match from_serde(entry) {
                    JsValue::Object(o) => o,
                    _ => JsObject::new(),
                };
                if let Err(code) = staged_pool.mark_retired(pid, &entry_js, &now_iso) {
                    return Err(format!("proxy_mark_retired_failed: {code}"));
                }
            }
            let mut rows_to_upsert: Vec<Map<String, Value>> = Vec::new();
            for pid in &affected_pids {
                if let Some(r) = staged_pool.row(pid)
                    && let Value::Object(m) = to_serde(&JsValue::Object(r.clone()))
                {
                    rows_to_upsert.push(m);
                }
            }
            let rem = pid_opt
                .and_then(|pid| staged_pool.row(pid))
                .map(|r| bound_vm_ids_of(r).len())
                .unwrap_or(0);
            (false, rows_to_upsert, ctl.pool.config.clone(), rem)
        }
    };

    if !already_ok {
        // 1. Persist to PG FIRST (never mutate live in-memory pool before PG confirms!).
        if !staged_rows.is_empty() {
            let repo = ProxiesRepo::new(store.clone());
            repo.upsert_many(&staged_rows)
                .await
                .map_err(|e| format!("proxy_persist_failed: {e}"))?
                .publish(store.cache().as_ref());
        }
        // 2. PG succeeded -> now apply the exact same mutations to in-memory pool.
        {
            let mut ctl = slots.proxies.ctl.lock().await;
            ctl.pool.pool.unbind_vm(vm_id);
            if let Some(pid) = pid_opt
                && !is_local
                && let Some(ref entry) = reserve_entry
            {
                let entry_js = match from_serde(entry) {
                    JsValue::Object(o) => o,
                    _ => JsObject::new(),
                };
                let _ = ctl.pool.pool.mark_retired(pid, &entry_js, &now_iso);
            }
        }
    }

    // 3. If the slot's non-local proxy now has 0 bound VMs, stop its egress process and verify.
    let mut egress_stopped = false;
    if let Some(pid) = pid_opt
        && !is_local
        && remaining_bound_on_pid == 0
        && let Some(exec) = slots.egress_runner.exec.get()
    {
        if exec.helper_alive(pid) || !already_ok {
            exec.stop_proxy(pid, Some(&pool_cfg)).await;
            if exec.helper_alive(pid) {
                return Err(format!(
                    "egress_stop_failed: proxy {pid} egress helper still alive after stop"
                ));
            }
            egress_stopped = true;
        }
    }

    Ok(json!({
        "ok": true,
        "released": true,
        "already_released": already_ok,
        "proxy_id": pid_opt,
        "only_if_lost": only_if_lost,
        "remaining_bound": remaining_bound_on_pid,
        "egress_stopped": egress_stopped,
    }))
}

pub struct GatewaySlotRetireRuntime {
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub store: Vm2Store,
    pub engine: Arc<SchedulerEngine>,
    pub data_dir: PathBuf,
}

#[async_trait]
impl SlotRetireRuntime for GatewaySlotRetireRuntime {
    fn project_root(&self) -> PathBuf {
        self.slots.project_root.clone()
    }

    fn data_dir(&self) -> PathBuf {
        self.data_dir.clone()
    }

    fn active_vm_id(&self) -> Option<String> {
        crate::cp_wire::panel::active_vm_id(&self.slots.project_root)
    }

    fn proxy_row(&self, proxy_id: &str) -> Option<Value> {
        let ctl = self.slots.proxies.ctl.try_lock().ok()?;
        ctl.pool
            .pool
            .row(proxy_id)
            .map(|r| to_serde(&JsValue::Object(r.clone())))
    }

    async fn wait_drain(&self, vm_id: &str, timeout_ms: u64) -> (bool, u64) {
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        let keys = [
            NodeKey::new(format!("claude_vm:{vm_id}")),
            NodeKey::new(format!("codex_vm:{vm_id}")),
        ];
        loop {
            let inflight: u64 = self
                .engine
                .live_snapshot()
                .nodes
                .into_iter()
                .filter(|n| keys.iter().any(|k| k.as_str() == n.node_key.as_str()))
                .map(|n| n.effective_in_flight as u64)
                .sum();
            if inflight == 0 {
                return (true, 0);
            }
            if std::time::Instant::now() >= deadline {
                return (false, inflight);
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    async fn export_package(&self, vm_id: &str) -> Result<Value, String> {
        let vm_js = self
            .slots
            .vm_store
            .read(vm_id)
            .map_err(|e| format!("read vm record failed: {e}"))?
            .ok_or_else(|| "vm_not_found".to_owned())?;
        let proxies_snap = {
            let ctl = self.slots.proxies.ctl.lock().await;
            SnapshotPackageProxies(ctl.pool.rows().to_vec())
        };
        let pkg = vm2_slot::package::export_vm_package(
            &self.slots.lifecycle.deps.project_root,
            &self.slots.lifecycle.deps.env,
            &vm_js,
            &proxies_snap,
            now_ms(),
        )
        .map_err(|(st, code, msg)| format!("{code} ({st}): {msg}"))?;
        Ok(to_serde(&JsValue::Object(pkg)))
    }

    async fn teardown_slot(&self, vm_id: &str, vm: &Value, force: bool) -> Result<Value, String> {
        let vm_js = self
            .slots
            .vm_store
            .read(vm_id)
            .map_err(|e| format!("read vm record failed: {e}"))?
            .ok_or_else(|| "vm_not_found".to_owned())?;
        let node_id = vm
            .get("node_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if force {
            let Some(nid) = node_id else {
                return Err("force_delete_local_slot: 本机槽位不能强制删除".to_owned());
            };
            let Some(cluster) = &self.slots.lifecycle.deps.cluster else {
                return Err("cluster_unavailable: 集群未初始化".to_owned());
            };
            let state = cluster
                .confirm_node_unreachable(nid)
                .await
                .map_err(|e| format!("{}: {}", e.code, e.message))?;
            cluster.drop_slot_relays(vm_id);
            return Ok(json!({
                "ok": true,
                "action": "skipped_unreachable_remote",
                "node": { "id": nid, "state": state },
            }));
        }

        let gone = self
            .slots
            .lifecycle
            .deps
            .runtime
            .destroy(&vm_js, true)
            .await;
        if !gone.ok {
            let code = gone.code.as_deref().unwrap_or("vm_destroy_failed");
            let err = gone.error.as_deref().unwrap_or("VM teardown failed");
            return Err(format!("{code}: {err}"));
        }
        Ok(json!({
            "ok": true,
            "action": gone.action,
            "reclaim_pending": gone.reclaim_pending,
        }))
    }

    async fn release_proxy(
        &self,
        vm_id: &str,
        vm: &Value,
        only_if_lost: bool,
    ) -> Result<Value, String> {
        let proxy_id = vm
            .pointer("/proxy/id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let email = slot_email(vm);
        let account_uuid = slot_account_uuid(vm);
        let reserve_entry = if email.is_some() || account_uuid.is_some() {
            Some(json!({
                "provider": slot_provider(vm),
                "email": email,
                "account_uuid": account_uuid,
                "slot_id": vm_id,
                "at": vm2_store::jscompat_local::iso_from_ms(now_ms()),
            }))
        } else {
            None
        };
        persist_proxy_release_atomic(
            &self.slots,
            &self.store,
            vm_id,
            proxy_id,
            reserve_entry,
            only_if_lost,
        )
        .await
    }

    async fn remove_slot_files(&self, vm_id: &str, actor: &str) -> Result<Value, String> {
        let prepared = self
            .slots
            .lifecycle
            .deps
            .trash
            .prepare(vm_id, TrashReason::Delete, actor)
            .map_err(|e| format!("trash_prepare_failed: {e}"))?;
        let entry = self
            .slots
            .lifecycle
            .deps
            .trash
            .commit(prepared)
            .map_err(|e| format!("trash_commit_failed: {e}"))?;
        if self.slots.vm_store.read(vm_id).ok().flatten().is_some() {
            return Err(format!(
                "slot_file_still_present: vms/{vm_id}.json still exists after trash commit"
            ));
        }
        Ok(json!({
            "trash_entry": entry.entry,
            "trash_expires_at_ms": entry.expires_at_ms,
        }))
    }

    async fn delete_vm_db(&self, vm_id: &str) -> Result<(), String> {
        let repo = VmsRepo::new(self.store.clone());
        repo.remove(vm_id)
            .await
            .map_err(|e| e.to_string())?
            .publish(self.store.cache().as_ref());
        Ok(())
    }

    async fn cleanup_after_retire(&self, vm_id: &str, vm_snapshot: &Value) {
        let _ = self.host.tags.remove("vm", vm_id);
        self.slots.lifecycle.deps.panel.test_schedule_remove(vm_id);
        let provider = slot_provider(vm_snapshot);
        self.slots
            .lifecycle
            .deps
            .scheduler
            .mark_slot_inactive(vm_id, provider);
        for prefix in ["claude_vm", "codex_vm"] {
            let _ = self.engine.unrest(UnrestRequest {
                node_key: NodeKey::new(format!("{prefix}:{vm_id}")),
                clear_ban: false,
                permanent_only: false,
                credential_replaced: false,
                model_scope: None,
            });
        }
        if crate::cp_wire::panel::active_vm_id(&self.slots.project_root).as_deref() == Some(vm_id) {
            let _ = std::fs::remove_file(self.slots.project_root.join("vms").join("active.json"));
            self.slots.lifecycle.deps.panel.active_cleared();
        }
        let chat = self
            .slots
            .project_root
            .join("vms")
            .join(format!("{vm_id}-chat.json"));
        let _ = std::fs::remove_file(chat);
        if provider == "openai" {
            let computer_dir = self
                .slots
                .project_root
                .join("data")
                .join("computers")
                .join(vm_id);
            let _ = std::fs::remove_dir_all(computer_dir);
        }
    }

    async fn record_event(&self, event: Value) {
        tracing::info!(event = %event, "[slot-retire] lifecycle event");
        persist_lifecycle_event(&self.store, &self.slots, event).await;
    }
}

pub struct GatewaySlotJudgeRuntime {
    pub slots: Arc<SlotPlane>,
    pub p6r: Arc<P6Runtime>,
    pub store: Vm2Store,
    pub engine: Arc<SchedulerEngine>,
}

#[async_trait]
impl SlotJudgeRuntime for GatewaySlotJudgeRuntime {
    async fn live_nodes(&self) -> HashMap<String, Value> {
        let mut out = HashMap::new();
        for n in self.engine.live_snapshot().nodes {
            let key = n.node_key.as_str();
            let id = key
                .strip_prefix("claude_vm:")
                .or_else(|| key.strip_prefix("codex_vm:"));
            if let Some(id) = id {
                let mut reasons: Vec<String> = Vec::new();
                if let Some(r) = n.unschedulable_reason.as_ref()
                    && !r.is_empty()
                {
                    reasons.push(r.to_string());
                }
                let unavail = !n.schedulable || !reasons.is_empty();
                out.insert(
                    id.to_owned(),
                    json!({
                        "node_key": key,
                        "inflight": n.effective_in_flight,
                        "availability_state": if unavail { "unavailable" } else { "available" },
                        "unavailable_reasons": reasons,
                    }),
                );
            }
        }
        out
    }

    async fn unrest_node(&self, vm_id: &str) {
        for prefix in ["claude_vm", "codex_vm"] {
            let _ = self.engine.unrest(UnrestRequest {
                node_key: NodeKey::new(format!("{prefix}:{vm_id}")),
                clear_ban: false,
                permanent_only: false,
                credential_replaced: false,
                model_scope: None,
            });
        }
    }

    async fn probe_slot(&self, vm_id: &str) -> Value {
        let Some(usage) = self.p6r.usage.get().cloned() else {
            return json!({
                "ok": false,
                "inconclusive": true,
                "code": "usage_probe_unwired",
                "error": "usage probe plane not attached",
                "slot_id": vm_id,
            });
        };
        let raw = usage.probe_one(vm_id, true, true).await;
        let status = raw.get("status").and_then(Value::as_u64);
        let body = raw.get("body").unwrap_or(&raw);
        let ok = status.is_none_or(|s| (200..300).contains(&s))
            && body.get("ok").and_then(Value::as_bool) != Some(false)
            && body.get("error").is_none();
        let code = body
            .pointer("/error/code")
            .or_else(|| body.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let err = body
            .pointer("/error/message")
            .or_else(|| {
                body.get("error")
                    .and_then(Value::as_str)
                    .map(|_| body.get("error").unwrap())
            })
            .and_then(Value::as_str)
            .map(str::to_owned);
        let inconclusive = !ok
            && (status.is_some_and(|s| s >= 500 || s == 429)
                || code.as_deref().is_some_and(|c| {
                    c == "timeout" || c == "network_error" || c == "usage_probe_unwired"
                }));
        json!({
            "ok": ok,
            "inconclusive": inconclusive,
            "status": status,
            "code": code,
            "error": err,
            "slot_id": vm_id,
        })
    }

    async fn refresh_slot(&self, vm_id: &str) -> Value {
        let Ok(Some(vm_js)) = self.slots.vm_store.read(vm_id) else {
            return json!({
                "ok": false,
                "inconclusive": false,
                "code": "vm_not_found",
                "error": "vm not found",
                "slot_id": vm_id,
            });
        };
        let vm = to_serde(&JsValue::Object(vm_js));
        let Some(slot) =
            crate::cp_wire::refresh_record::oauth_slot_ref(&self.slots.project_root, &vm)
        else {
            return json!({
                "ok": false,
                "inconclusive": true,
                "code": "proxy_required",
                "error": "slot has no exit for refresh",
                "slot_id": vm_id,
            });
        };
        let outcome = self
            .slots
            .refresh
            .ensure(
                &slot,
                &vm2_oauth::refresh::EnsureOptions {
                    force: true,
                    timeout_ms: Some(20_000),
                    ..Default::default()
                },
            )
            .await;
        let ok = outcome.ok() || outcome.mapped.get("status").and_then(Value::as_u64) == Some(200);
        let code = outcome
            .mapped
            .pointer("/error/code")
            .or_else(|| outcome.mapped.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let error = outcome
            .mapped
            .pointer("/error/message")
            .or_else(|| outcome.mapped.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        json!({
            "ok": ok,
            "exclusive": true,
            "code": code,
            "error": error,
            "slot_id": vm_id,
        })
    }

    async fn record_event(&self, event: Value) {
        tracing::info!(event = %event, "[slot-judge] lifecycle event");
        persist_lifecycle_event(&self.store, &self.slots, event).await;
    }
}

pub struct GatewaySlotReconcileRuntime {
    pub slots: Arc<SlotPlane>,
    pub store: Vm2Store,
    pub data_dir: PathBuf,
}

impl GatewaySlotReconcileRuntime {
    /// Look up the last known account for a missing slot from `slot_identities` / `credential_lifecycles`
    /// so `A1` reserves `retired_for` before unbinding (`accountOfSlot` in `slot-reconciler.mjs`).
    async fn account_of_slot(&self, vm_id: &str) -> Option<Value> {
        let c = self.store.db().heavy().await.ok()?;
        if let Ok(Some(row)) = c
            .query_opt(
                "SELECT provider, email, account_uuid FROM slot_identities \
                 WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
                &[&vm_id],
            )
            .await
        {
            let provider: Option<String> = row.try_get("provider").ok().flatten();
            let email: Option<String> = row.try_get("email").ok().flatten();
            let account_uuid: Option<String> = row.try_get("account_uuid").ok().flatten();
            if email.is_some() || account_uuid.is_some() {
                return Some(json!({
                    "provider": provider.unwrap_or_else(|| "anthropic".into()),
                    "email": email.map(|e| e.to_ascii_lowercase()),
                    "account_uuid": account_uuid,
                    "slot_id": vm_id,
                    "at": vm2_store::jscompat_local::iso_from_ms(now_ms()),
                }));
            }
        }
        if let Ok(Some(row)) = c
            .query_opt(
                "SELECT provider, email FROM credential_lifecycles \
                 WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
                &[&vm_id],
            )
            .await
        {
            let provider: Option<String> = row.try_get("provider").ok().flatten();
            let email: Option<String> = row.try_get("email").ok().flatten();
            if email.is_some() {
                return Some(json!({
                    "provider": provider.unwrap_or_else(|| "anthropic".into()),
                    "email": email.map(|e| e.to_ascii_lowercase()),
                    "account_uuid": Value::Null,
                    "slot_id": vm_id,
                    "at": vm2_store::jscompat_local::iso_from_ms(now_ms()),
                }));
            }
        }
        None
    }
}

#[async_trait]
impl SlotReconcileRuntime for GatewaySlotReconcileRuntime {
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
        let vms_dir = self.slots.vm_store.vms_dir();
        if !std::path::Path::new(&vms_dir).is_dir() {
            return Err(format!("vms_dir_unreadable: {vms_dir} is not a directory"));
        }
        std::fs::read_dir(&vms_dir).map_err(|e| format!("vms_dir_unreadable: {vms_dir}: {e}"))?;

        let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&vms_dir);
        if records.is_empty() && !skipped.is_empty() {
            return Err(format!(
                "vms_dir_read_errors: failed to read {} slot file(s)",
                skipped.len()
            ));
        }
        let disk_ids: HashSet<String> = records
            .into_iter()
            .map(|(id, _)| id)
            .filter(|id| !id.starts_with("gemini-") && !id.starts_with("gemini:"))
            .collect();
        let total_slots = disk_ids.len();

        let vms_repo = VmsRepo::new(self.store.clone());
        let pg_rows = vms_repo.list().await.map_err(|e| e.to_string())?;
        let pg_ids: HashSet<String> = pg_rows
            .into_iter()
            .map(|r| r.id)
            .filter(|id| !id.starts_with("gemini-") && !id.starts_with("gemini:"))
            .collect();

        let mut items = Vec::new();

        // E1 (STRICTLY REPORT-ONLY): PG `vms` row exists with no `vms/<id>.json` on disk.
        // Never fixable by any automatic or explicit class!
        for id in pg_ids.difference(&disk_ids) {
            items.push(json!({
                "check": "E1",
                "kind": "db_row_without_file",
                "id": id,
                "vm_id": id,
                "fixable": false,
                "detail": "pg vms row has no vm.json on disk (report-only E1)",
            }));
        }

        // A1: Stale proxy binding (proxy row lists a `bound_vm_id` absent on disk; split per (proxy_id, vm_id)).
        // A2: Local idle proxy egress (proxy has 0 bound slots while its local egress helper is still running).
        let proxy_rows = {
            let ctl = self.slots.proxies.ctl.lock().await;
            ctl.pool.rows().to_vec()
        };
        let egress_exec = self.slots.egress_runner.exec.get().cloned();
        for row in &proxy_rows {
            let pid = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
            if pid.is_empty() || vm2_slot::naming::is_local_egress_id(&pid) {
                continue;
            }
            let bound = bound_vm_ids_of(row);
            for bound_id in &bound {
                if !disk_ids.contains(bound_id)
                    && !bound_id.starts_with("gemini-")
                    && !bound_id.starts_with("gemini:")
                {
                    items.push(json!({
                        "check": "A1",
                        "id": pid,
                        "proxy_id": pid,
                        "vm_id": bound_id,
                        "missing_vm_ids": [bound_id],
                        "detail": "proxy bound to non-existent slot",
                    }));
                }
            }
            if bound.is_empty()
                && egress_exec
                    .as_ref()
                    .is_some_and(|exec| exec.helper_alive(&pid))
            {
                items.push(json!({
                    "check": "A2",
                    "id": pid,
                    "host": "local",
                    "detail": "idle local egress helper running with zero bound slots",
                }));
            }
        }

        // D3: Stale `active_vm` pointer in `vms/active.json`.
        if let Some(active) = crate::cp_wire::panel::active_vm_id(&self.slots.project_root)
            && !disk_ids.contains(&active)
            && !active.starts_with("gemini-")
            && !active.starts_with("gemini:")
        {
            items.push(json!({
                "check": "D3",
                "id": active,
                "kind": "active_vm:default",
                "detail": "active.json points to non-existent slot",
            }));
        }

        // H1: Slot archive exceeds byte cap or retention window.
        let archive_root = slot_archive_root(&self.data_dir);
        let usage = slot_archive_usage(&archive_root);
        let total_bytes = usage.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let max_age_ms = (DEFAULT_ARCHIVE_MAX_AGE_DAYS as i64) * 86_400_000;
        let cutoff = now_ms() - max_age_ms;
        let expired_count =
            vm2_panel::slot_archive::list_slot_archive_records(&archive_root, true, 0)
                .into_iter()
                .filter(|e| e.at_ms < cutoff)
                .count();
        if total_bytes > DEFAULT_ARCHIVE_MAX_BYTES || expired_count > 0 {
            items.push(json!({
                "check": "H1",
                "id": "archive",
                "bytes": total_bytes,
                "max_bytes": DEFAULT_ARCHIVE_MAX_BYTES,
                "expired": expired_count,
                "detail": "slot archive exceeds cap or retention window",
            }));
        }

        Ok((total_slots, items))
    }

    async fn fix_item(&self, item: &Value) -> Result<Value, String> {
        let check = item.get("check").and_then(Value::as_str).unwrap_or("");
        match check {
            "A1" => {
                let pid = item
                    .get("proxy_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing proxy_id".to_owned())?;
                let vm_id = item
                    .get("vm_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing vm_id".to_owned())?;
                // Re-verify slot is still gone on disk before unbinding.
                if self.slots.vm_store.read(vm_id).ok().flatten().is_some() {
                    return Ok(json!({ "fixed": false, "skipped": "slot_present" }));
                }
                let account = self.account_of_slot(vm_id).await;
                let res = persist_proxy_release_atomic(
                    &self.slots,
                    &self.store,
                    vm_id,
                    Some(pid),
                    account.clone(),
                    false,
                )
                .await?;
                Ok(json!({
                    "fixed": true,
                    "check": "A1",
                    "proxy_id": pid,
                    "unbound_vm_id": vm_id,
                    "reserved": account.is_some(),
                    "release": res,
                }))
            }
            "A2" => {
                let pid = item
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing proxy_id".to_owned())?;
                let (still_empty, pool_cfg) = {
                    let ctl = self.slots.proxies.ctl.lock().await;
                    let empty = ctl
                        .pool
                        .pool
                        .row(pid)
                        .is_none_or(|r| bound_vm_ids_of(r).is_empty());
                    (empty, ctl.pool.config.clone())
                };
                if !still_empty {
                    return Ok(json!({ "fixed": false, "skipped": "proxy_bound" }));
                }
                let Some(exec) = self.slots.egress_runner.exec.get() else {
                    return Ok(json!({ "fixed": false, "skipped": "egress_unwired" }));
                };
                exec.stop_proxy(pid, Some(&pool_cfg)).await;
                if exec.helper_alive(pid) {
                    return Err(format!("egress_stop_failed: proxy {pid} still alive"));
                }
                Ok(json!({ "fixed": true, "check": "A2", "proxy_id": pid }))
            }
            "D3" => {
                let vm_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing vm_id".to_owned())?;
                let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
                if self.slots.vm_store.read(vm_id).ok().flatten().is_some() {
                    return Ok(json!({ "fixed": false, "skipped": "slot_present" }));
                }
                if kind == "test_schedule" {
                    self.slots.lifecycle.deps.panel.test_schedule_remove(vm_id);
                    return Ok(json!({ "fixed": true, "check": "D3", "kind": kind, "id": vm_id }));
                }
                if kind.starts_with("active_vm:") {
                    if crate::cp_wire::panel::active_vm_id(&self.slots.project_root).as_deref()
                        != Some(vm_id)
                    {
                        return Ok(json!({ "fixed": false, "skipped": "active_vm_moved" }));
                    }
                    let _ = std::fs::remove_file(
                        self.slots.project_root.join("vms").join("active.json"),
                    );
                    self.slots.lifecycle.deps.panel.active_cleared();
                    return Ok(json!({ "fixed": true, "check": "D3", "kind": kind, "id": vm_id }));
                }
                Ok(json!({ "fixed": false, "skipped": "unsupported_d3_kind" }))
            }
            "H1" => {
                let root = slot_archive_root(&self.data_dir);
                let pruned = prune_slot_archives(
                    &root,
                    now_ms(),
                    DEFAULT_ARCHIVE_MAX_AGE_DAYS,
                    DEFAULT_ARCHIVE_MAX_BYTES,
                );
                Ok(json!({ "fixed": true, "check": "H1", "pruned": pruned }))
            }
            // E1 is strictly report-only — NEVER delete PG rows for E1.
            "E1" => Err("E1 is strictly report-only and cannot be repaired".into()),
            _ => Ok(json!({ "fixed": false, "skipped": true, "check": check })),
        }
    }
}

struct SettingsRepoStore(SettingsRepo);

#[async_trait]
impl vm2_panel::store::SettingsStore for SettingsRepoStore {
    async fn get(&self, key: &str) -> Result<Option<Value>, vm2_panel::store::StoreError> {
        self.0
            .get(key)
            .await
            .map_err(|e| vm2_panel::store::StoreError::Query(e.to_string()))
    }

    async fn set(
        &self,
        key: &str,
        value: &Value,
        _updated_at: &str,
    ) -> Result<(), vm2_panel::store::StoreError> {
        self.0
            .set(key, value)
            .await
            .map(|_| ())
            .map_err(|e| vm2_panel::store::StoreError::Query(e.to_string()))
    }

    async fn remove(&self, key: &str) -> Result<(), vm2_panel::store::StoreError> {
        self.0
            .remove(key)
            .await
            .map(|_| ())
            .map_err(|e| vm2_panel::store::StoreError::Query(e.to_string()))
    }
}

/// Assemble the [`SlotLifecycleBundle`] mounted on [`vm2_panel::PanelState`].
pub fn build_slot_lifecycle_bundle(
    slots: Arc<SlotPlane>,
    host: Arc<HostPlane>,
    p6r: Arc<P6Runtime>,
    store: Vm2Store,
    engine: Arc<SchedulerEngine>,
    data_dir: PathBuf,
) -> Arc<SlotLifecycleBundle> {
    let settings_store: Arc<dyn vm2_panel::store::SettingsStore> =
        Arc::new(SettingsRepoStore(SettingsRepo::new(store.clone())));
    let retire_rt = Arc::new(GatewaySlotRetireRuntime {
        slots: Arc::clone(&slots),
        host: Arc::clone(&host),
        store: store.clone(),
        engine: Arc::clone(&engine),
        data_dir: data_dir.clone(),
    });
    let retirer = Arc::new(SlotRetirer::new(Arc::clone(&slots.lifecycle), retire_rt));

    let judge_rt: Arc<dyn SlotJudgeRuntime> = Arc::new(GatewaySlotJudgeRuntime {
        slots: Arc::clone(&slots),
        p6r,
        store: store.clone(),
        engine: Arc::clone(&engine),
    });
    let judge = Arc::new(SlotJudge::new(
        Arc::clone(&slots.lifecycle),
        Arc::clone(&settings_store),
        Arc::clone(&judge_rt),
        Some(Arc::clone(&retirer)),
    ));

    let reconcile_rt = Arc::new(GatewaySlotReconcileRuntime {
        slots: Arc::clone(&slots),
        store: store.clone(),
        data_dir: data_dir.clone(),
    });
    let reconciler = Arc::new(SlotReconciler::new(
        settings_store,
        Arc::clone(&judge),
        reconcile_rt,
        Arc::new(now_ms),
    ));

    Arc::new(SlotLifecycleBundle {
        data_dir,
        judge,
        judge_runtime: judge_rt,
        retirer,
        reconciler,
    })
}

/// Register Leader-only background loops for slot judge (60s), slot reconciler (300s),
/// and retire sweep + archive prune (60s).
pub fn register_jobs(runner: &Arc<JobRunner>, bundle: Arc<SlotLifecycleBundle>) {
    // 1. Slot judge (60s, Leader-only; auto_quarantine/auto_retire OFF unless settings enable).
    let judge = Arc::clone(&bundle.judge);
    runner.register(
        JobSpec::leader("slot-judge", Duration::from_secs(60))
            .initial_delay(Duration::from_secs(45))
            .timeout(Duration::from_secs(120)),
        job(move |_ctx| {
            let j = Arc::clone(&judge);
            async move {
                let _ = j.run_once().await;
                Ok(JobOutcome::Done)
            }
        }),
    );

    // 2. Slot reconciler (300s, Leader-only; only fixes classes enabled in settings['slot_lifecycle'].reconcile.autofix).
    let reconciler = Arc::clone(&bundle.reconciler);
    runner.register(
        JobSpec::leader("slot-reconciler", Duration::from_secs(300))
            .initial_delay(Duration::from_secs(90))
            .timeout(Duration::from_secs(180)),
        job(move |_ctx| {
            let r = Arc::clone(&reconciler);
            async move {
                let _ = r.run_now(None).await;
                Ok(JobOutcome::Done)
            }
        }),
    );

    // 3. In-flight retire sweep + archive retention pruning (60s, Leader-only).
    let retirer = Arc::clone(&bundle.retirer);
    let data_dir = bundle.data_dir.clone();
    runner.register(
        JobSpec::leader("slot-retire-sweep", Duration::from_secs(60))
            .initial_delay(Duration::from_secs(30))
            .timeout(Duration::from_secs(120)),
        job(move |_ctx| {
            let r = Arc::clone(&retirer);
            let dir = data_dir.clone();
            async move {
                let _ = r.sweep_in_flight().await;
                let root = slot_archive_root(&dir);
                let _ = prune_slot_archives(
                    &root,
                    now_ms(),
                    DEFAULT_ARCHIVE_MAX_AGE_DAYS,
                    DEFAULT_ARCHIVE_MAX_BYTES,
                );
                Ok(JobOutcome::Done)
            }
        }),
    );
}
