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
use vm2_store::repos::proxies::{
    ProxiesRepo, bound_vm_ids_of as pg_bound_vm_ids_of,
    encode_bound_vm_ids as pg_encode_bound_vm_ids,
};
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
    // P2-2: Only fill missing attribution fields from disk; never overwrite pre-trash snapshot
    // fields (`provider`, `email`, `slot_code`, `account_uuid`) passed by `SlotRetirer`.
    let needs_lookup = !obj.contains_key("provider")
        || !obj.contains_key("email")
        || (!obj.contains_key("slot_code") && !obj.contains_key("slotCode"));
    if needs_lookup
        && let Some(ref sid) = slot_id
        && let Ok(Some(vm_js)) = slots.vm_store.read(sid)
    {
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

/// Apply unbind (+ optional `retired_for` reservation) using canonical PG multi-bind codec,
/// persisting to PG FIRST under the serialized proxy control lock, committing into the in-memory
/// pool ONLY after PG succeeds, and basing the egress-stop decision on the final committed PG
/// occupancy count (P1-B).
pub(crate) async fn persist_proxy_release_atomic(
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

    // Serialize the entire PG read -> stage -> PG upsert -> in-memory commit under `ctl` lock so
    // concurrent releases cannot lost-update multi-bound `bound_vm_id` arrays.
    let mut ctl = slots.proxies.ctl.lock().await;
    let pool_cfg = ctl.pool.config.clone();

    let repo = ProxiesRepo::new(store.clone());
    let pg_list = repo
        .load_all()
        .await
        .map_err(|e| format!("proxy_pg_read_failed: failed to read proxies from PG: {e}"))?;
    let mut pg_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for m in pg_list {
        if let Some(id) = m.get("id").and_then(Value::as_str) {
            pg_by_id.insert(id.to_owned(), m);
        }
    }

    // Build authoritative binding map per proxy by decoding PG rows with the canonical multi-bind
    // codec (`vm2_store::repos::proxies::bound_vm_ids_of`), unioned with any in-memory bindings.
    let mut pg_bound_pids: HashSet<String> = HashSet::new();
    for (id, row) in &pg_by_id {
        if pg_bound_vm_ids_of(row).iter().any(|b| b == vm_id) {
            pg_bound_pids.insert(id.clone());
        }
    }
    let mem_bound_pids: HashSet<String> = ctl
        .pool
        .rows()
        .iter()
        .filter(|r| bound_vm_ids_of(r).iter().any(|b| b == vm_id))
        .filter_map(|r| r.get("id").map(JsValue::to_js_string))
        .collect();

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
        || pid_opt.is_some_and(|pid| {
            pg_by_id.get(pid).is_some_and(|m| {
                let js = from_serde(m.get("retired_for").unwrap_or(&Value::Null));
                parse_retired_for_js(Some(&js))
                    .into_iter()
                    .flatten()
                    .any(|e| e.get("slot_id").and_then(JsValue::as_str) == Some(vm_id))
            })
        });

    let bound_anywhere = !mem_bound_pids.is_empty() || !pg_bound_pids.is_empty();
    let reserved_everywhere = mem_reserved && pg_reserved;

    let (already_ok, remaining_bound_on_pid) =
        if only_if_lost && !bound_anywhere && reserved_everywhere {
            let rem = pid_opt
                .and_then(|pid| pg_by_id.get(pid))
                .map(pg_bound_vm_ids_of)
                .map(|v| v.len())
                .unwrap_or(0);
            (true, rem)
        } else {
            // Stage full-fidelity rows on clones preserving ALL non-retiring multi-bindings from PG
            // (including PG-only bindings absent from memory!) and encoding `bound_vm_id` via
            // `vm2_store::repos::proxies::encode_bound_vm_ids`.
            let mut affected_pids: HashSet<String> = mem_bound_pids;
            affected_pids.extend(pg_bound_pids);
            if let Some(pid) = pid_opt
                && !is_local
                && reserve_entry.is_some()
            {
                affected_pids.insert(pid.to_owned());
            }

            let mut rows_to_upsert: Vec<Map<String, Value>> = Vec::new();
            let mut committed_ids_by_pid: HashMap<String, Vec<String>> = HashMap::new();
            let mut committed_retired_by_pid: HashMap<String, Value> = HashMap::new();

            for pid in &affected_pids {
                // Start from authoritative PG row when present, else fall back to in-memory row.
                let mut base: Map<String, Value> = if let Some(pg_row) = pg_by_id.get(pid) {
                    pg_row.clone()
                } else if let Some(mem_row) = ctl.pool.pool.row(pid)
                    && let Value::Object(m) = to_serde(&JsValue::Object(mem_row.clone()))
                {
                    m
                } else {
                    continue;
                };

                // Merge PG + memory bindings in stable order, then remove ONLY `vm_id`.
                let mut merged = pg_bound_vm_ids_of(&base);
                if let Some(mem_row) = ctl.pool.pool.row(pid) {
                    for id in bound_vm_ids_of(mem_row) {
                        if !merged.contains(&id) {
                            merged.push(id);
                        }
                    }
                }
                merged.retain(|x| x != vm_id);

                let ids_val = Value::Array(merged.iter().cloned().map(Value::String).collect());
                let encoded = pg_encode_bound_vm_ids(&ids_val);
                base.insert("bound_vm_ids".into(), ids_val);
                base.insert(
                    "bound_vm_id".into(),
                    encoded.map(Value::String).unwrap_or(Value::Null),
                );
                base.insert("updated_at".into(), Value::String(now_iso.clone()));

                // Apply `retired_for` reservation on the retiring slot's own non-local proxy using a
                // single-row staged ProxyPool so formatting/dedupe/cap matches Node 1:1.
                if Some(pid.as_str()) == pid_opt
                    && !is_local
                    && let Some(ref entry) = reserve_entry
                {
                    let mut single_row_js = match from_serde(&Value::Object(base.clone())) {
                        JsValue::Object(o) => o,
                        _ => JsObject::new(),
                    };
                    // Preserve existing `retired_for` from memory if PG row had none.
                    if single_row_js.get("retired_for").is_none_or(|v| v.is_null())
                        && let Some(mem_row) = ctl.pool.pool.row(pid)
                        && let Some(rf) = mem_row.get("retired_for").cloned()
                    {
                        single_row_js.set("retired_for", rf);
                    }
                    let mut mini_pool = vm2_slot::exit::ProxyPool::new(
                        vec![single_row_js],
                        ctl.pool.pool.config.clone(),
                    );
                    let entry_js = match from_serde(entry) {
                        JsValue::Object(o) => o,
                        _ => JsObject::new(),
                    };
                    if let Err(code) = mini_pool.mark_retired(pid, &entry_js, &now_iso) {
                        return Err(format!("proxy_mark_retired_failed: {code}"));
                    }
                    if let Some(updated_js) = mini_pool.row(pid) {
                        let rf_val = updated_js
                            .get("retired_for")
                            .map(to_serde)
                            .unwrap_or(Value::Null);
                        base.insert("retired_for".into(), rf_val.clone());
                        committed_retired_by_pid.insert(pid.clone(), rf_val);
                    }
                }

                committed_ids_by_pid.insert(pid.clone(), merged);
                rows_to_upsert.push(base);
            }

            // 1. Persist to PG FIRST (never mutate live in-memory pool before PG confirms!).
            if !rows_to_upsert.is_empty() {
                repo.upsert_many(&rows_to_upsert)
                    .await
                    .map_err(|e| format!("proxy_persist_failed: {e}"))?
                    .publish(store.cache().as_ref());
            }

            // 2. PG succeeded -> now commit the exact persisted bindings & `retired_for` into memory.
            let mut next_rows: Vec<JsObject> = ctl.pool.rows().to_vec();
            for row in &mut next_rows {
                let pid = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
                if let Some(ids) = committed_ids_by_pid.get(&pid) {
                    let arr: Vec<JsValue> = ids.iter().map(|s| JsValue::from(s.as_str())).collect();
                    row.set("bound_vm_ids", JsValue::Array(arr));
                    row.set("bound_vm_id", JsValue::from(ids.first().cloned()));
                    if let Some(rf) = committed_retired_by_pid.get(&pid) {
                        row.set("retired_for", from_serde(rf));
                    }
                }
            }
            let next_cfg = ctl.pool.pool.config.clone();
            ctl.pool.pool = vm2_slot::exit::ProxyPool::new(next_rows, next_cfg);
            ctl.pool.pool.unbind_vm(vm_id);

            // Compute final occupancy from the committed PG state (never stale memory!).
            let rem = pid_opt
                .map(|pid| {
                    if let Some(ids) = committed_ids_by_pid.get(pid) {
                        ids.len()
                    } else {
                        pg_by_id
                            .get(pid)
                            .map(pg_bound_vm_ids_of)
                            .map(|v| v.len())
                            .unwrap_or(0)
                    }
                })
                .unwrap_or(0);
            (false, rem)
        };
    drop(ctl);

    // 3. If the slot's non-local proxy now has 0 committed PG bindings, stop its egress helper.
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
        let vm_val = to_serde(&JsValue::Object(vm_js.clone()));
        // P1-D: Fail hard if a credential file exists on disk but is unreadable/corrupt.
        let _ = vm2_panel::slot_archive::slot_disk_credential_presence(
            std::path::Path::new(&self.slots.lifecycle.deps.project_root),
            &vm_val,
        )?;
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
        // P1-I: Coordinate with `pg_mirror` flush interlock (`wt.flush` lock + drop any queued
        // write-through upsert + enqueue durable pending delete) BEFORE running the 7-table CTE.
        self.slots
            .lifecycle
            .deps
            .mirror
            .delete(vm_id)
            .await
            .map_err(|e| format!("pg_mirror_delete_failed: {e}"))?;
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
        decode_usage_probe_response(vm_id, &raw)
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
    ///
    /// P1-J: Queries ONLY actual columns in `migrations/019_slot_identities_and_credential_lifecycles.sql`
    /// (never nonexistent `slot_identities.account_uuid`) and returns `Err` on SQL/DB failures so
    /// A1 repair aborts rather than stripping a binding without reservation.
    pub(crate) async fn account_of_slot(&self, vm_id: &str) -> Result<Option<Value>, String> {
        query_account_of_slot(&self.store, vm_id).await
    }
}

/// Pure DB query helper for P1-J (`slot_identities` + `credential_lifecycles`), directly testable
/// against PG18.
pub(crate) async fn query_account_of_slot(
    store: &Vm2Store,
    vm_id: &str,
) -> Result<Option<Value>, String> {
    let c = store
        .db()
        .heavy()
        .await
        .map_err(|e| format!("account_of_slot_db_connect_failed: {e}"))?;
    let id_row = c
        .query_opt(
            "SELECT provider, email FROM slot_identities \
             WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
            &[&vm_id],
        )
        .await
        .map_err(|e| format!("account_of_slot_identities_query_failed: {e}"))?;
    let lc_row = c
        .query_opt(
            "SELECT provider, email, external_account_id FROM credential_lifecycles \
             WHERE slot_id = $1 ORDER BY updated_at DESC LIMIT 1",
            &[&vm_id],
        )
        .await
        .map_err(|e| format!("account_of_slot_lifecycles_query_failed: {e}"))?;

    let id_provider: Option<String> = id_row
        .as_ref()
        .and_then(|r| r.try_get("provider").ok().flatten());
    let id_email: Option<String> = id_row
        .as_ref()
        .and_then(|r| r.try_get("email").ok().flatten())
        .map(|s: String| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let lc_provider: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("provider").ok().flatten());
    let lc_email: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("email").ok().flatten())
        .map(|s: String| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let lc_ext_id: Option<String> = lc_row
        .as_ref()
        .and_then(|r| r.try_get("external_account_id").ok().flatten())
        .map(|s: String| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let email = id_email.or(lc_email);
    let account_uuid = lc_ext_id;
    let provider = id_provider
        .or(lc_provider)
        .unwrap_or_else(|| "anthropic".into());

    if email.is_some() || account_uuid.is_some() {
        return Ok(Some(json!({
            "provider": provider,
            "email": email,
            "account_uuid": account_uuid,
            "slot_id": vm_id,
            "at": vm2_store::jscompat_local::iso_from_ms(now_ms()),
        })));
    }
    Ok(None)
}

/// Decode `UsageProbe::probe_one` response (`{ ok: true, data: { ok, rate_limited, via, source, ... } }`)
/// matching `2.0.214-slot-lifecycle/vm/slot-judge.mjs:114` (P1-E).
pub(crate) fn decode_usage_probe_response(vm_id: &str, raw: &Value) -> Value {
    let status = raw.get("status").and_then(Value::as_u64);
    let body = raw.get("body").unwrap_or(raw);
    let inner = body.get("data").filter(|v| v.is_object());
    let outer_ok = status.is_none_or(|s| (200..300).contains(&s))
        && body.get("ok").and_then(Value::as_bool) != Some(false)
        && body.get("error").is_none_or(Value::is_null);

    if let Some(data) = inner {
        let rate_limited = data
            .get("rate_limited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let usage_scope_missing = data
            .get("usage_scope_missing")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let via = data.get("via").and_then(Value::as_str).unwrap_or("");
        let source = data.get("source").and_then(Value::as_str).unwrap_or("");
        let via_lower = via.to_ascii_lowercase();
        let src_lower = source.to_ascii_lowercase();
        let passive_or_cached = via_lower == "passive-headers"
            || via_lower.contains("passive")
            || via_lower.contains("cache")
            || src_lower.contains("passive")
            || src_lower.contains("cache");
        let inner_ok = data.get("ok").and_then(Value::as_bool);
        let inner_err = data
            .get("error")
            .filter(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));
        let code = data
            .pointer("/error/code")
            .or_else(|| data.get("code"))
            .or_else(|| body.pointer("/error/code"))
            .or_else(|| body.get("code"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let err_msg = inner_err
            .and_then(|e| {
                e.as_str()
                    .map(str::to_owned)
                    .or_else(|| e.get("message").and_then(Value::as_str).map(str::to_owned))
            })
            .or_else(|| {
                body.pointer("/error/message")
                    .or_else(|| body.get("error"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });

        // Passive headers, cached windows, rate limits, or missing usage scope cannot prove
        // credential liveness (or death) -> classify as `inconclusive` (`slot-judge.mjs:114`).
        if rate_limited || usage_scope_missing || passive_or_cached {
            let reason_code = if rate_limited {
                "rate_limited"
            } else if usage_scope_missing {
                "usage_scope_missing"
            } else {
                "passive_or_cached"
            };
            return json!({
                "ok": false,
                "inconclusive": true,
                "status": status,
                "rate_limited": rate_limited,
                "via": via,
                "source": source,
                "code": code.unwrap_or_else(|| reason_code.to_owned()),
                "error": err_msg,
                "slot_id": vm_id,
            });
        }

        let ok = outer_ok && inner_ok == Some(true) && inner_err.is_none();
        let err_lower = err_msg.as_deref().unwrap_or("").to_ascii_lowercase();
        let transient_err = err_lower.contains("timeout")
            || err_lower.contains("timed out")
            || err_lower.contains("econnreset")
            || err_lower.contains("econnrefused")
            || err_lower.contains("network")
            || err_lower.contains("rate limit")
            || err_lower.contains("429")
            || err_lower.contains("502")
            || err_lower.contains("503")
            || err_lower.contains("504");
        let inconclusive = !ok
            && (status.is_some_and(|s| s >= 500 || s == 429)
                || code.as_deref().is_some_and(|c| {
                    matches!(
                        c,
                        "timeout"
                            | "network_error"
                            | "rate_limited"
                            | "usage_probe_unwired"
                            | "transient"
                    )
                })
                || transient_err);
        return json!({
            "ok": ok,
            "inconclusive": inconclusive,
            "status": status,
            "via": via,
            "source": source,
            "code": code,
            "error": err_msg,
            "slot_id": vm_id,
        });
    }

    let code = body
        .pointer("/error/code")
        .or_else(|| body.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let err = body
        .pointer("/error/message")
        .or_else(|| body.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let inconclusive = !outer_ok
        && (status.is_some_and(|s| s >= 500 || s == 429)
            || code.as_deref().is_some_and(|c| {
                c == "timeout" || c == "network_error" || c == "usage_probe_unwired"
            }));
    json!({
        "ok": outer_ok,
        "inconclusive": inconclusive,
        "status": status,
        "code": code,
        "error": err,
        "slot_id": vm_id,
    })
}

#[async_trait]
impl SlotReconcileRuntime for GatewaySlotReconcileRuntime {
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
        let vms_dir = self.slots.vm_store.vms_dir();
        if !std::path::Path::new(&vms_dir).is_dir() {
            return Err(format!("vms_dir_unreadable: {vms_dir} is not a directory"));
        }
        std::fs::read_dir(&vms_dir).map_err(|e| format!("vms_dir_unreadable: {vms_dir}: {e}"))?;

        // P1-C: ANY unreadable/malformed slot JSON file MUST mark the scan unreliable/unsafe so
        // its ID is NEVER treated as absent for A1 proxy unbind or D3 active_vm clear!
        let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&vms_dir);
        if !skipped.is_empty() {
            let names: Vec<String> = skipped.iter().map(|s| format!("{s:?}")).collect();
            return Err(format!(
                "vms_dir_partial_read_error: {} unreadable/malformed slot file(s): {}",
                skipped.len(),
                names.join(", ")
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
                // P1-C: Distinguish `Ok(None)` (genuinely absent) from `Err` (unreadable/malformed).
                match self.slots.vm_store.read(vm_id) {
                    Ok(Some(_)) => return Ok(json!({ "fixed": false, "skipped": "slot_present" })),
                    Ok(None) => {}
                    Err(e) => {
                        return Err(format!(
                            "slot_record_unreadable: refusing A1 unbind for {vm_id}: {e}"
                        ));
                    }
                }
                // P1-J: Propagate DB errors so we NEVER strip a proxy binding without reservation
                // when `slot_identities`/`credential_lifecycles` cannot be read.
                let account = self.account_of_slot(vm_id).await?;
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
                // Check committed PG occupancy rather than potentially stale memory.
                let repo = ProxiesRepo::new(self.store.clone());
                let pg_rows = repo
                    .load_all()
                    .await
                    .map_err(|e| format!("proxy_pg_read_failed: {e}"))?;
                let pg_bound_count = pg_rows
                    .iter()
                    .find(|m| m.get("id").and_then(Value::as_str) == Some(pid))
                    .map(pg_bound_vm_ids_of)
                    .map(|v| v.len())
                    .unwrap_or(0);
                let (mem_empty, pool_cfg) = {
                    let ctl = self.slots.proxies.ctl.lock().await;
                    let empty = ctl
                        .pool
                        .pool
                        .row(pid)
                        .is_none_or(|r| bound_vm_ids_of(r).is_empty());
                    (empty, ctl.pool.config.clone())
                };
                if pg_bound_count > 0 || !mem_empty {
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
                match self.slots.vm_store.read(vm_id) {
                    Ok(Some(_)) => return Ok(json!({ "fixed": false, "skipped": "slot_present" })),
                    Ok(None) => {}
                    Err(e) => {
                        return Err(format!(
                            "slot_record_unreadable: refusing D3 clear for {vm_id}: {e}"
                        ));
                    }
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
                Err(format!("unsupported_d3_kind: {kind}"))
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
            other => Err(format!(
                "unsupported_reconcile_class: {other} is not implemented for automatic repair"
            )),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p1_e_decode_usage_probe_nested_failure_and_passive_cached_inconclusive() {
        // Real `build_probe_one` envelope with outer ok:true and inner data.ok:false MUST NOT be alive!
        let nested_fail = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": false,
                "rate_limited": false,
                "via": "oauth-api",
                "source": "anthropic",
                "error": "401 account_disabled"
            }
        });
        let dec = decode_usage_probe_response("vm-1", &nested_fail);
        assert_eq!(dec["ok"], json!(false));
        assert_eq!(dec["inconclusive"], json!(false));
        assert!(
            dec["error"]
                .as_str()
                .unwrap_or("")
                .contains("account_disabled")
        );

        // Passive headers or cached windows MUST classify as inconclusive (not alive).
        let passive = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": false,
                "via": "passive-headers",
                "source": "headers"
            }
        });
        let dec_p = decode_usage_probe_response("vm-1", &passive);
        assert_eq!(dec_p["ok"], json!(false));
        assert_eq!(dec_p["inconclusive"], json!(true));

        // Rate-limited response MUST classify as inconclusive.
        let rl = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": true,
                "via": "oauth-api",
                "source": "cached"
            }
        });
        let dec_rl = decode_usage_probe_response("vm-1", &rl);
        assert_eq!(dec_rl["ok"], json!(false));
        assert_eq!(dec_rl["inconclusive"], json!(true));

        // Fresh direct probe with inner ok:true is alive.
        let alive = json!({
            "ok": true,
            "data": {
                "vm_id": "vm-1",
                "ok": true,
                "rate_limited": false,
                "via": "oauth-api",
                "source": "live",
                "error": null
            }
        });
        let dec_ok = decode_usage_probe_response("vm-1", &alive);
        assert_eq!(dec_ok["ok"], json!(true));
        assert_eq!(dec_ok["inconclusive"], json!(false));
    }

    #[test]
    fn p1_b_multi_bind_codec_preserves_all_remaining_bindings() {
        let mut row = Map::new();
        row.insert("bound_vm_id".into(), json!(r#"["vm-a","vm-b","vm-c"]"#));
        let mut ids = pg_bound_vm_ids_of(&row);
        assert_eq!(ids, vec!["vm-a", "vm-b", "vm-c"]);
        ids.retain(|x| x != "vm-a");
        let encoded = pg_encode_bound_vm_ids(&json!(ids));
        assert_eq!(encoded.as_deref(), Some(r#"["vm-b","vm-c"]"#));

        let mut row2 = Map::new();
        row2.insert("bound_vm_id".into(), json!(encoded.unwrap()));
        let mut ids2 = pg_bound_vm_ids_of(&row2);
        assert_eq!(ids2, vec!["vm-b", "vm-c"]);
        ids2.retain(|x| x != "vm-b");
        assert_eq!(
            pg_encode_bound_vm_ids(&json!(ids2)).as_deref(),
            Some("vm-c")
        );
    }

    #[tokio::test]
    async fn p1_j_and_p1_b_real_pg18_slot_identities_and_multibind_proxies() {
        let Ok(pg_url) = std::env::var("VM2API_TEST_PG_URL") else {
            return;
        };
        if pg_url.trim().is_empty() {
            return;
        }
        let gw = gateway_store::GatewayStore::open(&gateway_store::StoreConfig {
            database_url: Some(pg_url),
            ..Default::default()
        })
        .await
        .expect("connect PG18");
        let store = Vm2Store::from_gateway(&gw);
        let c = store.db().heavy().await.expect("heavy conn");

        // P1-J: Insert an identity-only row into real PG18 `slot_identities` (which has NO
        // `account_uuid` column!) and verify `query_account_of_slot` returns the email reservation.
        let slot_id = format!("vm-p1j-{}", now_ms());
        let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms());
        let _ = c
            .execute(
                "INSERT INTO slot_identities \
                 (slot_id, raw_id, provider, slot_seq, slot_code, email, active, created_at, updated_at) \
                 VALUES ($1, $1, 'anthropic', 9999, 'vm-a-9999', 'P1J@Example.COM', 1, $2, $2) \
                 ON CONFLICT (slot_id) DO UPDATE SET email = EXCLUDED.email, updated_at = EXCLUDED.updated_at",
                &[&slot_id, &now_iso],
            )
            .await
            .expect("insert slot_identities");
        let found = query_account_of_slot(&store, &slot_id)
            .await
            .expect("query_account_of_slot must succeed without nonexistent account_uuid column")
            .expect("identity-only row must produce reservation entry");
        assert_eq!(found["email"], json!("p1j@example.com"));
        assert_eq!(found["provider"], json!("anthropic"));
        assert_eq!(found["slot_id"], json!(slot_id));
        let _ = c
            .execute(
                "DELETE FROM slot_identities WHERE slot_id = $1",
                &[&slot_id],
            )
            .await;

        // P1-B: Real PG18 multi-bound proxy row (`["vm-a","vm-b","vm-c"]`) round-trips cleanly via
        // ProxiesRepo::upsert_many + load_all without truncating beyond the first ID.
        let pid = format!("px-p1b-{}", now_ms());
        let repo = ProxiesRepo::new(store.clone());
        let mut p_row = Map::new();
        p_row.insert("id".into(), json!(pid));
        p_row.insert("name".into(), json!("p1b-multi"));
        p_row.insert("protocol".into(), json!("socks5"));
        p_row.insert("host".into(), json!("127.0.0.1"));
        p_row.insert("port".into(), json!(1080));
        p_row.insert("enabled".into(), json!(true));
        p_row.insert(
            "bound_vm_id".into(),
            json!(pg_encode_bound_vm_ids(&json!(["vm-a", "vm-b", "vm-c"])).unwrap()),
        );
        repo.upsert_many(&[p_row])
            .await
            .expect("upsert proxy")
            .publish(store.cache().as_ref());
        let loaded = repo.load_all().await.expect("load proxies");
        let got = loaded
            .iter()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(pid.as_str()))
            .expect("proxy present in PG");
        let mut rem = pg_bound_vm_ids_of(got);
        assert_eq!(rem, vec!["vm-a", "vm-b", "vm-c"]);
        rem.retain(|x| x != "vm-a");
        let mut updated = got.clone();
        updated.insert(
            "bound_vm_id".into(),
            json!(pg_encode_bound_vm_ids(&json!(rem)).unwrap()),
        );
        repo.upsert_many(&[updated])
            .await
            .expect("upsert unbound proxy")
            .publish(store.cache().as_ref());
        let loaded2 = repo.load_all().await.expect("reload proxies");
        let got2 = loaded2
            .iter()
            .find(|m| m.get("id").and_then(Value::as_str) == Some(pid.as_str()))
            .expect("proxy still present");
        assert_eq!(
            pg_bound_vm_ids_of(got2),
            vec!["vm-b", "vm-c"],
            "retiring vm-a must preserve both vm-b and vm-c in PG"
        );
        let _ = c
            .execute("DELETE FROM proxies WHERE id = $1", &[&pid])
            .await;

        // P1-G: Atomic key + afo_key_meta create in one PG tx, atomic delete+archive, and delayed
        // update-after-delete rejection (never resurrects metadata or erases afo_key_meta_archive).
        let kid = format!("key_p1g_{}", now_ms());
        let meta_store = vm2_panel::afo_key_meta::AfoKeyMetaStore::new(
            Arc::new(vm2_panel::store::MemorySettings::default()),
            None,
        );
        {
            let mut conn = store.db().write().await.expect("pg write conn");
            let tx = conn.transaction().await.expect("begin tx");
            tx.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, created_at, updated_at) \
                 VALUES ($1, 'p1g-test', $2, 'sk-p1g-', $3, 'active', $4, $4)",
                &[&kid, &format!("hmac:{kid}"), &format!("hash-{kid}"), &now_iso],
            )
            .await
            .expect("insert api_key");
            let meta = json!({ "role": "buyer", "afo_user_id": "buyer-p1g", "format": "api" });
            let saved = meta_store
                .apply_meta_in_tx(
                    &tx,
                    &kid,
                    vm2_panel::afo_key_meta::AfoMetaTxOp::Set(&meta),
                    &now_iso,
                )
                .await
                .expect("apply_meta_in_tx");
            assert!(saved.is_some());
            tx.commit().await.expect("commit atomic create");
        }
        assert!(
            meta_store
                .delete_key_and_archive_pg(&store, &kid)
                .await
                .expect("delete_key_and_archive_pg")
        );
        let late_meta = json!({ "role": "buyer", "afo_user_id": "buyer-late", "format": "api" });
        let late_err = meta_store
            .set_pg(&store, &kid, &late_meta)
            .await
            .expect_err("delayed set_pg after delete must fail");
        assert_eq!(late_err, "api_key_not_found");
        let active_val: Option<String> = c
            .query_opt("SELECT value FROM settings WHERE key = 'afo_key_meta'", &[])
            .await
            .unwrap()
            .and_then(|r| r.try_get(0).ok());
        let active_json: Value = active_val
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        assert!(active_json.get(&kid).is_none());
        let arch_val: Option<String> = c
            .query_opt(
                "SELECT value FROM settings WHERE key = 'afo_key_meta_archive'",
                &[],
            )
            .await
            .unwrap()
            .and_then(|r| r.try_get(0).ok());
        let arch_json: Value = arch_val
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| json!({}));
        assert!(arch_json.get(&kid).is_some());

        // P2-4: Monotonic PG `GREATEST` revoke-all never regresses `pool_share.not_before` on
        // out-of-order concurrent timestamps (write T2, then older T1 -> PG keeps T2!).
        let base_ts = now_ms() + 100_000;
        let t_high = base_ts + 50_000;
        let t_low = base_ts + 10_000;
        let panel_state = vm2_panel::state::PanelStateBuilder::new(
            vm2_panel::config::PanelConfig::default(),
            Arc::new(vm2_panel::store::MemorySettings::default()),
            Arc::new(vm2_panel::store::MemoryUsers::default()),
            Arc::new(vm2_panel::store::MemorySessions::default()),
        )
        .data(vm2_panel::services::PanelData::new(
            store.clone(),
            Arc::new(vm2_panel::services::NoSlots),
        ))
        .build();
        let c_high = vm2_panel::pool_share::persist_monotonic_not_before(&panel_state, t_high)
            .await
            .expect("persist t_high");
        assert!(c_high >= t_high);
        let c_low = vm2_panel::pool_share::persist_monotonic_not_before(&panel_state, t_low)
            .await
            .expect("persist out-of-order t_low");
        assert_eq!(
            c_low, c_high,
            "out-of-order older revoke-all must NOT regress committed not_before"
        );
    }
}
