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
use vm2_afo::slot_archive::{
    DEFAULT_ARCHIVE_MAX_AGE_DAYS, DEFAULT_ARCHIVE_MAX_BYTES, slot_archive_root,
};
use vm2_afo::slot_judge::{SlotJudge, SlotJudgeRuntime};
use vm2_afo::slot_lifecycle_routes::SlotLifecycleBundle;
use vm2_afo::slot_reconciler::{SlotReconcileRuntime, SlotReconciler};
use vm2_afo::slot_retire::{SlotRetireRuntime, SlotRetirer};
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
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
    persist_proxy_release_atomic_with(
        &slots.proxies.ctl,
        slots.egress_runner.exec.get(),
        store,
        vm_id,
        proxy_id,
        reserve_entry,
        only_if_lost,
    )
    .await
}

async fn persist_proxy_release_atomic_with<S: vm2_slot::exit_control::SlotRecords>(
    ctl_mutex: &tokio::sync::Mutex<vm2_slot::exit_control::ExitController<S>>,
    egress_exec: Option<&Arc<dyn vm2_hostports::egress::VmEgress>>,
    store: &Vm2Store,
    vm_id: &str,
    proxy_id: Option<&str>,
    reserve_entry: Option<Value>,
    only_if_lost: bool,
) -> Result<Value, String> {
    let pid_opt = proxy_id.map(str::trim).filter(|s| !s.is_empty());
    let is_local = pid_opt.is_some_and(vm2_slot::naming::is_local_egress_id);
    let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms());

    // Serialize the entire PG read -> stage -> PG upsert -> in-memory commit -> egress stop under
    // `ctl` lock so concurrent releases/bindings cannot lost-update multi-bound `bound_vm_id`
    // arrays or stop another slot's active egress helper (`P1-2`).
    let mut ctl = ctl_mutex.lock().await;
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

    let combined_bound_count = |pid: &str,
                                pg_map: &HashMap<String, Map<String, Value>>,
                                committed: Option<&HashMap<String, Vec<String>>>,
                                pool: &vm2_slot::exit::ProxyPool|
     -> usize {
        let mut union: HashSet<String> = HashSet::new();
        if let Some(ids) = committed.and_then(|c| c.get(pid)) {
            union.extend(ids.iter().cloned());
        } else if let Some(pg_row) = pg_map.get(pid) {
            union.extend(pg_bound_vm_ids_of(pg_row));
        }
        if let Some(mem_row) = pool.row(pid) {
            union.extend(bound_vm_ids_of(mem_row));
        }
        union.len()
    };

    let (already_ok, remaining_bound_on_pid) = if only_if_lost
        && !bound_anywhere
        && reserved_everywhere
    {
        // P1-2: Check BOTH persisted PG occupancy AND current in-memory occupancy before
        // concluding zero occupancy on the already-released branch!
        let rem = pid_opt
            .map(|pid| combined_bound_count(pid, &pg_by_id, None, &ctl.pool.pool))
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
                if let Err(code) = vm2_afo::mark_retired(&mut mini_pool, pid, &entry_js, &now_iso) {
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
        ctl.pool.pool.rows = next_rows;
        ctl.pool.pool.unbind_vm(vm_id);

        // Compute final occupancy as the union of committed PG bindings AND current in-memory
        // bindings while still holding `ctl` (so a concurrent in-memory binding cannot slip
        // through!).
        let rem = pid_opt
            .map(|pid| {
                combined_bound_count(pid, &pg_by_id, Some(&committed_ids_by_pid), &ctl.pool.pool)
            })
            .unwrap_or(0);
        (false, rem)
    };

    // 3. P1-2: Keep `ctl` held across both occupancy check and helper stop so no concurrent
    // in-memory binding for another slot can race in and have its egress helper killed!
    let mut egress_stopped = false;
    if let Some(pid) = pid_opt
        && !is_local
        && remaining_bound_on_pid == 0
        && let Some(exec) = egress_exec
    {
        if !already_ok || exec.helper_alive(pid).await {
            exec.stop_proxy(pid, Some(&pool_cfg)).await;
            if exec.helper_alive(pid).await {
                drop(ctl);
                return Err(format!(
                    "egress_stop_failed: proxy {pid} egress helper still alive after stop"
                ));
            }
            egress_stopped = true;
        }
    }
    drop(ctl);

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
        let _ = vm2_afo::slot_archive::slot_disk_credential_presence(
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
            "teardownConfirmed": !gone.reclaim_pending,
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
        match self.slots.vm_store.read(vm_id) {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(format!(
                    "slot_file_still_present: vms/{vm_id}.json still exists after trash commit"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "slot_file_unreadable: vms/{vm_id}.json unreadable after trash commit: {e}"
                ));
            }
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
        // P1-5 + P2-2 (N3): Serialize `active.json` clear through the shared pointer lock, emit
        // `active_cleared()` ONLY after confirmed removal on disk, and surface lock/unlink errors.
        let active_path = self.slots.project_root.join("vms").join("active.json");
        let active_str = active_path.to_string_lossy().into_owned();
        if let Err(err) = vm2_slot::vm_file::clear_active_pointer_if_matches(
            &active_str,
            vm_id,
            || crate::cp_wire::panel::active_vm_id(&self.slots.project_root),
            || self.slots.lifecycle.deps.panel.active_cleared(),
        ) {
            tracing::warn!(
                vm_id,
                error = %err,
                "[slot-retire] failed to clear active.json pointer; leaving runtime state unchanged for retry"
            );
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
        let Some(slot) = crate::cp_wire::refresh_record::oauth_slot_ref(
            &self.slots.project_root,
            &vm,
            &self.slots.proxies,
        ) else {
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
    /// Inputs of the read-only inventory collector (`scripts/slot-inventory.mjs`).
    pub inventory: InventorySources,
}

/// What the inventory collector reads beyond the slot plane (`collectSnapshot`).
pub struct InventorySources {
    /// The Gemini host's own `list` (no seat reconcile).
    pub gemini_host: Option<Arc<dyn vm2_gemini_admin::host_api::HostApi>>,
    /// `VM2API_CLUSTER_SOCKET_DIR || <data>/cluster`: one `<node>/docker.sock` per node.
    pub cluster_sockets: PathBuf,
    /// CRAG subscription files: `KIN_DATA_DIR || <project>/src/data`.
    pub crag_data: PathBuf,
    /// `BASE_IMAGES`: base images new slots build from (present on purpose with no container).
    pub base_images: Vec<String>,
    /// `KIN_CODEX_REQUIRE_VM === '1'`.
    pub codex_require_vm: bool,
}

impl InventorySources {
    pub fn from_env(
        env: &vm2_core::EnvMap,
        project_root: &std::path::Path,
        data_dir: &std::path::Path,
        gemini_host: Option<Arc<dyn vm2_gemini_admin::host_api::HostApi>>,
    ) -> Self {
        let get = |k: &str| env.get(k).filter(|v| !v.is_empty()).map(str::to_owned);
        let senv = crate::cp_wire::slots::slot_env(env);
        let mut base_images: Vec<String> = Vec::new();
        for key in vm2_slot::naming::OS_ORDER {
            base_images.push(vm2_slot::naming::image_for_kernel(key, &senv));
            base_images.push(vm2_slot::naming::kvm_image_for_kernel(key, &senv));
        }
        base_images.push(get("KIN_DESKTOP_IMAGE").unwrap_or_else(|| {
            format!(
                "{}/kin-desktop:debian-12",
                vm2_slot::naming::os_registry(&senv)
            )
        }));
        if let Some(blk) = get("KIN_KVM_STORE_BLK_IMAGE") {
            base_images.push(blk);
        }
        Self {
            gemini_host,
            cluster_sockets: get("VM2API_CLUSTER_SOCKET_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| data_dir.join("cluster")),
            crag_data: get("KIN_DATA_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| project_root.join("src").join("data")),
            base_images,
            codex_require_vm: get("KIN_CODEX_REQUIRE_VM").as_deref().map(str::trim) == Some("1"),
        }
    }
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

/// Parse the target slot ID from a PG `settings` value for `active_vm` / `active_vm:*` (`P1-9 / N5`).
fn parse_active_vm_setting_target(raw_val: &str) -> String {
    serde_json::from_str::<Value>(raw_val)
        .ok()
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| {
                    v.get("active_vm")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .or_else(|| v.get("vm_id").and_then(Value::as_str).map(str::to_owned))
        })
        .unwrap_or_else(|| raw_val.trim_matches('"').trim().to_owned())
}

/// Parse archive retirement timestamp from BOTH Rust `retired_at_ms` AND legacy Node ISO
/// `retired_at` (`Node/slot-archive.mjs:93`, `P1-3 / P1-C`), preferring archive creation time
/// over any later resume timestamp so a post-archive replacement dir can never slip inside the window.
fn nonempty_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Extract non-empty B4 container ID & generation identities (`P1-7 / N3`) without letting
/// explicit JSON `null` or blank top-level fields mask valid nested fallbacks, and fail closed
/// when multiple sources specify conflicting identities.
fn extract_verified_b4_identities(
    doc: &Value,
    dr: &serde_json::Map<String, Value>,
) -> Result<(Option<String>, Option<String>), String> {
    let cid_candidates = [
        nonempty_str(dr.get("container_id")),
        nonempty_str(doc.pointer("/vm/runtime/container_id")),
        nonempty_str(doc.pointer("/vm/container_id")),
    ];
    let mut cid: Option<String> = None;
    for cand in cid_candidates.into_iter().flatten() {
        if let Some(ref existing) = cid {
            if existing != cand {
                return Err(format!(
                    "b4_archive_container_id_conflict: {existing} != {cand}"
                ));
            }
        } else {
            cid = Some(cand.to_owned());
        }
    }

    let gen_candidates = [
        nonempty_str(dr.get("slot_generation")),
        nonempty_str(doc.pointer("/vm/slot_generation")),
    ];
    let mut slot_gen: Option<String> = None;
    for cand in gen_candidates.into_iter().flatten() {
        if let Some(ref existing) = slot_gen {
            if existing != cand {
                return Err(format!(
                    "b4_archive_generation_conflict: {existing} != {cand}"
                ));
            }
        } else {
            slot_gen = Some(cand.to_owned());
        }
    }
    if slot_gen.is_none() {
        let created_candidates = [
            nonempty_str(dr.get("slot_created_at")),
            nonempty_str(doc.pointer("/vm/created_at")),
        ];
        for cand in created_candidates.into_iter().flatten() {
            if let Some(ref existing) = slot_gen {
                if existing != cand {
                    return Err(format!(
                        "b4_archive_created_at_conflict: {existing} != {cand}"
                    ));
                }
            } else {
                slot_gen = Some(cand.to_owned());
            }
        }
    }
    Ok((cid, slot_gen))
}

fn parse_archive_retired_at_ms(doc: &Value, dr: &serde_json::Map<String, Value>) -> Option<i64> {
    doc.get("retired_at_ms")
        .and_then(Value::as_i64)
        .or_else(|| doc.get("archived_at_ms").and_then(Value::as_i64))
        .or_else(|| {
            [
                nonempty_str(doc.get("retired_at")),
                nonempty_str(doc.get("archived_at")),
                nonempty_str(doc.get("at")),
                nonempty_str(dr.get("at")),
            ]
            .into_iter()
            .flatten()
            .find_map(vm2_slot::lifecycle::parse_iso_ms)
        })
}

/// Literal namespace validator for PG D3 `active_vm` settings (`P2-2 / N6`):
/// matches ONLY exact `"active_vm"` or literal prefix `"active_vm:"` (never SQL `_` wildcards
/// like `"activeXvm:default"`!).
fn is_active_vm_setting_key(key: &str) -> bool {
    key == "active_vm" || key.starts_with("active_vm:")
}

/// Conditional compare-and-delete for PG-backed D3 `active_vm*` settings (`P1-4 / P1-9 / N5 / P2-2`):
/// validates the literal `active_vm` / `active_vm:` namespace first, locks the setting row
/// `FOR UPDATE`, compares the live row against the **exact scanned raw value**
/// (`expected_raw_value`) AND target (`expected_vm_id`), executes
/// `DELETE FROM settings WHERE key = $1 AND value = $2` using `expected_raw_value`, checks affected
/// count == 1, commits, and invalidates `entity:setting:<key>` AFTER commit!
async fn d3_delete_pg_setting_if_matches(
    store: &Vm2Store,
    setting_key: &str,
    expected_vm_id: &str,
    expected_raw_value: &str,
) -> Result<bool, String> {
    if !is_active_vm_setting_key(setting_key) {
        return Err(format!("d3_invalid_setting_namespace: {setting_key}"));
    }
    let mut conn = store
        .db()
        .write()
        .await
        .map_err(|e| format!("d3_pg_connect_failed: {e}"))?;
    let tx = conn
        .transaction()
        .await
        .map_err(|e| format!("d3_pg_tx_failed: {e}"))?;
    let row = tx
        .query_opt(
            "SELECT value FROM settings WHERE key = $1 FOR UPDATE",
            &[&setting_key],
        )
        .await
        .map_err(|e| format!("d3_setting_lock_failed: {e}"))?;
    let Some(row) = row else {
        let _ = tx.rollback().await;
        return Ok(false);
    };
    let raw_val: String = row.get("value");
    if raw_val != expected_raw_value || parse_active_vm_setting_target(&raw_val) != expected_vm_id {
        let _ = tx.rollback().await;
        return Ok(false);
    }
    let affected = tx
        .execute(
            "DELETE FROM settings WHERE key = $1 AND value = $2",
            &[&setting_key, &expected_raw_value],
        )
        .await
        .map_err(|e| format!("d3_setting_delete_failed: {e}"))?;
    if affected != 1 {
        let _ = tx.rollback().await;
        return Ok(false);
    }
    tx.commit()
        .await
        .map_err(|e| format!("d3_setting_commit_failed: {e}"))?;
    let cache_key = format!("{}{setting_key}", vm2_store::cache::SETTING_PREFIX);
    store.cache().invalidate(vm2_store::cache::Invalidation {
        keys: vec![cache_key.clone()],
        prefixes: vec![cache_key],
    });
    Ok(true)
}

/// Single shared parser for `vms/active.json` used by BOTH D3 scan (`read_active_vm_file_snapshot`)
/// AND D3 locked repair (`d3_remove_active_vm_file_if_matches`) (`P2-3 / N3`), supporting both
/// canonical `active_vm` and legacy `vm_id` alias identically!
fn parse_active_vm_file_id(raw: &str) -> Option<String> {
    let doc: Value = serde_json::from_str(raw).ok()?;
    doc.get("active_vm")
        .or_else(|| doc.get("vm_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Read `vms/active.json` in ONE single atomic file read (`P2-1` + `P2-3`), returning
/// `(active_vm_id, raw)` only when the read succeeds and parses a non-empty slot ID.
#[cfg(test)]
fn read_active_vm_file_snapshot(project_root: &std::path::Path) -> Option<(String, String)> {
    let raw = std::fs::read_to_string(project_root.join("vms").join("active.json")).ok()?;
    let id = parse_active_vm_file_id(&raw)?;
    Some((id, raw))
}

/// Atomically re-compare and remove file-backed `vms/active.json` for D3 repair (`P1-4` + `P1-5` + `P2-1` + `P2-3`):
/// holds the shared `active.json` pointer lock (`vm2_slot::vm_file::with_active_pointer_lock`)
/// shared with ALL `active.json` writers/clearers (`create`, `remove`, `retire`, `activate`,
/// `deactivate`), and INSIDE that lock rechecks:
/// 1. slot absence (`slot_exists()` must be `Ok(false)` — rejects same-ID recreation!),
/// 2. exact scanned pointer raw content (`expected_raw_value` is REQUIRED — never skips version
///    comparison!), AND
/// 3. parsed ID via the SAME [`parse_active_vm_file_id`] parser == `Some(expected_vm_id)`,
///
/// propagating any non-`NotFound` unlink error and invoking `on_cleared` while holding the lock!
fn d3_remove_active_vm_file_if_matches(
    project_root: &std::path::Path,
    expected_vm_id: &str,
    expected_raw_value: &str,
    slot_exists: impl FnOnce() -> Result<bool, String>,
    on_cleared: impl FnOnce(),
) -> Result<bool, String> {
    if expected_raw_value.is_empty() {
        return Err("d3_missing_raw_value_for_active_file".to_owned());
    }
    let active_path = project_root.join("vms").join("active.json");
    let active_str = active_path.to_string_lossy().into_owned();
    vm2_slot::vm_file::with_active_pointer_lock(&active_str, |locked_path| {
        if slot_exists()? {
            return Ok(false);
        }
        let live_raw = match std::fs::read_to_string(locked_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(format!(
                    "d3_active_file_read_failed: {}: {e}",
                    locked_path.display()
                ));
            }
        };
        if live_raw != expected_raw_value {
            return Ok(false);
        }
        if parse_active_vm_file_id(&live_raw).as_deref() != Some(expected_vm_id) {
            return Ok(false);
        }
        match std::fs::remove_file(locked_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => {
                return Err(format!(
                    "d3_active_file_remove_failed: {}: {e}",
                    locked_path.display()
                ));
            }
        }
        on_cleared();
        Ok(true)
    })?
}

#[async_trait]
impl SlotReconcileRuntime for GatewaySlotReconcileRuntime {
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
        let report = self.inventory_report(now_ms()).await?;
        let total = report["totals"]["vms"].as_u64().unwrap_or(0) as usize;
        let items = report["items"].as_array().cloned().unwrap_or_default();
        Ok((total, items))
    }

    async fn collect_inventory(&self, now_ms: i64) -> Result<Value, String> {
        self.inventory_report(now_ms).await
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
                if exec.helper_alive(pid).await {
                    return Err(format!("egress_stop_failed: proxy {pid} still alive"));
                }
                Ok(json!({ "fixed": true, "check": "A2", "proxy_id": pid }))
            }
            "A2_full" => {
                let name = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing residue id".to_owned())?;
                let kind = item
                    .get("kind")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing residue kind".to_owned())?;
                // Rebuild complete live set from verified disk VMs + PG proxies before cleaning.
                let vms_dir = self.slots.vm_store.vms_dir();
                let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&vms_dir);
                if !skipped.is_empty() {
                    return Err(format!(
                        "live_set_incomplete: {} unreadable slot file(s)",
                        skipped.len()
                    ));
                }
                let repo = ProxiesRepo::new(self.store.clone());
                let pg_proxies = repo
                    .load_all()
                    .await
                    .map_err(|e| format!("live_set_incomplete: proxy PG read failed: {e}"))?;
                let live = vm2_slot::egress::residue::LiveSet {
                    proxy_ids: pg_proxies
                        .into_iter()
                        .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
                        .collect(),
                    vm_ids: records.into_iter().map(|(id, _)| id).collect(),
                    complete: true,
                    reason: String::new(),
                };
                // P1-2 (P1-B): NEVER fall back to `scan_run_dirs(..., &[], &live)` when unwired!
                let Some(exec) = self.slots.egress_runner.exec.get() else {
                    return Err("egress_runner_unwired".to_owned());
                };
                let cleaned = exec.clean_egress_residue_item(&live, kind, name).await?;
                Ok(json!({
                    "fixed": cleaned,
                    "check": "A2_full",
                    "kind": kind,
                    "id": name,
                }))
            }
            "B4" => {
                let slot_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing B4 slot id".to_owned())?
                    .to_owned();
                let node_id = item
                    .get("node_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing B4 node_id".to_owned())?
                    .to_owned();
                let archive_dir = item
                    .get("archive_dir")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing B4 archive_dir".to_owned())?
                    .to_owned();
                // P1-C: Execute B4 revalidation + remote destroy + marker clear INSIDE the shared
                // slot executor so a live/reused slot ID can NEVER be destroyed!
                let slots = Arc::clone(&self.slots);
                let store = self.store.clone();
                let slot_id_clone = slot_id.clone();
                self.slots
                    .lifecycle
                    .run_exclusive_op(&slot_id, move || async move {
                        let slot_id = slot_id_clone;
                        match slots.vm_store.read(&slot_id) {
                            Ok(Some(_)) => {
                                return Ok(json!({
                                    "fixed": false,
                                    "skipped": "slot_id_reused_live",
                                    "id": slot_id,
                                }));
                            }
                            Ok(None) => {}
                            Err(e) => {
                                return Err(format!(
                                    "slot_record_unreadable: refusing B4 destroy for {slot_id}: {e}"
                                ));
                            }
                        }
                        let vms_repo = VmsRepo::new(store.clone());
                        if vms_repo
                            .get(&slot_id)
                            .await
                            .map_err(|e| format!("b4_pg_guard_read_failed: {e}"))?
                            .is_some()
                        {
                            return Ok(json!({
                                "fixed": false,
                                "skipped": "slot_id_reused_in_pg",
                                "id": slot_id,
                            }));
                        }
                        let rec_path = std::path::Path::new(&archive_dir).join("record.json");
                        let raw = std::fs::read_to_string(&rec_path).map_err(|e| {
                            format!("b4_archive_unreadable: {}: {e}", rec_path.display())
                        })?;
                        let doc: Value = serde_json::from_str(&raw).map_err(|e| {
                            format!("b4_archive_malformed: {}: {e}", rec_path.display())
                        })?;
                        let dr = doc
                            .pointer("/retire/deferred_remote")
                            .or_else(|| doc.get("deferred_remote"))
                            .and_then(Value::as_object)
                            .ok_or_else(|| "b4_archive_missing_deferred_remote".to_owned())?;
                        if dr
                            .get("cleared_at")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            return Ok(json!({
                                "fixed": false,
                                "skipped": "already_cleared",
                                "id": slot_id,
                            }));
                        }
                        if dr.get("node_id").and_then(Value::as_str) != Some(node_id.as_str()) {
                            return Err("b4_archive_node_mismatch".to_owned());
                        }
                        let (expected_container_id, expected_generation) =
                            extract_verified_b4_identities(&doc, dr)?;
                        let persisted_pending_network = match dr.get("pending_network") {
                            Some(v) => vm2_cluster::remote_slot::PendingRemoteNetwork::from_json(v)
                                .map_err(|e| format!("{}: {}", e.code, e.message))?,
                            None => None,
                        };
                        // P1-3 (P1-C): Parse BOTH `retired_at_ms` AND legacy Node ISO `retired_at`
                        // (plus `deferred_remote.at` fallback) so legacy archives are verifiable!
                        let archived_at_ms = parse_archive_retired_at_ms(&doc, dr);
                        let dr_snapshot = Value::Object(dr.clone());
                        let arch_dir_for_cb = std::path::PathBuf::from(&archive_dir);
                        let res = vm2_cluster::remote_slot::destroy_deferred_remote_slot(
                            &slots.cluster,
                            &slot_id,
                            &node_id,
                            vm2_cluster::remote_slot::DeferredRemoteSpec {
                                expected_container_id: expected_container_id.as_deref(),
                                expected_generation: expected_generation.as_deref(),
                                archived_at_ms,
                                persisted_pending_network,
                            },
                            move |net| {
                                let mut updated = dr_snapshot.clone();
                                if let Some(obj) = updated.as_object_mut() {
                                    obj.insert("pending_network".into(), net.to_json());
                                }
                                vm2_afo::slot_archive::update_slot_archive_record(
                                    &arch_dir_for_cb,
                                    None,
                                    Some(&updated),
                                )
                            },
                        )
                        .await;
                        if res.get("ok").and_then(Value::as_bool) == Some(true) {
                            // P1-3 (P1-C): Strictly require `Ok(true)` from marker clear (never
                            // treat `Ok(false)` as cleared!).
                            let cleared = vm2_afo::slot_archive::mark_deferred_remote_cleared(
                                std::path::Path::new(&archive_dir),
                                now_ms(),
                            )
                            .map_err(|e| format!("b4_marker_clear_failed: {e}"))?;
                            if !cleared {
                                return Err(
                                    "b4_marker_clear_noop: archive record had no deferred_remote marker"
                                        .to_owned(),
                                );
                            }
                            Ok(json!({
                                "fixed": true,
                                "check": "B4",
                                "id": slot_id,
                                "node_id": node_id,
                                "action": res.get("action").cloned().unwrap_or(Value::Null),
                            }))
                        } else {
                            let code = res
                                .pointer("/error/code")
                                .or_else(|| res.get("code"))
                                .and_then(Value::as_str)
                                .unwrap_or("remote_destroy_failed");
                            let lower = code.to_ascii_lowercase();
                            if lower.contains("remote_slot_reused")
                                || lower.contains("remote_slot_created_after_archive")
                                || lower.contains("remote_slot_identity_unverifiable")
                                || lower.contains("remote_dir_identity_unverifiable")
                                || lower.contains("remote_dir_modified_after_archive")
                                || lower.contains("remote_dir_marker_missing")
                                || lower.contains("remote_dir_marker_unreadable")
                                || lower.contains("remote_dir_marker_mismatch")
                                || lower.contains("remote_dir_cleanup_locked")
                                || lower.contains("remote_dir_lock_unavailable")
                                || lower.contains("remote_docker_inspect_failed")
                            {
                                Ok(json!({
                                    "fixed": false,
                                    "skipped": code,
                                    "id": slot_id,
                                }))
                            } else if lower.contains("node_unreachable")
                                || lower.contains("unreachable")
                                || lower.contains("offline")
                            {
                                Ok(json!({
                                    "fixed": false,
                                    "skipped": "node_unreachable",
                                    "id": slot_id,
                                }))
                            } else {
                                let msg = res
                                    .pointer("/error/message")
                                    .or_else(|| res.get("error"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(code);
                                Err(format!("b4_remote_destroy_failed: {code}: {msg}"))
                            }
                        }
                    })
                    .await
                    .map_err(|e| format!("b4_slot_executor_failed: {e}"))?
            }
            "C2" => {
                let vm_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing C2 vm_id".to_owned())?;
                match self.slots.vm_store.read(vm_id) {
                    Ok(Some(_)) => return Ok(json!({ "fixed": false, "skipped": "slot_present" })),
                    Ok(None) => {}
                    Err(e) => {
                        return Err(format!(
                            "slot_record_unreadable: refusing C2 forget for {vm_id}: {e}"
                        ));
                    }
                }
                let forgotten = self.slots.lifecycle.deps.watchdog.forget(vm_id);
                Ok(json!({ "fixed": forgotten, "check": "C2", "id": vm_id }))
            }
            "D1" => {
                let vm_id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "missing D1 vm_id".to_owned())?;
                let table = item.get("table").and_then(Value::as_str).unwrap_or("");
                if vm_id.starts_with("gemini-") || vm_id.starts_with("gemini:") {
                    return Err("d1_refused_gemini".to_owned());
                }
                if !vm2_afo::slot_reconciler::D1_FIX_TABLES.contains(&table) {
                    return Err(format!("d1_table_not_fixable: {table}"));
                }
                match self.slots.vm_store.read(vm_id) {
                    Ok(Some(_)) => return Ok(json!({ "fixed": false, "skipped": "slot_present" })),
                    Ok(None) => {}
                    Err(e) => {
                        return Err(format!(
                            "slot_record_unreadable: refusing D1 row delete for {vm_id}: {e}"
                        ));
                    }
                }
                let vms_repo = VmsRepo::new(self.store.clone());
                // Strictly refuse if an E1 `vms` row exists!
                if vms_repo
                    .get(vm_id)
                    .await
                    .map_err(|e| format!("d1_e1_guard_read_failed: {e}"))?
                    .is_some()
                {
                    return Ok(json!({ "fixed": false, "skipped": "e1_vm_row_present" }));
                }
                let committed = vms_repo
                    .remove_orphan_child_rows(vm_id)
                    .await
                    .map_err(|e| format!("d1_row_delete_failed: {e}"))?;
                let removed_count = *committed.value();
                committed.publish(self.store.cache().as_ref());
                if removed_count > 0 {
                    self.slots
                        .lifecycle
                        .deps
                        .scheduler
                        .mark_slot_inactive(vm_id, "anthropic");
                }
                Ok(json!({
                    "fixed": removed_count > 0,
                    "check": "D1",
                    "id": vm_id,
                    "table": table,
                    "removed_rows": removed_count,
                }))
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
                let source = item.get("source").and_then(Value::as_str);
                let setting_key_opt = item
                    .get("setting_key")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let is_pg_setting = source == Some("pg_setting")
                    || kind == "active_vm_setting"
                    || setting_key_opt.is_some();
                if is_pg_setting {
                    let setting_key = setting_key_opt.unwrap_or(if kind == "active_vm:setting" {
                        "active_vm"
                    } else {
                        kind
                    });
                    let expected_raw_value = item
                        .get("raw_value")
                        .and_then(Value::as_str)
                        .ok_or_else(|| format!("d3_missing_raw_value for setting {setting_key}"))?;
                    // P1-4 (P1-9 / N5): Conditional compare-and-delete inside PG tx (`FOR UPDATE`
                    // comparing exact scanned `raw_value` + `DELETE ... WHERE key = $1 AND value = $2`,
                    // checking affected rows, and invalidating settings cache AFTER commit!).
                    let deleted = d3_delete_pg_setting_if_matches(
                        &self.store,
                        setting_key,
                        vm_id,
                        expected_raw_value,
                    )
                    .await?;
                    if !deleted {
                        return Ok(json!({
                            "fixed": false,
                            "skipped": "active_vm_moved",
                            "setting_key": setting_key,
                            "id": vm_id,
                        }));
                    }
                    return Ok(json!({
                        "fixed": true,
                        "check": "D3",
                        "source": "pg_setting",
                        "kind": kind,
                        "setting_key": setting_key,
                        "id": vm_id,
                    }));
                }
                if source == Some("file")
                    || kind == "active_vm_file"
                    || kind == "active_vm:file"
                    || kind == "active_vm:default"
                {
                    // P2-1: Require the exact scanned `raw_value` for file-backed D3 repair
                    // (never skip pointer version comparison!).
                    let expected_raw = item
                        .get("raw_value")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "d3_missing_raw_value_for_active_file".to_owned())?;
                    let removed = d3_remove_active_vm_file_if_matches(
                        &self.slots.project_root,
                        vm_id,
                        expected_raw,
                        || match self.slots.vm_store.read(vm_id) {
                            Ok(Some(_)) => Ok(true),
                            Ok(None) => Ok(false),
                            Err(e) => Err(format!(
                                "slot_record_unreadable: refusing D3 clear for {vm_id}: {e}"
                            )),
                        },
                        || self.slots.lifecycle.deps.panel.active_cleared(),
                    )?;
                    if !removed {
                        return Ok(json!({ "fixed": false, "skipped": "active_vm_moved" }));
                    }
                    return Ok(json!({
                        "fixed": true,
                        "check": "D3",
                        "source": "file",
                        "kind": kind,
                        "id": vm_id,
                    }));
                }
                Err(format!("unsupported_d3_kind: {kind}"))
            }
            "H1" => {
                let root = slot_archive_root(&self.data_dir);
                let rep = vm2_afo::slot_archive::prune_slot_archives_checked(
                    &root,
                    now_ms(),
                    DEFAULT_ARCHIVE_MAX_AGE_DAYS,
                    DEFAULT_ARCHIVE_MAX_BYTES,
                );
                let fixed = rep.removed > 0;
                Ok(json!({
                    "fixed": fixed,
                    "skipped": !fixed,
                    "check": "H1",
                    "pruned": [rep.removed, rep.freed],
                    "skipped_pending": rep.skipped_pending,
                    "unlink_errors": rep.unlink_errors,
                    "skipped_errors": rep.skipped_errors,
                }))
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
#[allow(clippy::too_many_arguments)]
pub fn build_slot_lifecycle_bundle(
    slots: Arc<SlotPlane>,
    host: Arc<HostPlane>,
    p6r: Arc<P6Runtime>,
    store: Vm2Store,
    engine: Arc<SchedulerEngine>,
    role: Arc<vm2_core::role::RoleCell>,
    data_dir: PathBuf,
    inventory: InventorySources,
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
        inventory,
    });
    let reconciler = Arc::new(
        SlotReconciler::new(
            settings_store,
            Arc::clone(&judge),
            reconcile_rt,
            Arc::new(now_ms),
        )
        .with_data_dir(data_dir.clone())
        .with_leader_check(Arc::new(move || role.is_leader())),
    );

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
                let rep = vm2_afo::slot_archive::prune_slot_archives_checked(
                    &root,
                    now_ms(),
                    DEFAULT_ARCHIVE_MAX_AGE_DAYS,
                    DEFAULT_ARCHIVE_MAX_BYTES,
                );
                if !rep.skipped_errors.is_empty() {
                    tracing::warn!(
                        skipped_errors = ?rep.skipped_errors,
                        "[slot-retire-sweep] kept unreadable/corrupt archive(s) fail-closed during retention pruning"
                    );
                }
                Ok(JobOutcome::Done)
            }
        }),
    );
}

// ---------------------------------------------------------------------------------------------
// Read-only slot inventory collector (`scripts/slot-inventory.mjs` `collectSnapshot`).

/// `TABLES`: one read per table, each behind its own savepoint (verbatim Node SQL).
const INVENTORY_NOW_MS: &str = "(extract(epoch FROM now()) * 1000)::bigint";
fn inventory_tables() -> Vec<(&'static str, String)> {
    vec![
        ("vms", "SELECT id, status, email FROM vms".into()),
        ("vm_pools", "SELECT id, name, enabled FROM vm_pools".into()),
        ("vm_pool_members", "SELECT pool_id, vm_id FROM vm_pool_members".into()),
        ("scheduler_pools", "SELECT id, name, enabled FROM scheduler_pools".into()),
        (
            "scheduler_pool_members",
            "SELECT pool_id, node_type, node_id FROM scheduler_pool_members".into(),
        ),
        (
            "scheduler_node_penalties",
            "SELECT node_type, node_id FROM scheduler_node_penalties".into(),
        ),
        (
            "scheduler_sticky_bindings",
            format!(
                "SELECT node_type, node_id FROM scheduler_sticky_bindings WHERE expires_at_ms > {INVENTORY_NOW_MS}"
            ),
        ),
        (
            "sticky_sessions",
            format!(
                "SELECT vm_id FROM sticky_sessions WHERE expires_at IS NULL OR expires_at > {INVENTORY_NOW_MS}"
            ),
        ),
        ("accounts", "SELECT id, vm_id, last_used_at FROM accounts".into()),
        ("account_runtime", "SELECT account_id, vm_id FROM account_runtime".into()),
        (
            "slot_identities",
            "SELECT slot_id, raw_id, provider, slot_code, active FROM slot_identities".into(),
        ),
        ("api_key_pool_bindings", "SELECT pool_id FROM api_key_pool_bindings".into()),
        (
            "proxies",
            "SELECT id, bound_vm_id, enabled, status, owner_user_id, geo_ip, label, deleted_at, to_jsonb(p)->'retired_for' AS retired_for FROM proxies p".into(),
        ),
    ]
}
/// Node's settings read plus the scoped `active_vm:<scope>` pointers (literal prefix, never a
/// `LIKE` pattern whose `_` would match any character).
const INVENTORY_SETTINGS_SQL: &str = "SELECT key, value FROM settings WHERE key IN ('afo_supplier_tags','gemini_slot_prefs','active_vm') OR key LIKE 'vm_test_schedule:%' OR starts_with(key, 'active_vm:')";

/// Whole read-only collection (files, PG, CRAG, hosts, residue, Gemini, archive): well under the
/// 180 s `slot-reconciler` job deadline, which aborts the task, so a slow source leaves time to
/// publish a report and run the fixes. Each phase below has its own bound and degrades to a
/// "not read" source on timeout, so this outer bound is only a backstop.
const INVENTORY_COLLECT_BUDGET: Duration = Duration::from_secs(120);
/// Slot record files.
const INVENTORY_FILES_READ: Duration = Duration::from_secs(15);
/// The read-only PG transaction (connection acquire included).
const INVENTORY_DB_READ: Duration = Duration::from_secs(30);
/// Hosts, egress residue, Gemini and CRAG are read concurrently, each within its own bound;
/// this is the longest of them.
const INVENTORY_HOSTS_BUDGET: Duration = Duration::from_secs(50);
/// The egress residue scan (Docker networks / containers, host bridges and chains).
const INVENTORY_RESIDUE_SCAN: Duration = Duration::from_secs(50);
/// The Gemini host's `list`.
const INVENTORY_GEMINI_LIST: Duration = Duration::from_secs(30);
/// The CRAG subscription files.
const INVENTORY_CRAG_READ: Duration = Duration::from_secs(10);
const _: () = assert!(
    INVENTORY_FILES_READ.as_secs()
        + INVENTORY_DB_READ.as_secs()
        + INVENTORY_HOSTS_BUDGET.as_secs()
        + 15
        <= INVENTORY_COLLECT_BUDGET.as_secs()
        && INVENTORY_RESIDUE_SCAN.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_GEMINI_LIST.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_CRAG_READ.as_secs() <= INVENTORY_HOSTS_BUDGET.as_secs()
        && INVENTORY_COLLECT_BUDGET.as_secs() + 30 <= 180
);
/// One Docker GET of one host.
const INVENTORY_HOST_READ: Duration = Duration::from_secs(25);
/// Hosts listed at once.
const INVENTORY_HOST_PARALLELISM: usize = 4;

/// `readDb`: one READ ONLY transaction with short lock/statement timeouts; each read behind a
/// savepoint, so a failed table comes back `null` (listed in `errors`) and the rest go on.
async fn inventory_read_db(store: &Vm2Store) -> Result<Value, String> {
    let mut conn = store.db().heavy().await.map_err(|e| e.to_string())?;
    let tx = conn
        .build_transaction()
        .read_only(true)
        .start()
        .await
        .map_err(|e| e.to_string())?;
    tx.batch_execute("SET LOCAL lock_timeout = '2s'; SET LOCAL statement_timeout = '30s'")
        .await
        .map_err(|e| e.to_string())?;
    let mut out = Map::new();
    let mut errors = Map::new();
    let mut reads: Vec<(&str, String)> = inventory_tables();
    reads.push(("settings", INVENTORY_SETTINGS_SQL.to_owned()));
    for (name, sql) in reads {
        tx.batch_execute("SAVEPOINT inv")
            .await
            .map_err(|e| e.to_string())?;
        let wrapped = format!("SELECT coalesce(json_agg(t), '[]'::json) AS rows FROM ({sql}) t");
        let rows = match tx.query_one(wrapped.as_str(), &[]).await {
            Ok(row) => {
                tx.batch_execute("RELEASE SAVEPOINT inv")
                    .await
                    .map_err(|e| e.to_string())?;
                Some(row.get::<_, Value>("rows"))
            }
            Err(e) => {
                let _ = tx.batch_execute("ROLLBACK TO SAVEPOINT inv").await;
                errors.insert(name.to_owned(), json!(e.to_string()));
                None
            }
        };
        if name == "settings" {
            let settings = rows.map(|r| {
                Value::Object(
                    r.as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|row| {
                            Some((
                                row.get("key")?.as_str()?.to_owned(),
                                row.get("value").cloned().unwrap_or(Value::Null),
                            ))
                        })
                        .collect(),
                )
            });
            out.insert("settings".into(), settings.unwrap_or(Value::Null));
        } else {
            out.insert(name.to_owned(), rows.unwrap_or(Value::Null));
        }
    }
    let _ = tx.rollback().await;
    out.insert("errors".into(), Value::Object(errors));
    Ok(Value::Object(out))
}

/// `parseJson(v, fallback)`: objects as they are, JSON text parsed, anything else the fallback.
fn inventory_parse_json(v: Option<&Value>, fallback: Value) -> Value {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::String(t)) => serde_json::from_str(t).unwrap_or(fallback),
        Some(other) => other.clone(),
    }
}

/// `readSlotFiles(root)`: slot records, slot dirs, chat files, the `active.json` pointer.
///
/// Records go through the same strict [`vm2_slot::vm_file::scan_vm_records`] as every other slot
/// reader: an unreadable or non-object file, one without an id, or one whose id differs from its
/// name is an `errors` entry (never a slot, never silently dropped), and so is any directory entry
/// that cannot be enumerated. A non-empty `errors` makes the scan unsafe for fixes.
fn inventory_read_slot_files(root: &std::path::Path) -> Value {
    let dir = root.join("vms");
    let entries = match std::fs::read_dir(&dir) {
        Ok(rd) => rd,
        Err(e) => {
            return json!({
                "vms": null, "vmDirs": null, "chatFiles": [], "active": null,
                "errors": [format!("cannot read {}: {e}", dir.display())],
            });
        }
    };
    let mut errors = Vec::new();
    let mut vm_dirs = Vec::new();
    let mut chat_files = Vec::new();
    let mut record_names: HashSet<String> = HashSet::new();
    for e in entries {
        let e = match e {
            Ok(e) => e,
            Err(err) => {
                errors.push(json!(format!("{}: {err}", dir.display())));
                continue;
            }
        };
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        if vm2_slot::vm_file::is_vm_record_file(&name) {
            record_names.insert(name.clone());
        }
        let ft = match e.file_type() {
            Ok(ft) => ft,
            Err(err) => {
                errors.push(json!(format!("{name}: {err}")));
                continue;
            }
        };
        if ft.is_dir()
            && !name.starts_with('.')
            && !vm2_slot::vm_file::is_reserved_vm_id(&name)
            && name != "run"
        {
            vm_dirs.push(json!(name));
        } else if ft.is_file()
            && let Some(id) = name.strip_suffix("-chat.json")
        {
            chat_files.push(json!(id));
        }
    }
    let (records, skipped) = vm2_slot::vm_file::scan_vm_records(&dir.to_string_lossy());
    let vms: Vec<Value> = records
        .into_iter()
        .map(|(_, o)| to_serde(&JsValue::Object(o)))
        .collect();
    // `scan_vm_records` enumerates the directory again: a record this listing saw that the scan
    // neither returned nor skipped (an entry error there) is an error, never a missing slot.
    for v in &vms {
        if let Some(id) = v.get("id").and_then(Value::as_str) {
            record_names.remove(&format!("{id}.json"));
        }
    }
    for sk in &skipped {
        use vm2_slot::vm_file::SkippedRecord;
        match sk {
            SkippedRecord::DirectoryRead => continue,
            SkippedRecord::Unreadable(f) | SkippedRecord::NoId(f) => record_names.remove(f),
            SkippedRecord::IdMismatch { file, .. } => record_names.remove(file),
        };
    }
    let mut unlisted: Vec<String> = record_names.into_iter().collect();
    unlisted.sort();
    for name in unlisted {
        errors.push(json!(format!("{name}: not read by the record scan")));
    }
    for sk in skipped {
        use vm2_slot::vm_file::SkippedRecord;
        errors.push(json!(match sk {
            SkippedRecord::DirectoryRead => "incomplete VM directory scan".to_owned(),
            SkippedRecord::Unreadable(f) => format!("{f}: unreadable or not a JSON object"),
            SkippedRecord::NoId(f) => format!("{f}: no id"),
            SkippedRecord::IdMismatch { file, id } => {
                format!("{file}: id {id:?} differs from the file name")
            }
        }));
    }
    let active_raw = std::fs::read_to_string(dir.join("active.json")).ok();
    // The same parser as the D3 repair (`active_vm` or the legacy `vm_id` alias).
    let active = active_raw
        .as_deref()
        .and_then(parse_active_vm_file_id)
        .map_or(Value::Null, Value::String);
    json!({
        "vms": vms, "vmDirs": vm_dirs, "chatFiles": chat_files, "active": active,
        "active_raw": active_raw, "errors": errors,
    })
}

/// The slot target of an `active_vm` / `active_vm:<scope>` setting value as the D3 repair reads
/// it ([`parse_active_vm_setting_target`]: JSON string, `{active_vm}` / `{vm_id}` object, or the
/// raw text), or `None` when the value names no slot (`null`, numbers, objects without an id).
fn active_vm_setting_pointer(raw: &str) -> Option<String> {
    if let Ok(v) = serde_json::from_str::<Value>(raw) {
        let names_slot = match &v {
            Value::String(_) | Value::Number(_) => true,
            Value::Object(o) => {
                o.get("active_vm").is_some_and(Value::is_string)
                    || o.get("vm_id").is_some_and(Value::is_string)
            }
            _ => false,
        };
        if !names_slot {
            return None;
        }
    }
    Some(parse_active_vm_setting_target(raw)).filter(|t| !t.trim().is_empty())
}

/// `snap.activeVm`: the `active.json` pointer and the global `active_vm` setting, each parsed
/// by the helper the D3 repair uses, so a raw (non-JSON) id or an object setting is judged by
/// its slot id, never dropped or stringified.
fn inventory_active_vm(files: &Value, settings: Option<&Value>) -> Value {
    let mut out = Map::new();
    out.insert("file".into(), files["active"].clone());
    if let Some(st) = settings {
        let target = st
            .get("active_vm")
            .and_then(Value::as_str)
            .and_then(active_vm_setting_pointer);
        out.insert("settings".into(), target.map_or(Value::Null, Value::String));
    }
    Value::Object(out)
}

/// D3 for the scoped `active_vm:<scope>` settings (the global key is `buildInventory`'s
/// `active_vm:settings`): one item per pointer to a slot that has no record, carrying the exact
/// key and raw value the compare-and-delete repair needs. `None` slot list: not judged.
fn scoped_active_vm_items(settings: &Value, vms: Option<&Vec<Value>>) -> Vec<Value> {
    let (Some(st), Some(vms)) = (settings.as_object(), vms) else {
        return Vec::new();
    };
    let live: HashSet<&str> = vms
        .iter()
        .filter_map(|v| v.get("id").and_then(Value::as_str))
        .collect();
    let mut out = Vec::new();
    for (key, raw) in st {
        if key == "active_vm" || !is_active_vm_setting_key(key) {
            continue;
        }
        let Some(raw) = raw.as_str() else { continue };
        let Some(target) = active_vm_setting_pointer(raw) else {
            continue;
        };
        if live.contains(target.as_str())
            || target.starts_with("gemini-")
            || target.starts_with("gemini:")
        {
            continue;
        }
        out.push(json!({
            "check": "D3",
            "id": target,
            "kind": "active_vm_setting",
            "source": "pg_setting",
            "setting_key": key,
            "raw_value": raw,
        }));
    }
    out
}

/// `snap.egressResidue`: the residue scan against the complete live set, within `limit`. A
/// partial slot list is not scanned (`unavailable: [slot_files]`), and a scan that does not
/// finish in time is `unavailable: [timed_out]` (partial A2_full coverage, no items).
async fn residue_phase<F, Fut>(files: &Value, proxies: &[Value], scan: F, limit: Duration) -> Value
where
    F: FnOnce(vm2_slot::egress::residue::LiveSet) -> Fut,
    Fut: std::future::Future<Output = vm2_slot::egress::residue::Scan>,
{
    let live = match egress_live_set(files, proxies) {
        Ok(live) => live,
        // A partial slot list would make every exit of an unread slot look orphaned.
        Err(source) => return json!({ "items": [], "unavailable": [source] }),
    };
    match tokio::time::timeout(limit, scan(live)).await {
        Ok(scan) => {
            let items: Vec<Value> = vm2_slot::egress::residue::residue_items(&scan, true)
                .into_iter()
                .map(|it| json!({ "kind": it.kind, "name": it.name, "reason": it.reason }))
                .collect();
            json!({ "items": items, "unavailable": scan.unavailable })
        }
        Err(_) => json!({ "items": [], "unavailable": ["timed_out"] }),
    }
}

/// The egress residue live set: complete only when every slot record was read. `Err` names the
/// source that was not (the scan is then reported unavailable rather than run on a partial set,
/// where every exit of an unread slot would look orphaned).
fn egress_live_set(
    files: &Value,
    proxies: &[Value],
) -> Result<vm2_slot::egress::residue::LiveSet, &'static str> {
    let files_ok = files["errors"].as_array().is_none_or(Vec::is_empty);
    let Some(vms) = files["vms"].as_array().filter(|_| files_ok) else {
        return Err("slot_files");
    };
    Ok(vm2_slot::egress::residue::LiveSet {
        proxy_ids: proxies
            .iter()
            .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        vm_ids: vms
            .iter()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect(),
        complete: true,
        reason: String::new(),
    })
}

/// `readCragScope(base, scope)`: only vm ids and flags are kept, never permits or keys.
fn inventory_read_crag_scope(base: &std::path::Path, scope: &str) -> Value {
    if !base.exists() {
        return Value::Null;
    }
    let read = |p: std::path::PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
    };
    let private = base.join("private");
    let roster = read(private.join("roster.json")).filter(|v| !v.is_null());
    let deferred_file = if scope == "gemini" {
        "deferred-releases.json"
    } else {
        "deleted-slots.json"
    };
    let deferred_raw = read(private.join(deferred_file));
    let deferred: Vec<Value> = match &deferred_raw {
        Some(Value::Array(a)) => a.clone(),
        Some(v) => v
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        None => Vec::new(),
    };
    let or_null = |v: Option<&Value>| {
        v.filter(|x| {
            !matches!(x, Value::Null | Value::Bool(false)) && x != &&json!("") && x != &&json!(0)
        })
        .cloned()
        .unwrap_or(Value::Null)
    };
    let nullish = |v: Option<&Value>| v.cloned().unwrap_or(Value::Null);
    json!({
        "roster_intent": roster.map(|r| json!({
            "vm_id": or_null(r.get("vm_id")),
            "action": or_null(r.get("action")),
            "proven": nullish(r.get("proven")),
            "reclaim": nullish(r.get("reclaim")),
        })),
        "redeem_intent": private.join("redeem.json").exists(),
        "sync_pending": base.join("public").join("sync-pending").exists(),
        "deferred_releases": deferred.iter().map(|d| json!({
            "vm_id": or_null(d.get("vm_id").filter(|v| !v.is_null() && v != &&json!("")).or_else(|| d.get("id"))),
            "proven": nullish(d.get("proven")),
            "at": or_null(d.get("at").filter(|v| !v.is_null() && v != &&json!("")).or_else(|| d.get("deleted_at"))),
        })).collect::<Vec<_>>(),
    })
}

/// `readHosts(socketDir)`: container and image listings (GET only) on this host and each node.
///
/// At most [`INVENTORY_HOST_PARALLELISM`] hosts are read at once, each Docker GET is bounded by
/// [`INVENTORY_HOST_READ`], and the whole phase by [`INVENTORY_HOSTS_BUDGET`]: a host that has
/// not answered by then is `{ id, error: "timed out" }` (incomplete coverage, never an orphan).
async fn inventory_read_hosts(
    local: &vm2_slot::docker_engine::Engine<vm2_slot::docker_engine::UnixConnector>,
    socket_dir: &std::path::Path,
) -> Result<Vec<Value>, &'static str> {
    use vm2_slot::docker_engine::Engine;
    let deadline = tokio::time::Instant::now() + INVENTORY_HOSTS_BUDGET;
    let dir = socket_dir.to_path_buf();
    let mut discovery = tokio::task::spawn_blocking(move || {
        let mut nodes: Vec<(String, PathBuf)> = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for e in rd.filter_map(Result::ok) {
                let sock = e.path().join("docker.sock");
                if e.file_type().is_ok_and(|t| t.is_dir())
                    && sock.exists()
                    && let Ok(name) = e.file_name().into_string()
                {
                    nodes.push((name, sock));
                }
            }
        }
        nodes.sort();
        nodes
    });
    let nodes = match tokio::time::timeout_at(deadline, &mut discovery).await {
        Ok(Ok(nodes)) => nodes,
        Ok(Err(_)) => return Err("docker host discovery failed"),
        Err(_) => {
            discovery.abort();
            return Err("docker host discovery timed out");
        }
    };
    let mut ids = vec!["local".to_owned()];
    ids.extend(nodes.iter().map(|(id, _)| id.clone()));
    let socks: HashMap<String, PathBuf> = nodes.into_iter().collect();
    Ok(collect_hosts(
        ids,
        |id| {
            let sock = socks.get(&id).cloned();
            async move {
                match sock {
                    None => list_one(id, local).await,
                    Some(sock) => list_one(id, &Engine::unix(&sock, "")).await,
                }
            }
        },
        INVENTORY_HOST_PARALLELISM,
        deadline,
    )
    .await)
}

/// Read every host with at most `parallel` in flight and all of them by `deadline`, in `ids`
/// order; a host not finished in time is `{ id, error: "timed out" }`.
async fn collect_hosts<F, Fut>(
    ids: Vec<String>,
    read: F,
    parallel: usize,
    deadline: tokio::time::Instant,
) -> Vec<Value>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Value>,
{
    use futures_util::StreamExt as _;
    let mut done: HashMap<usize, Value> = HashMap::new();
    let reads = futures_util::stream::iter(ids.clone().into_iter().enumerate())
        .map(|(i, id)| {
            let fut = read(id);
            async move { (i, fut.await) }
        })
        .buffer_unordered(parallel.max(1));
    {
        let mut reads = std::pin::pin!(reads);
        while let Ok(Some((i, v))) = tokio::time::timeout_at(deadline, reads.next()).await {
            done.insert(i, v);
        }
    }
    ids.into_iter()
        .enumerate()
        .map(|(i, id)| {
            done.remove(&i)
                .unwrap_or_else(|| json!({ "id": id, "error": "timed out" }))
        })
        .collect()
}

/// One host's container and image listings (GET only).
async fn list_one(
    id: String,
    docker: &vm2_slot::docker_engine::Engine<vm2_slot::docker_engine::UnixConnector>,
) -> Value {
    {
        let t = INVENTORY_HOST_READ;
        let read = |path: &'static str| async move {
            vm2_cluster::node_containers::docker_json(docker, path, t)
                .await
                .map_err(|e| e.message)
                .map(|v| v.map(|j| to_serde(&j)).unwrap_or(Value::Null))
        };
        let res = async {
            let ps = read("/containers/json?all=1").await?;
            let images = read("/images/json").await?;
            Ok::<_, String>((ps, images))
        }
        .await;
        match res {
            Ok((ps, images)) => {
                let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_owned();
                let containers: Vec<Value> = ps
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| {
                        let name = c
                            .get("Names")
                            .and_then(|n| n.get(0))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        json!({
                            "name": name.strip_prefix('/').unwrap_or(name),
                            "id": c.get("Id").cloned().unwrap_or(Value::Null),
                            "image": c.get("Image").cloned().unwrap_or(Value::Null),
                            "image_id": c.get("ImageID").cloned().unwrap_or(Value::Null),
                            "state": c.get("State").cloned().unwrap_or(Value::Null),
                            "status": c.get("Status").cloned().unwrap_or(Value::Null),
                            "labels": c.get("Labels").filter(|l| l.is_object()).cloned().unwrap_or_else(|| json!({})),
                        })
                    })
                    .collect();
                let images: Vec<Value> = images
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|i| {
                        let tags: Vec<Value> = i
                            .get("RepoTags")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter(|t| t.as_str() != Some("<none>:<none>"))
                            .cloned()
                            .collect();
                        let created = i
                            .get("Created")
                            .and_then(Value::as_f64)
                            .filter(|c| *c != 0.0)
                            .map_or(Value::Null, |c| {
                                json!(vm2_slot::util::iso_from_ms((c * 1000.0) as i64))
                            });
                        json!({
                            "id": s(i.get("Id")),
                            "tags": tags,
                            "bytes": i.get("Size").cloned().unwrap_or(Value::Null),
                            "created": created,
                        })
                    })
                    .collect();
                json!({ "id": id, "containers": containers, "images": images })
            }
            Err(e) => {
                let first: String = e.lines().next().unwrap_or("").chars().take(200).collect();
                json!({ "id": id, "error": first })
            }
        }
    }
}

/// What [`GatewaySlotReconcileRuntime::collect_snapshot`] read.
struct CollectedSnapshot {
    snap: Value,
    errors: Value,
    /// D3 items of the scoped `active_vm:<scope>` settings ([`scoped_active_vm_items`]).
    scoped_d3: Vec<Value>,
    /// The exact `vms/active.json` and global `active_vm` setting texts the D3 repair compares.
    active_file_raw: Option<String>,
    settings_raw: Option<String>,
}

impl GatewaySlotReconcileRuntime {
    /// `collectSnapshot` + `buildInventory` + the in-process checks (`addInProcessChecks`),
    /// all read-only. A source that cannot be read is `null` in the snapshot, so its checks are
    /// reported as skipped (never as orphans); fixes re-read the live state on their own.
    async fn collect_snapshot(&self) -> CollectedSnapshot {
        let root = self.slots.project_root.clone();
        let files = match tokio::time::timeout(
            INVENTORY_FILES_READ,
            tokio::task::spawn_blocking(move || inventory_read_slot_files(&root)),
        )
        .await
        {
            Ok(Ok(files)) => files,
            Ok(Err(e)) => {
                json!({ "vms": null, "vmDirs": null, "chatFiles": [], "errors": [e.to_string()] })
            }
            Err(_) => {
                json!({ "vms": null, "vmDirs": null, "chatFiles": [], "errors": ["slot files read timed out"] })
            }
        };
        let mut errors = Map::new();
        errors.insert("files".into(), files["errors"].clone());
        let mut snap = Map::new();
        snap.insert("vms".into(), files["vms"].clone());
        snap.insert("vmDirs".into(), files["vmDirs"].clone());
        snap.insert("chatFiles".into(), files["chatFiles"].clone());

        let db = tokio::time::timeout(INVENTORY_DB_READ, inventory_read_db(&self.store))
            .await
            .unwrap_or_else(|_| Err("timed out".to_owned()));
        match db {
            Ok(db) => {
                let st = db.get("settings").cloned().unwrap_or(Value::Null);
                snap.insert(
                    "supplierTags".into(),
                    inventory_parse_json(st.get("afo_supplier_tags"), json!({})),
                );
                let schedules: Vec<Value> = st
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter_map(|(k, _)| k.strip_prefix("vm_test_schedule:").map(|id| json!(id)))
                    .collect();
                snap.insert("testSchedules".into(), Value::Array(schedules));
                snap.insert("activeVm".into(), inventory_active_vm(&files, Some(&st)));
                let prefs = inventory_parse_json(st.get("gemini_slot_prefs"), json!({}));
                snap.insert(
                    "gemini".into(),
                    json!({ "prefs": if prefs.is_object() { prefs } else { json!({}) } }),
                );
                if db["errors"].as_object().is_some_and(|e| !e.is_empty()) {
                    errors.insert("db".into(), db["errors"].clone());
                }
                snap.insert("db".into(), db);
            }
            Err(e) => {
                snap.insert("activeVm".into(), inventory_active_vm(&files, None));
                errors.insert("db".into(), json!(e));
            }
        }
        // CRAG files, host listings, egress residue and the Gemini list do not depend on each
        // other: read them at once, each within its own bound.
        let crag_dir = self.inventory.crag_data.clone();
        let crag = async move {
            let read = tokio::task::spawn_blocking(move || {
                json!({
                    "claude": inventory_read_crag_scope(&crag_dir.join("crag-subscription"), "claude"),
                    "gemini": inventory_read_crag_scope(&crag_dir.join("crag-gemini-subscription"), "gemini"),
                })
            });
            match tokio::time::timeout(INVENTORY_CRAG_READ, read).await {
                Ok(Ok(v)) => v,
                _ => Value::Null,
            }
        };
        let hosts = inventory_read_hosts(&self.slots.engine, &self.inventory.cluster_sockets);
        // Residue of deleted proxies, judged against the proxy rows and slot records just read.
        let pg_proxies = snap
            .get("db")
            .and_then(|d| d.get("proxies"))
            .and_then(Value::as_array)
            .cloned();
        let residue = async {
            let (Some(proxies), Some(exec)) = (pg_proxies, self.slots.egress_runner.exec.get())
            else {
                return None;
            };
            let scan = |live: vm2_slot::egress::residue::LiveSet| async move {
                exec.scan_egress_residue(&live).await
            };
            Some(residue_phase(&files, &proxies, scan, INVENTORY_RESIDUE_SCAN).await)
        };
        let gemini = async {
            let host = self.inventory.gemini_host.as_ref()?;
            Some(tokio::time::timeout(INVENTORY_GEMINI_LIST, host.call("list", json!({}))).await)
        };
        let (crag, hosts, residue, gemini) = tokio::join!(crag, hosts, residue, gemini);
        snap.insert("crag".into(), crag);
        match hosts {
            Ok(hosts) => {
                snap.insert("hosts".into(), Value::Array(hosts));
            }
            Err(reason) => {
                // Missing hosts makes build_inventory skip Docker checks, retaining other sources.
                errors.insert("hosts".into(), json!(reason));
            }
        }
        snap.insert("baseImages".into(), json!(self.inventory.base_images));
        if let Some(residue) = residue {
            snap.insert("egressResidue".into(), residue);
        }
        match gemini {
            None => {}
            Some(Ok(Ok(view))) if view.get("environments").is_some_and(Value::is_array) => {
                let g = snap.entry("gemini").or_insert_with(|| json!({}));
                if let Some(o) = g.as_object_mut() {
                    o.insert("environments".into(), view["environments"].clone());
                }
            }
            Some(Ok(Ok(_))) => {
                errors.insert("gemini".into(), json!("gemini host list: unexpected reply"));
            }
            Some(Ok(Err(e))) => {
                errors.insert("gemini".into(), json!(e.to_string()));
            }
            Some(Err(_)) => {
                errors.insert("gemini".into(), json!("gemini host list timed out"));
            }
        }
        let settings = snap
            .get("db")
            .and_then(|d| d.get("settings"))
            .cloned()
            .unwrap_or(Value::Null);
        CollectedSnapshot {
            scoped_d3: scoped_active_vm_items(&settings, snap.get("vms").and_then(Value::as_array)),
            active_file_raw: files["active_raw"].as_str().map(str::to_owned),
            settings_raw: settings
                .get("active_vm")
                .and_then(Value::as_str)
                .map(str::to_owned),
            snap: Value::Object(snap),
            errors: Value::Object(errors),
        }
    }

    /// The whole Node report: `buildInventory(collectSnapshot())` + `root` + `collect_errors` +
    /// `duration_ms`, with the in-process checks merged (`addInProcessChecks`).
    async fn inventory_report(&self, now: i64) -> Result<Value, String> {
        let started = std::time::Instant::now();
        let CollectedSnapshot {
            snap,
            errors,
            mut scoped_d3,
            active_file_raw,
            settings_raw,
        } = tokio::time::timeout(INVENTORY_COLLECT_BUDGET, self.collect_snapshot())
            .await
            .map_err(|_| "inventory_timeout".to_owned())?;
        let live: HashSet<String> = snap["vms"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let codex_require_vm = self.inventory.codex_require_vm;
        let mut report = tokio::task::spawn_blocking(move || {
            vm2_afo::slot_inventory::build_inventory(&snap, now, codex_require_vm)
        })
        .await
        .map_err(|e| format!("inventory_build_failed: {e}"))?;
        if let Some(o) = report.as_object_mut() {
            o.insert(
                "root".into(),
                json!(self.slots.project_root.to_string_lossy()),
            );
            o.insert("collect_errors".into(), errors);
            o.insert(
                "duration_ms".into(),
                json!(started.elapsed().as_millis() as u64),
            );
        }
        // The archive traversals stat every archived file: on the blocking pool, bounded by
        // what is left of the collection budget.
        let archive_root = slot_archive_root(&self.data_dir);
        let left = INVENTORY_COLLECT_BUDGET.saturating_sub(started.elapsed());
        let archives = tokio::time::timeout(
            left,
            tokio::task::spawn_blocking(move || {
                vm2_afo::slot_archive::list_slot_archive_records(&archive_root, false, 0)
            }),
        )
        .await
        .map_err(|_| "inventory_timeout".to_owned())?
        .map_err(|e| format!("inventory_archive_failed: {e}"))?;
        self.add_in_process_checks(&mut report, &live, &archives, now);
        if let Some(items) = report["items"].as_array_mut() {
            items.append(&mut scoped_d3);
        }
        self.attach_fixer_fields(&mut report, active_file_raw, settings_raw);
        Ok(report)
    }

    /// `addInProcessChecks`: B4 (force-retired slots whose node kept its copy), C2 (watchdog
    /// state of slots that are gone), H1 (archive above its cap) — only this process sees them.
    fn add_in_process_checks(
        &self,
        report: &mut Value,
        live: &HashSet<String>,
        archives: &[vm2_afo::slot_archive::ArchiveEntry],
        now: i64,
    ) {
        let mut extra = Vec::new();
        for id in self.slots.lifecycle.deps.watchdog.tracked_ids() {
            if !live.contains(&id) && !id.starts_with("gemini-") && !id.starts_with("gemini:") {
                extra.push(json!({ "check": "C2", "id": id }));
            }
        }
        for dr in vm2_afo::slot_archive::deferred_remote_records_of(archives.iter().rev()) {
            // A reused slot id is live again: its archive is not a leftover.
            if dr["id"]
                .as_str()
                .is_none_or(|id| id.is_empty() || live.contains(id))
            {
                continue;
            }
            extra.push(json!({
                "check": "B4",
                "id": dr["id"],
                "node_id": dr["node_id"],
                "archive_dir": dr["archive_dir"],
                "since": dr.get("since").cloned().unwrap_or(Value::Null),
            }));
        }
        let usage = vm2_afo::slot_archive::slot_archive_usage_of(archives);
        let total_bytes = usage.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let cutoff = now - (DEFAULT_ARCHIVE_MAX_AGE_DAYS as i64) * 86_400_000;
        let expired = archives.iter().filter(|e| e.at_ms < cutoff).count();
        if total_bytes > DEFAULT_ARCHIVE_MAX_BYTES || expired > 0 {
            extra.push(json!({
                "check": "H1",
                "id": "archive",
                "archives": archives.len(),
                "bytes": total_bytes,
                "max_bytes": DEFAULT_ARCHIVE_MAX_BYTES,
                "expired": expired,
                "oldest": archives.first().map_or(Value::Null, |e| json!(vm2_panel::jscompat_local::iso_from_ms(e.at_ms))),
            }));
        }
        if let Some(items) = report["items"].as_array_mut() {
            items.extend(extra);
        }
        let Some(obj) = report.as_object_mut() else {
            return;
        };
        let cover = ["C2", "B4", "H1"];
        if let Some(c) = obj.get_mut("coverage").and_then(Value::as_object_mut) {
            for k in cover {
                c.insert(k.into(), json!("ok"));
            }
        }
        if let Some(n) = obj.get_mut("not_covered").and_then(Value::as_object_mut) {
            for k in cover {
                n.remove(k);
            }
        }
    }

    /// D3 `active_vm:*` items carry what the compare-and-delete fixer needs (the exact scanned
    /// pointer); A1 items carry the proxy and slot ids the unbind fixer needs.
    fn attach_fixer_fields(
        &self,
        report: &mut Value,
        active_file_raw: Option<String>,
        settings_raw: Option<String>,
    ) {
        let Some(items) = report["items"].as_array_mut() else {
            return;
        };
        for it in items.iter_mut() {
            let Some(o) = it.as_object_mut() else {
                continue;
            };
            match (
                o.get("check").and_then(Value::as_str),
                o.get("kind").and_then(Value::as_str),
            ) {
                (Some("D3"), Some("active_vm:file")) => {
                    if let Some(raw) = &active_file_raw {
                        o.insert("raw_value".into(), json!(raw));
                    }
                }
                (Some("D3"), Some("active_vm:settings")) => {
                    if let Some(raw) = &settings_raw {
                        o.insert("setting_key".into(), json!("active_vm"));
                        o.insert("raw_value".into(), json!(raw));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocker 3 (2.0.233 cutover): `last.json` must be Node's report, so the collector runs
    /// Node's own `TABLES` SQL. Against the real migrated PG18 schema every read must succeed
    /// (`collect_errors.db` empty, D1/D2/E1/D3 coverage `ok`, never `partial: unread …`), and the
    /// rows must feed `buildInventory` into Node-shaped items.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn inventory_reads_every_node_table_on_real_pg_and_builds_node_items() {
        let Some(base_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let schema = format!(
            "inv_{}_{}",
            std::process::id(),
            vm2_jscompat::time::now_millis() as u64 % 1_000_000
        );
        let admin = gateway_store::build_pg_pool(&base_url, 2).expect("admin pool");
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("migrate");
        let pool = gateway_store::build_pg_pool(&url, 4).expect("pool");
        let store = Vm2Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let now = vm2_jscompat::time::now_millis() as i64;
        let far = now + 3_600_000;
        pool.get()
            .await
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO settings (key, value) VALUES
                   ('afo_supplier_tags', '{{\"vm:vm-gone\":{{\"supplier_id\":\"s1\"}}}}'),
                   ('active_vm', '\"vm-gone\"'),
                   ('active_vm:u-raw', 'vm-raw-gone'),
                   ('active_vm:u-obj', '{{\"vm_id\":\"vm-obj-gone\"}}'),
                   ('active_vm:u-live', '\"vm-live\"'),
                   ('activeXvm:wild', '\"vm-wild\"'),
                   ('vm_test_schedule:vm-gone', '{{}}');
                 INSERT INTO vm_pools (id, name, created_at, updated_at) VALUES ('pool-x', 'X', 'now', 'now');
                 INSERT INTO vm_pool_members (pool_id, vm_id, created_at) VALUES ('pool-x', 'vm-gone', 'now');
                 INSERT INTO sticky_sessions (key, vm_id, expires_at) VALUES ('s1', 'vm-gone', {far});
                 INSERT INTO scheduler_node_penalties (node_type, node_id, reason, cooldown_until_ms, updated_at)
                   VALUES ('claude_vm', 'vm-gone', 'r', {far}, 'now');
                 INSERT INTO proxies (id, host, port, bound_vm_id, enabled, status, created_at, updated_at)
                   VALUES ('px-a', 'h', 1, 'vm-gone', 1, 'ok', 'now', 'now'),
                          ('px-free', 'h', 2, NULL, 1, 'ok', 'now', 'now');"
            ))
            .await
            .expect("seed");

        let db = inventory_read_db(&store).await.expect("read db");
        assert_eq!(db["errors"], json!({}), "a Node TABLES read failed: {db}");
        for t in inventory_tables().iter().map(|(n, _)| *n) {
            assert!(db[t].is_array(), "{t} not read: {}", db[t]);
        }
        let st = &db["settings"];
        let snap = json!({
            "vms": [],
            "vmDirs": [],
            "chatFiles": [],
            "db": db,
            "supplierTags": inventory_parse_json(st.get("afo_supplier_tags"), json!({})),
            "testSchedules": ["vm-gone"],
            "activeVm": { "file": null, "settings": inventory_parse_json(st.get("active_vm"), Value::Null) },
            "gemini": { "prefs": {} },
        });
        let report = vm2_afo::slot_inventory::build_inventory(&snap, now, false);
        for c in ["A1", "A3", "D1", "D2", "E1", "D3"] {
            assert_eq!(
                report["coverage"][c],
                json!("ok"),
                "{c}: {}",
                report["coverage"]
            );
        }
        let items = report["items"].as_array().unwrap();
        let has = |check: &str, f: &dyn Fn(&Value) -> bool| {
            items.iter().any(|it| it["check"] == json!(check) && f(it))
        };
        assert!(has("A1", &|it| it["id"] == json!("px-a")
            && it["missing_vm_ids"] == json!(["vm-gone"])));
        assert!(has("A3", &|it| it["id"] == json!("px-free")
            && it["platform_pool"] == json!(true)));
        for t in [
            "vm_pool_members",
            "sticky_sessions",
            "scheduler_node_penalties",
        ] {
            assert!(
                has("D1", &|it| it["table"] == json!(t)
                    && it["id"] == json!("vm-gone")),
                "D1 {t}"
            );
        }
        assert!(has("D3", &|it| it["kind"] == json!("supplier_tag:vm")));
        assert!(has("D3", &|it| it["kind"] == json!("test_schedule")));
        assert!(has("D3", &|it| it["kind"] == json!("active_vm:settings")));

        // R25 P2-4: the production settings read selects the scoped `active_vm:*` pointers by
        // literal prefix (never `activeXvm:*`), and each one with no slot becomes a repairable D3
        // item carrying its exact key and raw value (raw ids, object settings, JSON strings).
        assert!(st.get("active_vm:u-raw").is_some(), "{st}");
        assert!(
            st.get("activeXvm:wild").is_none(),
            "LIKE wildcard leaked: {st}"
        );
        let vms = vec![json!({ "id": "vm-live" })];
        let scoped = scoped_active_vm_items(st, Some(&vms));
        let by_key = |k: &str| {
            scoped
                .iter()
                .find(|it| it["setting_key"] == json!(k))
                .cloned()
        };
        let raw = by_key("active_vm:u-raw").expect("raw scoped pointer");
        assert_eq!(raw["id"], json!("vm-raw-gone"));
        assert_eq!(raw["raw_value"], json!("vm-raw-gone"));
        assert_eq!(raw["kind"], json!("active_vm_setting"));
        let obj = by_key("active_vm:u-obj").expect("object scoped pointer");
        assert_eq!(obj["id"], json!("vm-obj-gone"));
        assert_eq!(obj["raw_value"], json!("{\"vm_id\":\"vm-obj-gone\"}"));
        assert!(
            by_key("active_vm:u-live").is_none(),
            "live target is not an orphan"
        );
        assert!(
            by_key("active_vm").is_none(),
            "the global key stays buildInventory's"
        );
        let db_row_ids = HashSet::new();
        for it in &scoped {
            assert!(
                vm2_afo::slot_reconciler::fixable_item(it, &db_row_ids),
                "{it}"
            );
        }
        // The repair's compare-and-delete accepts exactly the scanned key + raw value.
        assert!(
            d3_delete_pg_setting_if_matches(
                &store,
                "active_vm:u-raw",
                "vm-raw-gone",
                "vm-raw-gone"
            )
            .await
            .expect("cas raw")
        );
        assert!(
            d3_delete_pg_setting_if_matches(
                &store,
                "active_vm:u-obj",
                "vm-obj-gone",
                "{\"vm_id\":\"vm-obj-gone\"}"
            )
            .await
            .expect("cas object")
        );

        drop(pool);
        admin
            .get()
            .await
            .expect("admin conn")
            .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
            .await
            .expect("drop schema");
    }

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
        use futures_util::FutureExt as _;
        use std::panic::AssertUnwindSafe;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tower::ServiceExt as _;

        let Ok(base_pg_url) = std::env::var("VM2API_TEST_PG_URL") else {
            return;
        };
        if base_pg_url.trim().is_empty() {
            return;
        }

        // P2-2: Create a disposable isolated PG18 schema and apply `migrations/*.sql` into it
        // with guaranteed panic-safe `DROP SCHEMA ... CASCADE` teardown so we NEVER pollute the
        // shared test DB (and work cleanly even against a brand-new empty database)!
        let schema = format!("t_r3_{}", uuid::Uuid::new_v4().simple());
        let admin_gw = gateway_store::GatewayStore::open(&gateway_store::StoreConfig {
            database_url: Some(base_pg_url.clone()),
            ..Default::default()
        })
        .await
        .expect("connect admin PG18");
        let admin_store = Vm2Store::from_gateway(&admin_gw);
        {
            let admin_c = admin_store.db().heavy().await.expect("admin heavy conn");
            admin_c
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create isolated schema");
        }

        let sep = if base_pg_url.contains('?') { '&' } else { '?' };
        let iso_url = format!("{base_pg_url}{sep}options=-csearch_path%3D{schema}");

        let body_res = AssertUnwindSafe(async {
            let gw = gateway_store::GatewayStore::open(&gateway_store::StoreConfig {
                database_url: Some(iso_url.clone()),
                ..Default::default()
            })
            .await
            .expect("connect isolated PG18 schema");
            let store = Vm2Store::from_gateway(&gw);
            // Second completely independent PG store/pool simulating a separate process (no shared
            // in-process mutex or L1 cache) for P1-F & P1-G cross-process concurrency tests!
            let gw2 = gateway_store::GatewayStore::open(&gateway_store::StoreConfig {
                database_url: Some(iso_url),
                ..Default::default()
            })
            .await
            .expect("connect second isolated PG18 store");
            let store2 = Vm2Store::from_gateway(&gw2);
            let c = store.db().heavy().await.expect("heavy conn");

            let mig_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../migrations");
            let mut mig_files: Vec<std::path::PathBuf> = std::fs::read_dir(&mig_dir)
                .expect("read migrations dir")
                .filter_map(|e| e.ok().map(|x| x.path()))
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("sql"))
                .collect();
            mig_files.sort();
            for mig in mig_files {
                let sql = std::fs::read_to_string(&mig).expect("read migration sql");
                if mig
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.contains("_notx"))
                {
                    for stmt in sql.split(';') {
                        let s = stmt.trim();
                        if !s.is_empty() {
                            c.batch_execute(s).await.unwrap_or_else(|e| {
                                panic!("apply notx migration {}: {e}", mig.display())
                            });
                        }
                    }
                } else {
                    c.batch_execute(&sql)
                        .await
                        .unwrap_or_else(|e| panic!("apply migration {}: {e}", mig.display()));
                }
            }

            // 1. P1-J: Real PG18 `slot_identities` lookup (no nonexistent `account_uuid` column).
            let slot_id = format!("vm-p1j-{}", now_ms());
            let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms());
            c.execute(
                "INSERT INTO slot_identities \
                 (slot_id, raw_id, provider, slot_seq, slot_code, email, active, created_at, updated_at) \
                 VALUES ($1, $1, 'anthropic', 9999, 'vm-a-9999', 'P1J@Example.COM', 1, $2, $2)",
                &[&slot_id, &now_iso],
            )
            .await
            .expect("insert slot_identities");
            let found = query_account_of_slot(&store, &slot_id)
                .await
                .expect("query_account_of_slot must succeed")
                .expect("identity-only row must produce reservation entry");
            assert_eq!(found["email"], json!("p1j@example.com"));
            assert_eq!(found["provider"], json!("anthropic"));
            assert_eq!(found["slot_id"], json!(slot_id));

            // 2. P1-2: Exercise the ACTUAL `persist_proxy_release_atomic_with` function directly!
            struct TrackingEgress {
                alive: AtomicBool,
                stops: AtomicUsize,
            }
            impl vm2_hostports::egress::VmEgress for TrackingEgress {
                fn ensure_for_vm<'a>(
                    &'a self,
                    _vm: &'a Value,
                    _cfg: Option<&'a JsObject>,
                ) -> vm2_hostports::BoxFut<'a, Value> {
                    Box::pin(async { json!({ "ok": true }) })
                }
                fn ensure_proxy<'a>(
                    &'a self,
                    _proxy: &'a JsValue,
                    _cfg: Option<&'a JsObject>,
                ) -> vm2_hostports::BoxFut<'a, Result<Value, String>> {
                    Box::pin(async { Ok(json!({ "ok": true })) })
                }
                fn stop_proxy<'a>(
                    &'a self,
                    _pid: &'a str,
                    _cfg: Option<&'a JsObject>,
                ) -> vm2_hostports::BoxFut<'a, ()> {
                    Box::pin(async move {
                        self.stops.fetch_add(1, Ordering::AcqRel);
                        self.alive.store(false, Ordering::Release);
                    })
                }
                fn network<'a>(
                    &'a self,
                    _name: &'a str,
                ) -> vm2_hostports::BoxFut<
                    'a,
                    Result<Option<vm2_slot::egress::NetworkView>, String>,
                > {
                    Box::pin(async { Ok(None) })
                }
                fn container_follows<'a>(
                    &'a self,
                    _vm_id: &'a str,
                    _pid: &'a str,
                ) -> vm2_hostports::BoxFut<'a, Value> {
                    Box::pin(async { json!({ "ok": true }) })
                }
                fn set_proxy_egress_enabled<'a>(
                    &'a self,
                    _proxy: &'a JsValue,
                    _enabled: bool,
                    _cfg: Option<&'a JsObject>,
                ) -> vm2_hostports::BoxFut<'a, Value> {
                    Box::pin(async { json!({ "ok": true }) })
                }
                fn shared_routes(&self, _node_id: &str) -> usize {
                    0
                }
                fn wanted_program(
                    &self,
                ) -> Result<vm2_hostports::egress::replace::Program, String> {
                    Err("unused in test".to_owned())
                }
                fn running_program<'a>(
                    &'a self,
                    _proxy_id: &'a str,
                ) -> vm2_hostports::BoxFut<
                    'a,
                    Result<Option<vm2_hostports::egress::replace::Program>, String>,
                > {
                    Box::pin(async { Ok(None) })
                }
                fn restart_helper<'a>(
                    &'a self,
                    _proxy_id: &'a str,
                ) -> vm2_hostports::BoxFut<'a, Result<(), String>> {
                    Box::pin(async { Ok(()) })
                }
                fn forwards<'a>(
                    &'a self,
                    _proxy_id: &'a str,
                ) -> vm2_hostports::BoxFut<'a, Result<(), String>> {
                    Box::pin(async { Ok(()) })
                }
                fn helper_status<'a>(&'a self, _proxy_id: &'a str) -> vm2_hostports::BoxFut<'a, vm2_hostports::egress::HelperStatus> {
                    use vm2_hostports::egress::HelperStatus;
                    Box::pin(async move {
                        if self.alive.load(Ordering::Acquire) { HelperStatus::Container } else { HelperStatus::Down }
                    })
                }
                fn repair_proxy<'a>(
                    &'a self,
                    _proxy: &'a JsValue,
                    _should_start: &'a (dyn Fn() -> bool + Send + Sync),
                    _cfg: Option<&'a JsObject>,
                ) -> vm2_hostports::BoxFut<'a, Result<Value, String>> {
                    Box::pin(async { Ok(json!({ "ok": true })) })
                }
            }

            let pid = "px-p12-live";
            let repo = ProxiesRepo::new(store.clone());
            let mut p_row = Map::new();
            p_row.insert("id".into(), json!(pid));
            p_row.insert("name".into(), json!("p12-multi"));
            p_row.insert("protocol".into(), json!("socks5"));
            p_row.insert("host".into(), json!("127.0.0.1"));
            p_row.insert("port".into(), json!(1080));
            p_row.insert("enabled".into(), json!(true));
            p_row.insert(
                "bound_vm_id".into(),
                json!(pg_encode_bound_vm_ids(&json!(["vm-a", "vm-b", "vm-c"])).unwrap()),
            );
            repo.upsert_many(&[p_row.clone()])
                .await
                .expect("upsert proxy")
                .publish(store.cache().as_ref());

            let mem_row_js = match from_serde(&Value::Object(p_row.clone())) {
                JsValue::Object(o) => o,
                _ => JsObject::new(),
            };
            let pool = vm2_slot::proxy_pool::Pool::load(&[mem_row_js], None, now_ms());
            let ctl_mutex = tokio::sync::Mutex::new(vm2_slot::exit_control::ExitController::new(
                pool,
                vm2_slot::exit_control::MemSlots::default(),
            ));
            let egress_tracker = Arc::new(TrackingEgress {
                alive: AtomicBool::new(true),
                stops: AtomicUsize::new(0),
            });
            let egress_dyn: Arc<dyn vm2_hostports::egress::VmEgress> = egress_tracker.clone();

            // 2a: Release `vm-a` from `(vm-a, vm-b, vm-c)` via real release function -> preserves
            // both `vm-b` and `vm-c` in PG AND does NOT stop egress!
            let res_a = persist_proxy_release_atomic_with(
                &ctl_mutex,
                Some(&egress_dyn),
                &store,
                "vm-a",
                Some(pid),
                Some(json!({ "provider": "anthropic", "email": "a@example.com", "slot_id": "vm-a", "at": now_iso })),
                false,
            )
            .await
            .expect("release vm-a");
            assert_eq!(res_a["remaining_bound"], json!(2));
            assert_eq!(res_a["egress_stopped"], json!(false));
            assert_eq!(egress_tracker.stops.load(Ordering::Acquire), 0);
            let loaded_after_a = repo.load_all().await.unwrap();
            let got_a = loaded_after_a
                .iter()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(pid))
                .unwrap();
            assert_eq!(pg_bound_vm_ids_of(got_a), vec!["vm-b", "vm-c"]);

            // 2b: Already-released branch (`only_if_lost = true`) where PG has 0 bindings for `pid`
            // (and `vm-a` reserved), while `vm-b` has a concurrent in-memory-only binding in `ctl`:
            // MUST report `remaining_bound == 1`, `egress_stopped == false`, and keep B's helper alive!
            let mut cleared_pg = got_a.clone();
            cleared_pg.insert("bound_vm_id".into(), Value::Null);
            cleared_pg.insert("bound_vm_ids".into(), json!([]));
            repo.upsert_many(&[cleared_pg])
                .await
                .expect("clear pg bindings")
                .publish(store.cache().as_ref());
            {
                let mut g = ctl_mutex.lock().await;
                let mut mem_only = match from_serde(&Value::Object(got_a.clone())) {
                    JsValue::Object(o) => o,
                    _ => JsObject::new(),
                };
                mem_only.set("bound_vm_ids", JsValue::Array(vec![JsValue::from("vm-b")]));
                mem_only.set("bound_vm_id", JsValue::from("vm-b"));
                let cfg = g.pool.pool.config.clone();
                g.pool.pool = vm2_slot::exit::ProxyPool::new(vec![mem_only], cfg);
            }
            let res_mem = persist_proxy_release_atomic_with(
                &ctl_mutex,
                Some(&egress_dyn),
                &store,
                "vm-a",
                Some(pid),
                Some(json!({ "provider": "anthropic", "email": "a@example.com", "slot_id": "vm-a", "at": now_iso })),
                true,
            )
            .await
            .expect("only_if_lost recheck with live in-memory vm-b");
            assert_eq!(res_mem["already_released"], json!(true));
            assert_eq!(
                res_mem["remaining_bound"],
                json!(1),
                "in-memory vm-b binding must count toward occupancy on already-released branch"
            );
            assert_eq!(res_mem["egress_stopped"], json!(false));
            assert_eq!(
                egress_tracker.stops.load(Ordering::Acquire),
                0,
                "B's egress helper must stay alive while B holds an in-memory binding"
            );

            // 3. P1-3: Real PG18 `D1` scan & repair protects `E1` rows while cleaning true orphans!
            c.execute(
                "INSERT INTO vm_pools (id, name, created_at, updated_at) VALUES ('pool-d1', 'd1', $1, $1)",
                &[&now_iso],
            )
            .await
            .expect("insert vm_pool");
            c.execute(
                "INSERT INTO vms (id, name, status, vm_json, created_at, updated_at) VALUES ('vm-e1-keep', 'e1', 'running', '{\"id\":\"vm-e1-keep\"}', $1, $1)",
                &[&now_iso],
            )
            .await
            .expect("insert e1 vm");
            c.execute(
                "INSERT INTO vm_pool_members (pool_id, vm_id, created_at) VALUES ('pool-d1', 'vm-e1-keep', $1), ('pool-d1', 'vm-d1-orphan', $1)",
                &[&now_iso],
            )
            .await
            .expect("insert vm_pool_members");
            let vms_repo = VmsRepo::new(store.clone());
            let d1_refs = vms_repo.list_d1_child_refs().await.expect("list d1 refs");
            assert!(
                d1_refs
                    .iter()
                    .any(|(t, id, _)| t == "vm_pool_members" && id == "vm-d1-orphan")
            );
            // `vm-e1-keep` has a `vms` row (E1) -> remove_orphan_child_rows MUST delete 0 rows!
            let e1_res = vms_repo
                .remove_orphan_child_rows("vm-e1-keep")
                .await
                .expect("d1 guard on e1");
            assert_eq!(
                *e1_res.value(),
                0,
                "D1 must NEVER delete child rows of an E1 slot"
            );
            // `vm-d1-orphan` has no `vms` row -> deleted cleanly!
            let orphan_res = vms_repo
                .remove_orphan_child_rows("vm-d1-orphan")
                .await
                .expect("d1 delete orphan");
            assert_eq!(*orphan_res.value(), 1);

            // 4. P1-F: Real cross-process concurrent HTTP `PATCH /api/panel/api-keys/:id` (rename +
            // buyer reassignment) across TWO INDEPENDENT PanelState/Store instances (sharing ZERO
            // in-process mutex or cache, executing within the same millisecond) -> zero lost
            // updates & consistent owner_id + afo_key_meta!
            let kid = "key_p17_conc";
            c.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ('afo_backend_mode', '{\"mode\":\"afo\"}', $1) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                &[&now_iso],
            )
            .await
            .expect("enable afo_backend_mode");
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, permission_tier, owner_id, created_at, updated_at) \
                 VALUES ($1, 'orig-name', 'hmac:conc', 'sk-conc-', 'hash-conc', 'active', 'tenant', 'old-owner', $2, $2)",
                &[&kid, &now_iso],
            )
            .await
            .expect("insert api_key for concurrent PATCH");

            let make_panel = |st: &Vm2Store| {
                let panel_cfg = vm2_panel::config::PanelConfig {
                    api_key: Some("test-master-secret".into()),
                    ..Default::default()
                };
                let settings_store: Arc<dyn vm2_panel::store::SettingsStore> =
                    Arc::new(SettingsRepoStore(SettingsRepo::new(st.clone())));
                let context=Arc::new(vm2_afo::state::Context::new(settings_store.clone(),None));
                let mode=vm2_hostports::stores::AfoBackendModeStore::new(None,Arc::new(|k|(k=="VM2API_BACKEND_MODE").then(||"afo".to_string())),Arc::new(now_ms));
                let tags=vm2_hostports::stores::SupplierTagStore::new(None,None,Arc::new(now_ms));
                let plugin=vm2_afo::Plugin::new(st.clone(),Arc::new(mode),Arc::new(tags),std::sync::Weak::new(),context.clone(),|_,_|{});
                struct OkSchedulerHooks;
                #[async_trait]
                impl vm2_panel::p7::SchedulerHooks for OkSchedulerHooks {
                    fn config_changed(&self, _reason: &str) {}
                    async fn delete_sticky(
                        &self,
                        _: scheduler_proto::StickyQuery,
                    ) -> Result<usize, &'static str> {
                        Ok(0)
                    }
                }
                let ps = vm2_panel::state::PanelStateBuilder::new(
                    panel_cfg,
                    settings_store,
                    Arc::new(vm2_panel::store::MemoryUsers::default()),
                    Arc::new(vm2_panel::store::MemorySessions::default()),
                )
                .extension(plugin)
                .data(vm2_panel::services::PanelData::new(
                    st.clone(),
                    Arc::new(vm2_panel::services::NoSlots),
                ))
                .p7(Arc::new(vm2_panel::p7::P7Deps {
                    store: st.clone(),
                    slots: Arc::new(vm2_panel::p7::NoSlotViews),
                    gemini: Arc::new(vm2_panel::p7::NoGemini),
                    scheduler: Arc::new(OkSchedulerHooks),
                    routing: Arc::new(vm2_panel::p7::DefaultRouting),
                    proxies: None,
                    cluster: None,
                    cluster_cache: Arc::new(
                        vm2_panel::handlers::cluster::ClusterCache::default(),
                    ),
                    machines: None,
                }))
                .build();
                let router = vm2_panel::app::panel_app(ps.clone());
                (vm2_afo::state::PanelState{core:ps,plugin:context}, router)
            };
            let (panel_state, app1) = make_panel(&store);
            let (_panel_state_2, app2) = make_panel(&store2);

            let req_rename = axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/api/panel/api-keys/{kid}"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({ "name": "renamed-concurrent" })).unwrap(),
                ))
                .unwrap();
            let req_buyer = axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/api/panel/api-keys/{kid}"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({
                        "afo_key_role": "buyer",
                        "afo_user_id": "buyer-777",
                        "format": "api"
                    }))
                    .unwrap(),
                ))
                .unwrap();

            let (resp_rename, resp_buyer) =
                tokio::join!(app1.clone().oneshot(req_rename), app2.clone().oneshot(req_buyer));
            assert_eq!(resp_rename.unwrap().status(), axum::http::StatusCode::OK);
            assert_eq!(resp_buyer.unwrap().status(), axum::http::StatusCode::OK);

            let row_after = c
                .query_one(
                    "SELECT name, owner_id FROM api_keys WHERE id = $1",
                    &[&kid],
                )
                .await
                .expect("read api_keys after concurrent PATCH");
            let final_name: String = row_after.get("name");
            let final_owner: Option<String> = row_after.get("owner_id");
            assert_eq!(
                final_name, "renamed-concurrent",
                "P1-F: cross-process concurrent rename must NOT be lost by buyer reassignment"
            );
            assert_eq!(
                final_owner.as_deref(),
                Some("afo-buyer:buyer-777"),
                "P1-F: cross-process buyer owner_id must NOT be overwritten with old-owner by rename"
            );
            let final_meta = vm2_afo::afo_key_meta::AfoKeyMetaStore::new(panel_state.plugin.settings.clone(),None)
                .get(kid)
                .await
                .expect("read afo_key_meta")
                .expect("buyer meta present");
            assert_eq!(final_meta["afo_user_id"], json!("buyer-777"));

            // 4b. P1-G: Concurrent pool-bound key PATCH + `POST /reset-quota` across TWO SEPARATE
            // PG connections/stores -> zero deadlocks, quota reset, status restored, AND renamed
            // name preserved (never clobbered by quota reset)!
            let pool_kid = "key_p1g_pool_reset";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, vm_pool_id, quota, quota_used, quota_requests, quota_requests_used, created_at, updated_at) \
                 VALUES ($1, 'pool-orig', 'hmac:pool1', 'sk-p1g-', 'hash-p1g', 'quota_exhausted', 'pool-d1', 100.0, 12.5, 50, 7, $2, $2)",
                &[&pool_kid, &now_iso],
            )
            .await
            .expect("insert pool-bound key for P1-G");
            for round in 0..5 {
                let target_name = format!("pool-renamed-{round}");
                let req_patch = axum::http::Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/panel/api-keys/{pool_kid}"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({ "name": target_name })).unwrap(),
                    ))
                    .unwrap();
                let req_reset = axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/panel/api-keys/{pool_kid}/reset-quota"))
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let (r_patch, r_reset) = tokio::join!(
                    app1.clone().oneshot(req_patch),
                    app2.clone().oneshot(req_reset)
                );
                assert_eq!(
                    r_patch.unwrap().status(),
                    axum::http::StatusCode::OK,
                    "P1-G round {round} PATCH failed"
                );
                assert_eq!(
                    r_reset.unwrap().status(),
                    axum::http::StatusCode::OK,
                    "P1-G round {round} reset-quota failed"
                );
            }
            let pr = c
                .query_one(
                    "SELECT name, status, quota_used, quota_requests_used, vm_pool_id FROM api_keys WHERE id = $1",
                    &[&pool_kid],
                )
                .await
                .expect("read pool key after P1-G");
            assert_eq!(pr.get::<_, String>("name"), "pool-renamed-4");
            assert_eq!(pr.get::<_, Option<String>>("status").as_deref(), Some("active"));
            assert_eq!(pr.get::<_, Option<f64>>("quota_used"), Some(0.0));
            assert_eq!(pr.get::<_, Option<i64>>("quota_requests_used"), Some(0));
            assert_eq!(pr.get::<_, Option<String>>("vm_pool_id").as_deref(), Some("pool-d1"));

            // 4c. P1-8 (N4): Race `POST /api/panel/pools/:id/keys` & `DELETE /api/panel/pools/:id/keys/:keyId`
            // on `app2` against `PATCH /api/panel/api-keys/:id` on `app1` across TWO SEPARATE PG
            // stores/connections -> ZERO deadlocks and consistent `vm_pool_id`/`default_pool_id` mirror!
            c.execute(
                "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                 VALUES ('pool_aaaaaaaa', 'pool-a', 'Pool A', $1, $1), ('pool_ffffffff', 'pool-z', 'Pool Z', $1, $1)",
                &[&now_iso],
            )
            .await
            .expect("insert scheduler pools pool_aaaaaaaa and pool_ffffffff");
            let bind_kid = "key_p18_bind_race";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, pool_binding_mode, created_at, updated_at) \
                 VALUES ($1, 'bind-orig', 'hmac:bind1', 'sk-bnd-', 'hash-bnd', 'active', 'legacy_scope', $2, $2)",
                &[&bind_kid, &now_iso],
            )
            .await
            .expect("insert key for P1-8 bind/unbind vs PATCH race");
            for round in 0..4 {
                let req_patch = axum::http::Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/panel/api-keys/{bind_kid}"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({ "name": format!("bind-race-{round}") })).unwrap(),
                    ))
                    .unwrap();
                let req_bind = axum::http::Request::builder()
                    .method("POST")
                    .uri("/api/panel/pools/pool_aaaaaaaa/keys")
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({
                            "api_key_id": bind_kid,
                            "is_default": true,
                            "pool_binding_mode": "strict_pool"
                        }))
                        .unwrap(),
                    ))
                    .unwrap();
                let (r_p, r_b) = tokio::join!(
                    app1.clone().oneshot(req_patch),
                    app2.clone().oneshot(req_bind)
                );
                assert_eq!(r_p.unwrap().status(), axum::http::StatusCode::OK);
                assert_eq!(r_b.unwrap().status(), axum::http::StatusCode::OK);

                let req_patch2 = axum::http::Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/panel/api-keys/{bind_kid}"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({ "name": format!("unbind-race-{round}") }))
                            .unwrap(),
                    ))
                    .unwrap();
                let req_unbind = axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/panel/pools/pool_aaaaaaaa/keys/{bind_kid}"))
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let (r_p2, r_u) = tokio::join!(
                    app1.clone().oneshot(req_patch2),
                    app2.clone().oneshot(req_unbind)
                );
                assert_eq!(r_p2.unwrap().status(), axum::http::StatusCode::OK);
                assert_eq!(r_u.unwrap().status(), axum::http::StatusCode::OK);
            }
            let br = c
                .query_one(
                    "SELECT name, default_pool_id, vm_pool_id FROM api_keys WHERE id = $1",
                    &[&bind_kid],
                )
                .await
                .expect("read key after P1-8 bind/unbind race");
            assert_eq!(br.get::<_, String>("name"), "unbind-race-3");
            assert_eq!(br.get::<_, Option<String>>("default_pool_id"), None);
            assert_eq!(br.get::<_, Option<String>>("vm_pool_id"), None);

            // 4d. P2-1 (N6): Transactional PATCH binding ordering (`ORDER BY is_default DESC, pool_id ASC`):
            // With bindings `pool_aaaaaaaa` (`is_default=0`) and `pool_ffffffff` (`is_default=1`) and NULL
            // legacy/default columns, a mode-only PATCH MUST select `pool_ffffffff` (NOT lexically-first `pool_aaaaaaaa`)!
            let ord_kid = "key_p21_default_order";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, vm_pool_id, default_pool_id, pool_binding_mode, created_at, updated_at) \
                 VALUES ($1, 'ord-key', 'hmac:ord1', 'sk-ord-', 'hash-ord', 'active', NULL, NULL, 'legacy_scope', $2, $2)",
                &[&ord_kid, &now_iso],
            )
            .await
            .expect("insert legacy key for P2-1");
            c.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) \
                 VALUES ($1, 'pool_aaaaaaaa', 0, $2), ($1, 'pool_ffffffff', 1, $2)",
                &[&ord_kid, &now_iso],
            )
            .await
            .expect("insert pool_aaaaaaaa (non-default) and pool_ffffffff (default)");
            let req_mode = axum::http::Request::builder()
                .method("PATCH")
                .uri(format!("/api/panel/api-keys/{ord_kid}"))
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::from(
                    serde_json::to_vec(&json!({ "pool_binding_mode": "strict_pool" })).unwrap(),
                ))
                .unwrap();
            assert_eq!(
                app1.clone().oneshot(req_mode).await.unwrap().status(),
                axum::http::StatusCode::OK
            );
            let ord_row = c
                .query_one(
                    "SELECT default_pool_id, vm_pool_id, pool_binding_mode FROM api_keys WHERE id = $1",
                    &[&ord_kid],
                )
                .await
                .expect("read key after P2-1 mode-only PATCH");
            assert_eq!(
                ord_row.get::<_, Option<String>>("default_pool_id").as_deref(),
                Some("pool_ffffffff"),
                "P2-1/N6: mode-only PATCH must preserve default-first ordering and select pool_ffffffff"
            );
            assert_eq!(
                ord_row.get::<_, Option<String>>("vm_pool_id").as_deref(),
                Some("pool_ffffffff")
            );

            // 4d2. P1-8 (Round 6 / N5): Race `POST /api/panel/pools/:id/keys` (bind) AND a
            // binding-changing `PATCH /api/panel/api-keys/:id` on `app1` against
            // `DELETE /api/panel/pools/:id?force=1` on `app2` across TWO SEPARATE PG stores ->
            // ZERO deadlocks (no 500s from PG 40P01!), pool cleanly deleted, and key mirror
            // columns (`default_pool_id`, `vm_pool_id`) NEVER dangle to the deleted pool!
            for round in 0..4 {
                let del_pool = format!("pool_d100000{round}");
                let keep_pool = "pool_ffffffff";
                let race_kid = format!("key_p18_force_del_{round}");
                c.execute(
                    "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $4)",
                    &[&del_pool, &format!("del-{round}"), &format!("Del {round}"), &now_iso],
                )
                .await
                .expect("insert disposable pool for force-delete race");
                c.execute(
                    "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, default_pool_id, vm_pool_id, pool_binding_mode, created_at, updated_at) \
                     VALUES ($1, 'fd-orig', $2, 'sk-fdr-', $3, 'active', $4, $4, 'strict_pool', $5, $5)",
                    &[
                        &race_kid,
                        &format!("hmac:fdr-{round}"),
                        &format!("hash-fdr-{round}"),
                        &del_pool,
                        &now_iso,
                    ],
                )
                .await
                .expect("insert key bound to disposable pool");
                c.execute(
                    "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) \
                     VALUES ($1, $2, 1, $3), ($1, $4, 0, $3)",
                    &[&race_kid, &del_pool, &now_iso, &keep_pool],
                )
                .await
                .expect("insert bindings for force-delete race");

                let req_bind = axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/panel/pools/{del_pool}/keys"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({
                            "api_key_id": race_kid,
                            "is_default": true,
                            "pool_binding_mode": "strict_pool"
                        }))
                        .unwrap(),
                    ))
                    .unwrap();
                let req_patch_bind = axum::http::Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/panel/api-keys/{race_kid}"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({
                            "name": format!("fd-patched-{round}"),
                            "pool_binding_mode": "strict_pool",
                            "default_pool_id": del_pool,
                            "allowed_pool_ids": [del_pool, keep_pool],
                        }))
                        .unwrap(),
                    ))
                    .unwrap();
                let req_force_del = axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/panel/pools/{del_pool}?force=1"))
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::empty())
                    .unwrap();

                let (r_bind, r_patch, r_del) = tokio::join!(
                    app1.clone().oneshot(req_bind),
                    app1.clone().oneshot(req_patch_bind),
                    app2.clone().oneshot(req_force_del),
                );
                let s_bind = r_bind.unwrap().status();
                let s_patch = r_patch.unwrap().status();
                let s_del = r_del.unwrap().status();
                assert_eq!(
                    s_del,
                    axum::http::StatusCode::OK,
                    "P1-8 round {round}: force_remove must succeed without deadlock (status={s_del})"
                );
                assert!(
                    s_bind == axum::http::StatusCode::OK
                        || s_bind == axum::http::StatusCode::NOT_FOUND,
                    "P1-8 round {round}: bind racing force_remove must return 200 or 404 (not 500 deadlock/FK), got {s_bind}"
                );
                assert!(
                    s_patch == axum::http::StatusCode::OK
                        || s_patch == axum::http::StatusCode::BAD_REQUEST
                        || s_patch == axum::http::StatusCode::NOT_FOUND,
                    "P1-8 round {round}: binding-changing PATCH racing force_remove must return 200/400/404 (not 500 deadlock/FK), got {s_patch}"
                );
                // Pool MUST be gone, no dangling bindings, and key mirror columns must NOT point to deleted pool!
                assert!(
                    c.query_opt("SELECT id FROM scheduler_pools WHERE id = $1", &[&del_pool])
                        .await
                        .unwrap()
                        .is_none()
                );
                let dangling: i64 = c
                    .query_one(
                        "SELECT COUNT(*)::bigint FROM api_key_pool_bindings WHERE pool_id = $1",
                        &[&del_pool],
                    )
                    .await
                    .unwrap()
                    .get(0);
                assert_eq!(dangling, 0);
                let kr = c
                    .query_one(
                        "SELECT default_pool_id, vm_pool_id FROM api_keys WHERE id = $1",
                        &[&race_kid],
                    )
                    .await
                    .unwrap();
                assert_ne!(
                    kr.get::<_, Option<String>>("default_pool_id").as_deref(),
                    Some(del_pool.as_str()),
                    "default_pool_id must not dangle to deleted pool"
                );
                assert_ne!(
                    kr.get::<_, Option<String>>("vm_pool_id").as_deref(),
                    Some(del_pool.as_str()),
                    "vm_pool_id must not dangle to deleted pool"
                );
            }

            // 4d3. P1-7 (N3): Ordinary `DELETE /api/panel/pools/:id` (NO `force=1`) MUST return
            // 409 conflict when:
            //   (a) a live legacy key references the pool ONLY via `vm_pool_id` (0 bindings);
            //   (b) a concurrent `POST /api/panel/pools/:id/keys` races ordinary `DELETE` on an
            //       initially empty pool (either bind wins -> DELETE returns 409 leaving binding
            //       intact, OR DELETE wins -> bind returns 404; NEVER silently deleting a live bound key!).
            let leg_del_pool = "pool_a1b2c3d4";
            let leg_del_kid = "key_p17_legacy_only";
            c.execute(
                "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                 VALUES ($1, 'leg-del', 'Leg Del', $2, $2)",
                &[&leg_del_pool, &now_iso],
            )
            .await
            .expect("insert pool for P1-7 legacy vm_pool_id test");
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, vm_pool_id, default_pool_id, pool_binding_mode, created_at, updated_at) \
                 VALUES ($1, 'leg-only', 'hmac:leg1', 'sk-leg-', 'hash-leg1', 'active', $2, NULL, 'legacy_scope', $3, $3)",
                &[&leg_del_kid, &leg_del_pool, &now_iso],
            )
            .await
            .expect("insert legacy vm_pool_id-only key");
            let req_ord_del = axum::http::Request::builder()
                .method("DELETE")
                .uri(format!("/api/panel/pools/{leg_del_pool}"))
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp_ord_del = app1.clone().oneshot(req_ord_del).await.unwrap();
            assert_eq!(
                resp_ord_del.status(),
                axum::http::StatusCode::CONFLICT,
                "P1-7/N3: ordinary DELETE must return 409 when legacy key references pool via vm_pool_id"
            );
            assert!(
                c.query_opt("SELECT id FROM scheduler_pools WHERE id = $1", &[&leg_del_pool])
                    .await
                    .unwrap()
                    .is_some(),
                "P1-7/N3: pool must remain intact after 409 conflict"
            );
            let leg_still: Option<String> = c
                .query_one("SELECT vm_pool_id FROM api_keys WHERE id = $1", &[&leg_del_kid])
                .await
                .unwrap()
                .get("vm_pool_id");
            assert_eq!(leg_still.as_deref(), Some(leg_del_pool));

            // P1-7b: Race ordinary `DELETE /api/panel/pools/:id` on `app2` against `POST /pools/:id/keys`
            // on `app1` on initially empty pools across 6 rounds: NEVER silently remove a bound key!
            for round in 0..6 {
                let rpool = format!("pool_e100000{round}");
                let rkid = format!("key_p17_race_{round}");
                c.execute(
                    "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                     VALUES ($1, $2, $3, $4, $4)",
                    &[&rpool, &format!("p17-r-{round}"), &format!("P17 R {round}"), &now_iso],
                )
                .await
                .unwrap();
                c.execute(
                    "INSERT INTO api_keys (id, name, key, key_prefix, key_hash, status, pool_binding_mode, created_at, updated_at) \
                     VALUES ($1, 'p17-r', $2, 'sk-p17-', $3, 'active', 'legacy_scope', $4, $4)",
                    &[&rkid, &format!("hmac:p17-{round}"), &format!("hash-p17-{round}"), &now_iso],
                )
                .await
                .unwrap();

                let req_b = axum::http::Request::builder()
                    .method("POST")
                    .uri(format!("/api/panel/pools/{rpool}/keys"))
                    .header("content-type", "application/json")
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::from(
                        serde_json::to_vec(&json!({
                            "api_key_id": rkid,
                            "is_default": true,
                            "pool_binding_mode": "strict_pool"
                        }))
                        .unwrap(),
                    ))
                    .unwrap();
                let req_d = axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/panel/pools/{rpool}"))
                    .header("authorization", "Bearer test-master-secret")
                    .body(axum::body::Body::empty())
                    .unwrap();
                let (rb, rd) = tokio::join!(app1.clone().oneshot(req_b), app2.clone().oneshot(req_d));
                let sb = rb.unwrap().status();
                let sd = rd.unwrap().status();
                let pool_alive = c
                    .query_opt("SELECT id FROM scheduler_pools WHERE id = $1", &[&rpool])
                    .await
                    .unwrap()
                    .is_some();
                let binding_count: i64 = c
                    .query_one(
                        "SELECT COUNT(*)::bigint FROM api_key_pool_bindings WHERE api_key_id = $1 AND pool_id = $2",
                        &[&rkid, &rpool],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if sb == axum::http::StatusCode::OK {
                    assert_eq!(
                        sd,
                        axum::http::StatusCode::CONFLICT,
                        "P1-7/N3 round {round}: when bind succeeded, ordinary DELETE MUST return 409 (got {sd})"
                    );
                    assert!(pool_alive, "pool must survive after 409");
                    assert_eq!(binding_count, 1, "bound key must survive intact");
                } else {
                    assert_eq!(
                        sd,
                        axum::http::StatusCode::OK,
                        "P1-7/N3 round {round}: when bind did not win, ordinary DELETE must succeed"
                    );
                    assert_eq!(
                        sb,
                        axum::http::StatusCode::NOT_FOUND,
                        "P1-7/N3 round {round}: bind after delete must return 404 (got {sb})"
                    );
                    assert!(!pool_alive);
                    assert_eq!(binding_count, 0);
                }
            }

            // 4d4. P1-8 (N4): Migrate a legacy `vm_pool_id`-only key (no binding rows,
            // `default_pool_id = NULL`) from `pool_a1b2c3d4` to a scheduler-only target pool
            // `sched-pool-b` (outside `pool_[a-f0-9]{8}`!) and verify BOTH PG rows AND real
            // `gateway_store::auth::pg` effective pool resolution resolve cleanly to `sched-pool-b`!
            let sched_only_target = "sched-pool-b";
            c.execute(
                "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                 VALUES ($1, 'sched-pool-b', 'Scheduler Only B', $2, $2)",
                &[&sched_only_target, &now_iso],
            )
            .await
            .expect("insert scheduler-only target pool B");
            // Give `leg_del_kid` a real HMAC-hashed API key so `gw.auth.authenticate_api_key`
            // loads it through `crates/gateway/gateway-store/src/auth/pg.rs`!
            let raw_mig_key = "sk-p18-migrate-legacy-key-test";
            let mig_hash = gw.auth.hash_api_key(raw_mig_key);
            c.execute(
                "UPDATE api_keys SET key_hash = $1 WHERE id = $2",
                &[&mig_hash, &leg_del_kid],
            )
            .await
            .unwrap();

            let req_mig = axum::http::Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/panel/pools/{leg_del_pool}?migrate_to_pool_id={sched_only_target}"
                ))
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp_mig = app1.clone().oneshot(req_mig).await.unwrap();
            assert_eq!(
                resp_mig.status(),
                axum::http::StatusCode::OK,
                "P1-8/N4: migrating legacy vm_pool_id-only key to scheduler-only target pool must succeed"
            );

            // Use `gw2` (fresh second GatewayStore without stale L1 cache) to resolve through
            // `crates/gateway/gateway-store/src/auth/pg.rs::load_api_key_pg`!
            let auth_rec =
                gateway_store::AuthStore::authenticate_api_key(gw2.auth.as_ref(), raw_mig_key)
                    .await
                    .expect("authenticate migrated legacy key via auth/pg.rs")
                    .expect("migrated legacy key must resolve");
            let eff_default = auth_rec
                .tier_policy
                .as_ref()
                .and_then(|tp| tp.get("default_pool_id"))
                .and_then(Value::as_str);
            assert_eq!(
                eff_default,
                Some(sched_only_target),
                "P1-8/N4: auth/pg.rs effective default_pool_id must resolve to scheduler-only target {sched_only_target}, got {auth_rec:?}"
            );
            assert!(
                auth_rec
                    .allowed_pool_ids
                    .iter()
                    .any(|p| p.as_str() == sched_only_target),
                "P1-8/N4: auth/pg.rs effective allowed_pool_ids must include {sched_only_target}, got {:?}",
                auth_rec.allowed_pool_ids
            );

            // 4d5. Round 8 P1-8 (N4): Gemini pool migration MUST respect `group_type`:
            // (a) Gemini key with ONLY legacy `vm_pool_id = A` (no explicit binding) must NOT
            //     receive a spurious scheduler binding to `B`, must clear dangling `vm_pool_id`,
            //     and must resolve to NO scheduler pool via real `auth/pg.rs`!
            // (b) Gemini key WITH an explicit scheduler binding to `A` migrates its scheduler
            //     binding + `default_pool_id` to `B`, clears dangling `vm_pool_id = A` (if set),
            //     and resolves to `B` via real `auth/pg.rs`!
            let gem_src_pool = "pool_2222bbbb";
            let gem_dst_pool = "sched-pool-gem-b";
            c.execute(
                "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                 VALUES ($1, 'gem-src', 'Gem Src A', $3, $3), ($2, 'gem-dst', 'Gem Dst B', $3, $3)",
                &[&gem_src_pool, &gem_dst_pool, &now_iso],
            )
            .await
            .unwrap();
            let raw_gem_legacy = "sk-r8-gemini-legacy-only-test";
            let hash_gem_legacy = gw.auth.hash_api_key(raw_gem_legacy);
            let gem_legacy_kid = "ak-r8-gem-legacy-only";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, status, group_type, vm_pool_id, default_pool_id, created_at) \
                 VALUES ($1, 'gem-legacy-only', $2, $3, 'sk-r8-gl', 'active', 'gemini', $4, NULL, $5)",
                &[
                    &gem_legacy_kid,
                    &raw_gem_legacy,
                    &hash_gem_legacy,
                    &gem_src_pool,
                    &now_iso,
                ],
            )
            .await
            .unwrap();
            let raw_gem_bound = "sk-r8-gemini-explicit-bound-test";
            let hash_gem_bound = gw.auth.hash_api_key(raw_gem_bound);
            let gem_bound_kid = "ak-r8-gem-explicit-bound";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, status, group_type, vm_pool_id, default_pool_id, created_at) \
                 VALUES ($1, 'gem-explicit-bound', $2, $3, 'sk-r8-gb', 'active', 'gemini', $4, $4, $5)",
                &[
                    &gem_bound_kid,
                    &raw_gem_bound,
                    &hash_gem_bound,
                    &gem_src_pool,
                    &now_iso,
                ],
            )
            .await
            .unwrap();
            c.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) \
                 VALUES ($1, $2, 1, $3)",
                &[&gem_bound_kid, &gem_src_pool, &now_iso],
            )
            .await
            .unwrap();

            let req_gem_mig = axum::http::Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/panel/pools/{gem_src_pool}?migrate_to_pool_id={gem_dst_pool}"
                ))
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp_gem_mig = app1.clone().oneshot(req_gem_mig).await.unwrap();
            assert_eq!(
                resp_gem_mig.status(),
                axum::http::StatusCode::OK,
                "P1-8/N4: Gemini pool migration A->B must succeed"
            );

            // Verify (a) Gemini legacy-only row: NO binding to B, vm_pool_id cleared, default_pool_id NULL,
            // and real `auth/pg.rs` resolves NO effective scheduler pool!
            let gl_row = c
                .query_one(
                    "SELECT default_pool_id, vm_pool_id FROM api_keys WHERE id = $1",
                    &[&gem_legacy_kid],
                )
                .await
                .unwrap();
            assert_eq!(gl_row.get::<_, Option<String>>("default_pool_id"), None);
            assert_eq!(
                gl_row.get::<_, Option<String>>("vm_pool_id"),
                None,
                "P1-8/N4: Gemini legacy-only vm_pool_id must not dangle at deleted source pool A"
            );
            let gl_binds: i64 = c
                .query_one(
                    "SELECT COUNT(*)::bigint FROM api_key_pool_bindings WHERE api_key_id = $1",
                    &[&gem_legacy_kid],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(
                gl_binds, 0,
                "P1-8/N4: Gemini legacy-only key must NOT receive a spurious scheduler binding to B"
            );
            let gl_auth = gateway_store::AuthStore::authenticate_api_key(
                gw2.auth.as_ref(),
                raw_gem_legacy,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                gl_auth
                    .tier_policy
                    .as_ref()
                    .and_then(|tp| tp.get("default_pool_id"))
                    .and_then(Value::as_str),
                None,
                "P1-8/N4: Gemini legacy-only key must keep None effective default_pool_id"
            );
            assert!(
                gl_auth.allowed_pool_ids.is_empty(),
                "P1-8/N4: Gemini legacy-only key must keep empty allowed_pool_ids, got {:?}",
                gl_auth.allowed_pool_ids
            );

            // Verify (b) Gemini explicitly-bound row: migrated binding to B, default_pool_id = B,
            // dangling vm_pool_id = A cleared, and real `auth/pg.rs` resolves B!
            let gb_row = c
                .query_one(
                    "SELECT default_pool_id, vm_pool_id FROM api_keys WHERE id = $1",
                    &[&gem_bound_kid],
                )
                .await
                .unwrap();
            assert_eq!(
                gb_row.get::<_, Option<String>>("default_pool_id").as_deref(),
                Some(gem_dst_pool)
            );
            assert_eq!(
                gb_row.get::<_, Option<String>>("vm_pool_id"),
                None,
                "P1-8/N4: Gemini explicitly-bound key must not leave dangling vm_pool_id = A"
            );
            let gb_auth = gateway_store::AuthStore::authenticate_api_key(
                gw2.auth.as_ref(),
                raw_gem_bound,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                gb_auth
                    .tier_policy
                    .as_ref()
                    .and_then(|tp| tp.get("default_pool_id"))
                    .and_then(Value::as_str),
                Some(gem_dst_pool),
                "P1-8/N4: Gemini explicitly-bound key must resolve default_pool_id = B"
            );
            assert!(
                gb_auth
                    .allowed_pool_ids
                    .iter()
                    .any(|p| p.as_str() == gem_dst_pool),
                "P1-8/N4: Gemini explicitly-bound key must include B in allowed_pool_ids"
            );

            // 4d6. Round 9 P2-3 (N4): Mixed-case `group_type = 'Gemini'` with explicit default
            // binding `A`, UNRELATED legacy pointer `C` (`pool_cccccccc`), migrating to a
            // legacy-shaped destination `B` (`pool_bbbbbbbb`) MUST preserve `vm_pool_id = C`!
            let gem_mc_src = "pool_aa991111";
            let gem_mc_dst = "pool_bb992222";
            let gem_mc_unrelated = "pool_cc993333";
            c.execute(
                "INSERT INTO scheduler_pools (id, slug, name, created_at, updated_at) \
                 VALUES ($1, 'gem-mc-src', 'Gem MC Src', $3, $3), ($2, 'gem-mc-dst', 'Gem MC Dst', $3, $3)",
                &[&gem_mc_src, &gem_mc_dst, &now_iso],
            )
            .await
            .unwrap();
            let raw_gem_mc = "sk-r9-gemini-mixed-case-test";
            let hash_gem_mc = gw.auth.hash_api_key(raw_gem_mc);
            let gem_mc_kid = "ak-r9-gem-mixed-case";
            c.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, key_prefix, status, group_type, vm_pool_id, default_pool_id, created_at) \
                 VALUES ($1, 'gem-mixed-case', $2, $3, 'sk-r9-gm', 'active', 'Gemini', $4, $5, $6)",
                &[
                    &gem_mc_kid,
                    &raw_gem_mc,
                    &hash_gem_mc,
                    &gem_mc_unrelated,
                    &gem_mc_src,
                    &now_iso,
                ],
            )
            .await
            .unwrap();
            c.execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default, created_at) \
                 VALUES ($1, $2, 1, $3)",
                &[&gem_mc_kid, &gem_mc_src, &now_iso],
            )
            .await
            .unwrap();
            let req_gem_mc = axum::http::Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/panel/pools/{gem_mc_src}?migrate_to_pool_id={gem_mc_dst}"
                ))
                .header("authorization", "Bearer test-master-secret")
                .body(axum::body::Body::empty())
                .unwrap();
            let resp_gem_mc = app1.clone().oneshot(req_gem_mc).await.unwrap();
            assert_eq!(resp_gem_mc.status(), axum::http::StatusCode::OK);
            let gmc_row = c
                .query_one(
                    "SELECT default_pool_id, vm_pool_id FROM api_keys WHERE id = $1",
                    &[&gem_mc_kid],
                )
                .await
                .unwrap();
            assert_eq!(
                gmc_row.get::<_, Option<String>>("default_pool_id").as_deref(),
                Some(gem_mc_dst),
                "P2-3/N4: mixed-case 'Gemini' default_pool_id must migrate to B"
            );
            assert_eq!(
                gmc_row.get::<_, Option<String>>("vm_pool_id").as_deref(),
                Some(gem_mc_unrelated),
                "P2-3/N4: mixed-case 'Gemini' unrelated legacy vm_pool_id=C must NOT be rewritten to B!"
            );
            let gmc_auth = gateway_store::AuthStore::authenticate_api_key(
                gw2.auth.as_ref(),
                raw_gem_mc,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                gmc_auth
                    .tier_policy
                    .as_ref()
                    .and_then(|tp| tp.get("default_pool_id"))
                    .and_then(Value::as_str),
                Some(gem_mc_dst)
            );

            // 4e. P1-4 (P1-9 / N5): D3 producer-consumer alignment + exact scanned raw_value
            // compare-and-delete + file removal error propagation!
            let d3_file_item = json!({
                "check": "D3",
                "id": "vm-orphan-old",
                "source": "file",
                "kind": "active_vm_file",
            });
            let d3_setting_a = json!({
                "check": "D3",
                "id": "vm-orphan-old",
                "source": "pg_setting",
                "kind": "active_vm_setting",
                "setting_key": "active_vm:default",
                "raw_value": "{\"active_vm\":\"vm-orphan-old\",\"v\":1}",
            });
            let d3_setting_b = json!({
                "check": "D3",
                "id": "vm-orphan-old",
                "source": "pg_setting",
                "kind": "active_vm_setting",
                "setting_key": "active_vm:u1",
                "raw_value": "\"vm-orphan-old\"",
            });
            let empty_db_rows = std::collections::HashSet::new();
            assert!(
                vm2_afo::slot_reconciler::fixable_item(&d3_file_item, &empty_db_rows),
                "P1-4: fixable_item must accept emitted kind=active_vm_file"
            );
            assert!(
                vm2_afo::slot_reconciler::fixable_item(&d3_setting_a, &empty_db_rows),
                "P1-4: fixable_item must accept emitted kind=active_vm_setting"
            );
            assert_ne!(
                vm2_afo::slot_reconciler::SlotReconciler::item_key(&d3_setting_a),
                vm2_afo::slot_reconciler::SlotReconciler::item_key(&d3_setting_b),
                "P1-4: item_key must distinguish D3 items by setting_key"
            );

            // Seed PG `active_vm:default` with raw JSON v2 (same target `vm-orphan-old`, different raw JSON!)
            let raw_v1 = r#"{"active_vm":"vm-orphan-old","v":1}"#;
            let raw_v2 = r#"{"active_vm":"vm-orphan-old","v":2}"#;
            c.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ('active_vm:default', $1, $2) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                &[&raw_v2, &now_iso],
            )
            .await
            .expect("insert PG active_vm:default");
            // Same target, DIFFERENT raw value (v1 scanned vs v2 live) -> MUST NOT delete!
            let skipped_same_target = d3_delete_pg_setting_if_matches(
                &store,
                "active_vm:default",
                "vm-orphan-old",
                raw_v1,
            )
            .await
            .expect("d3 compare-and-delete when raw value changed with same target");
            assert!(
                !skipped_same_target,
                "P1-4: D3 must reject same-target raw value change instead of deleting freshly read raw value"
            );
            let still_v2: String = c
                .query_one("SELECT value FROM settings WHERE key = 'active_vm:default'", &[])
                .await
                .expect("active_vm:default v2 must still exist")
                .get("value");
            assert_eq!(still_v2, raw_v2);

            // Exact matching raw value -> deleted!
            let deleted = d3_delete_pg_setting_if_matches(
                &store,
                "active_vm:default",
                "vm-orphan-old",
                raw_v2,
            )
            .await
            .expect("d3 compare-and-delete when exact raw value matches");
            assert!(deleted, "P1-4: matching scanned exact raw value must be deleted");
            assert!(
                c.query_opt("SELECT value FROM settings WHERE key = 'active_vm:default'", &[])
                    .await
                    .unwrap()
                    .is_none()
            );

            // P2-2 (N6): Literal `active_vm:` prefix matching — near-match `activeXvm:default`
            // (which SQL `LIKE 'active_vm:%'` would wrongly match!) MUST be ignored by BOTH the
            // scan SQL query AND `d3_delete_pg_setting_if_matches`!
            c.execute(
                "INSERT INTO settings (key, value, updated_at) VALUES ('activeXvm:default', '\"vm-orphan-old\"', $1) \
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
                &[&now_iso],
            )
            .await
            .expect("insert near-match activeXvm:default");
            let near_rows = c
                .query(
                    "SELECT key FROM settings WHERE starts_with(key, 'active_vm:') OR key = 'active_vm'",
                    &[],
                )
                .await
                .expect("query literal active_vm prefix");
            assert!(
                !near_rows
                    .iter()
                    .any(|r| r.get::<_, String>("key") == "activeXvm:default"),
                "P2-2/N6: SQL starts_with must NOT match near-match key activeXvm:default"
            );
            let near_err = d3_delete_pg_setting_if_matches(
                &store,
                "activeXvm:default",
                "vm-orphan-old",
                "\"vm-orphan-old\"",
            )
            .await
            .expect_err("P2-2/N6: delete helper must reject non-active_vm namespace");
            assert!(near_err.contains("d3_invalid_setting_namespace"));
            assert!(
                c.query_opt("SELECT value FROM settings WHERE key = 'activeXvm:default'", &[])
                    .await
                    .unwrap()
                    .is_some(),
                "near-match setting activeXvm:default must remain untouched in PG"
            );

            // File removal error propagation + P1-6 (N2) concurrent activation pointer-lock race!
            let d3_err_root = std::env::temp_dir().join(format!(
                "vm2-d3-rm-err-{}-{}",
                std::process::id(),
                now_ms()
            ));
            let active_json = d3_err_root.join("vms/active.json");
            std::fs::create_dir_all(d3_err_root.join("vms")).unwrap();
            std::fs::write(&active_json, r#"{"active_vm":"vm-orphan-old"}"#).unwrap();
            // Hold the shared `active.json` pointer lock (simulating concurrent `POST /activate`),
            // spawn D3 cleanup for `"vm-orphan-old"`, switch `active.json` to `"vm-live-activated"`
            // inside the lock, then release -> D3 MUST skip cleanly and preserve `"vm-live-activated"`!
            let active_str = active_json.to_string_lossy().into_owned();
            let root_for_d3 = d3_err_root.clone();
            let (tx_locked, rx_locked) = std::sync::mpsc::channel();
            let (tx_release, rx_release) = std::sync::mpsc::channel();
            let activator_thread = std::thread::spawn(move || {
                vm2_slot::vm_file::with_active_pointer_lock(&active_str, |p| {
                    let _ = tx_locked.send(());
                    let _ = rx_release.recv();
                    vm2_slot::vm_file::write_atomic_text(
                        &p.to_string_lossy(),
                        r#"{"active_vm":"vm-live-activated"}"#,
                        None,
                    )
                    .unwrap();
                })
                .unwrap();
            });
            rx_locked.recv().unwrap();
            let cleared_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let cleared_ref = Arc::clone(&cleared_flag);
            let d3_thread = std::thread::spawn(move || {
                d3_remove_active_vm_file_if_matches(
                    &root_for_d3,
                    "vm-orphan-old",
                    r#"{"active_vm":"vm-orphan-old"}"#,
                    || Ok(false),
                    move || {
                        cleared_ref.store(true, std::sync::atomic::Ordering::Release);
                    },
                )
            });
            std::thread::sleep(std::time::Duration::from_millis(40));
            assert!(
                !d3_thread.is_finished(),
                "P1-6/N2: D3 active_vm_file cleanup must block on shared pointer lock during activation"
            );
            let _ = tx_release.send(());
            activator_thread.join().unwrap();
            let d3_removed = d3_thread.join().unwrap().expect("d3 cleanup ok");
            assert!(
                !d3_removed,
                "P1-6/N2: D3 must skip removal after concurrent activation switched active.json"
            );
            assert!(
                !cleared_flag.load(std::sync::atomic::Ordering::Acquire),
                "P1-6/N2: D3 must NOT clear runtime active state after concurrent activation"
            );
            assert_eq!(
                crate::cp_wire::panel::active_vm_id(&d3_err_root).as_deref(),
                Some("vm-live-activated"),
                "P1-6/N2: newly activated live slot pointer must remain intact"
            );

            // Round 8 P1-5 + Round 9 P2-1: Same-ID recreation racing D3 — single-read snapshot,
            // required `raw_value` (empty rejected!), updated pointer version, and slot presence
            // recheck inside lock ALL preserve the live pointer!
            let rec_raw = r#"{"active_vm":"vm-recreated","updated_at":"2026-01-01T12:00:05Z"}"#;
            std::fs::write(&active_json, rec_raw).unwrap();
            assert_eq!(
                read_active_vm_file_snapshot(&d3_err_root),
                Some(("vm-recreated".to_owned(), rec_raw.to_owned())),
                "P2-1: single atomic read must return both active_vm ID and exact raw content"
            );
            assert!(
                d3_remove_active_vm_file_if_matches(
                    &d3_err_root,
                    "vm-recreated",
                    "",
                    || Ok(false),
                    || panic!("must not clear without raw_value"),
                )
                .is_err(),
                "P2-1: missing/empty raw_value must fail closed"
            );
            let same_id_ver_mismatch = d3_remove_active_vm_file_if_matches(
                &d3_err_root,
                "vm-recreated",
                r#"{"active_vm":"vm-recreated","updated_at":"2026-01-01T11:00:00Z"}"#,
                || Ok(false),
                || panic!("must not clear when pointer version changed"),
            )
            .unwrap();
            assert!(
                !same_id_ver_mismatch,
                "P1-5: same-ID recreation with newer pointer version must NOT be deleted by D3"
            );
            let same_id_recreated = d3_remove_active_vm_file_if_matches(
                &d3_err_root,
                "vm-recreated",
                rec_raw,
                || Ok(true),
                || panic!("must not clear when slot exists inside lock"),
            )
            .unwrap();
            assert!(
                !same_id_recreated,
                "P1-5: same-ID recreation existing inside lock must NOT be deleted by D3"
            );
            assert_eq!(
                crate::cp_wire::panel::active_vm_id(&d3_err_root).as_deref(),
                Some("vm-recreated")
            );

            // Round 10 P2-3 (N3): Alias-only `{"vm_id":"vm-alias-gone"}` passes BOTH single-read
            // scan (`read_active_vm_file_snapshot`) AND locked repair (`d3_remove_active_vm_file_if_matches`)
            // end-to-end without falsely returning `active_vm_moved`!
            let alias_raw = r#"{"vm_id":"vm-alias-gone"}"#;
            std::fs::write(&active_json, alias_raw).unwrap();
            let (alias_id, scanned_raw) = read_active_vm_file_snapshot(&d3_err_root)
                .expect("P2-3: alias-only active.json must scan cleanly");
            assert_eq!(alias_id, "vm-alias-gone");
            assert_eq!(scanned_raw, alias_raw);
            let alias_cleared = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let alias_cleared_ref = Arc::clone(&alias_cleared);
            let alias_removed = d3_remove_active_vm_file_if_matches(
                &d3_err_root,
                &alias_id,
                &scanned_raw,
                || Ok(false),
                move || alias_cleared_ref.store(true, std::sync::atomic::Ordering::Release),
            )
            .unwrap();
            assert!(
                alias_removed,
                "P2-3: alias-only active.json must be removed by D3 repair using shared parser"
            );
            assert!(alias_cleared.load(std::sync::atomic::Ordering::Acquire));
            assert!(!active_json.exists());

            // Round 8 P1-7 (N3): `extract_verified_b4_identities` ignores explicit JSON `null`
            // top-level fields so nested `runtime.container_id` and `created_at` are preserved,
            // and rejects conflicting non-empty identities!
            let n3_doc = json!({
                "vm": {
                    "id": "vm-n3-b4",
                    "container_id": null,
                    "slot_generation": null,
                    "created_at": "2026-01-01T10:00:00Z",
                    "runtime": { "container_id": "ctr-nested-n3-xyz" }
                }
            });
            let n3_dr = json!({
                "node_id": "node-1",
                "container_id": null,
                "slot_generation": null
            })
            .as_object()
            .unwrap()
            .clone();
            let (ext_cid, ext_gen) = extract_verified_b4_identities(&n3_doc, &n3_dr).unwrap();
            assert_eq!(ext_cid.as_deref(), Some("ctr-nested-n3-xyz"));
            assert_eq!(ext_gen.as_deref(), Some("2026-01-01T10:00:00Z"));

            let conflict_dr = json!({
                "node_id": "node-1",
                "container_id": "ctr-other-conflict"
            })
            .as_object()
            .unwrap()
            .clone();
            let conflict_err = extract_verified_b4_identities(&n3_doc, &conflict_dr).unwrap_err();
            assert!(
                conflict_err.contains("b4_archive_container_id_conflict"),
                "P1-7/N3: conflicting container_id must be rejected: {conflict_err}"
            );
            // Also verify unlink error propagation when `active.json` is an unreadable/non-empty dir!
            let d3_dir_root = d3_err_root.join("errcase");
            std::fs::create_dir_all(d3_dir_root.join("vms/active.json/nested")).unwrap();
            // Make `active_vm_id` mismatch test vs real `remove_file` error: verify error propagation directly.
            let active_dir_path = d3_dir_root.join("vms/active.json");
            assert!(std::fs::remove_file(&active_dir_path).is_err());
            let _ = std::fs::remove_dir_all(&d3_err_root);

            // 4f. P1-3 (P1-C): Legacy Node archive with ISO `retired_at` only (no `retired_at_ms`).
            let legacy_doc = json!({ "retired_at": "2026-01-01T12:00:00Z" });
            let empty_dr = serde_json::Map::new();
            assert_eq!(
                parse_archive_retired_at_ms(&legacy_doc, &empty_dr),
                vm2_slot::lifecycle::parse_iso_ms("2026-01-01T12:00:00Z")
            );

            // 5. P1-12: Post-commit `apikey:auth:` invalidation fires immediately on key delete
            // EVEN WHEN the runtime refresh hook returns an error (HTTP 500)!
            let seen_prefixes = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
            {
                let sink = Arc::clone(&seen_prefixes);
                store.cache().register_listener(move |prefixes, _| {
                    sink.lock().extend(prefixes.iter().cloned());
                });
            }
            let failing_hook: vm2_afo::afo_key_meta::AfoMetaChangeHook =
                Arc::new(|| Box::pin(async { Err("forced_refresh_failure".to_owned()) }));
            let failing_meta_store = vm2_afo::afo_key_meta::AfoKeyMetaStore::new(
                Arc::new(vm2_panel::store::MemorySettings::default()),
                Some(failing_hook),
            );
            assert!(store.api_keys().remove(kid).await.expect("delete key"));
            let del_err = failing_meta_store
                .finish_pg_mutation(&store, true)
                .await
                .expect_err("forced refresh failure must surface as Err");
            assert!(del_err.to_string().contains("forced_refresh_failure"));
            {
                let got = seen_prefixes.lock();
                assert!(
                    got.iter().any(|p| p == "apikey:auth:" || p == "apikey:"),
                    "P1-12: apikey:auth: must be invalidated immediately on delete commit even if refresh fails; saw: {got:?}"
                );
            }

            // 6. P2-4 + P1-12: Monotonic PG `GREATEST` revoke-all never regresses AND invalidates
            // `entity:setting:pool_share.not_before` in cache!
            seen_prefixes.lock().clear();
            let base_ts = now_ms() + 100_000;
            let t_high = base_ts + 50_000;
            let t_low = base_ts + 10_000;
            let c_high = vm2_afo::pool_share::persist_monotonic_not_before(&panel_state, t_high)
                .await
                .expect("persist t_high");
            assert!(c_high >= t_high);
            {
                let got = seen_prefixes.lock();
                assert!(
                    got.iter()
                        .any(|p| p.contains("entity:setting:") || p.contains("pool_share.not_before")),
                    "P1-12: revoke-all raw SQL must invalidate settings cache; saw: {got:?}"
                );
            }
            let c_low = vm2_afo::pool_share::persist_monotonic_not_before(&panel_state, t_low)
                .await
                .expect("persist out-of-order t_low");
            assert_eq!(
                c_low, c_high,
                "out-of-order older revoke-all must NOT regress committed not_before"
            );
        })
        .catch_unwind()
        .await;

        // P2-1: Guaranteed teardown that surfaces connect / DROP SCHEMA / leftover-schema errors
        // loudly (while preserving any original test-body panic).
        let teardown_res: Result<(), String> = async {
            let admin_c = admin_store
                .db()
                .heavy()
                .await
                .map_err(|e| format!("teardown connect failed for schema {schema}: {e}"))?;
            admin_c
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await
                .map_err(|e| format!("teardown DROP SCHEMA failed for {schema}: {e}"))?;
            let remaining: i64 = admin_c
                .query_one(
                    "SELECT COUNT(*)::bigint FROM information_schema.schemata WHERE schema_name = $1",
                    &[&schema],
                )
                .await
                .map_err(|e| format!("teardown verify query failed for {schema}: {e}"))?
                .get(0);
            if remaining != 0 {
                return Err(format!("teardown left schema {schema} behind (count={remaining})"));
            }
            Ok(())
        }
        .await;
        if let Err(payload) = body_res {
            if let Err(te) = teardown_res {
                eprintln!("[p2-1 teardown error after test panic] {te}");
            }
            std::panic::resume_unwind(payload);
        }
        teardown_res.expect("P2-1: isolated PG18 schema teardown must succeed cleanly");
    }

    fn r25_tmp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "r25-{tag}-{}-{}",
            std::process::id(),
            vm2_jscompat::time::now_millis()
        ));
        std::fs::create_dir_all(dir.join("vms")).unwrap();
        dir
    }

    /// R25 P2-3: the collector reads slot records as strictly as every other slot reader: a
    /// non-object, id-less or id-mismatched record is an error (never a synthesized or silently
    /// dropped slot), so the scan is unsafe for fixes and the egress live set is not complete.
    #[test]
    fn r25_p2_3_malformed_slot_records_are_collect_errors_and_block_the_live_set() {
        let root = r25_tmp("files");
        let vms = root.join("vms");
        std::fs::write(
            vms.join("vm-ok.json"),
            r#"{"id":"vm-ok","status":"running"}"#,
        )
        .unwrap();
        std::fs::write(vms.join("vm-noid.json"), r#"{"status":"running"}"#).unwrap();
        std::fs::write(vms.join("vm-a.json"), r#"{"id":"vm-b"}"#).unwrap();
        std::fs::write(vms.join("vm-arr.json"), "[1,2]").unwrap();
        std::fs::write(vms.join("vm-bad.json"), "{not json").unwrap();
        std::fs::write(vms.join("active.json"), r#"{"vm_id":"vm-alias"}"#).unwrap();
        let files = inventory_read_slot_files(&root);
        let ids: Vec<&str> = files["vms"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["id"].as_str())
            .collect();
        assert_eq!(ids, vec!["vm-ok"], "only the well-formed record is a slot");
        let errors = files["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 4, "{errors:?}");
        for name in ["vm-noid.json", "vm-a.json", "vm-arr.json", "vm-bad.json"] {
            assert!(
                errors.iter().any(|e| e.as_str().unwrap().starts_with(name)),
                "{name} not reported: {errors:?}"
            );
        }
        // The legacy `vm_id` alias of `active.json` is read like the repair reads it.
        assert_eq!(files["active"], json!("vm-alias"));
        assert_eq!(
            egress_live_set(&files, &[json!({ "id": "px-1" })]),
            Err("slot_files"),
            "a partial slot list must not be a complete live set"
        );
        std::fs::remove_file(vms.join("vm-noid.json")).unwrap();
        std::fs::remove_file(vms.join("vm-a.json")).unwrap();
        std::fs::remove_file(vms.join("vm-arr.json")).unwrap();
        std::fs::remove_file(vms.join("vm-bad.json")).unwrap();
        let clean = inventory_read_slot_files(&root);
        let live = egress_live_set(&clean, &[json!({ "id": "px-1" })]).expect("complete");
        assert!(live.complete);
        assert_eq!(live.vm_ids, vec!["vm-ok".to_owned()]);
        assert_eq!(live.proxy_ids, vec!["px-1".to_owned()]);

        let missing = inventory_read_slot_files(&root.join("nope"));
        assert!(missing["vms"].is_null());
        assert_eq!(egress_live_set(&missing, &[]), Err("slot_files"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// R25 P2-4: `snap.activeVm` and the scoped pointers go through the repair's parsers, so a
    /// raw (non-JSON) id, an object setting and the file's `vm_id` alias are all judged by their
    /// slot id, and every pointer item keeps the exact raw text for compare-and-delete.
    #[test]
    fn r25_p2_4_active_vm_pointers_use_the_shared_parsers() {
        for (raw, want) in [
            ("\"vm-1\"", Some("vm-1")),
            ("vm-raw", Some("vm-raw")),
            ("{\"active_vm\":\"vm-2\"}", Some("vm-2")),
            ("{\"vm_id\":\"vm-3\"}", Some("vm-3")),
            ("{\"other\":1}", None),
            ("null", None),
            ("\"\"", None),
            ("  ", None),
        ] {
            assert_eq!(active_vm_setting_pointer(raw).as_deref(), want, "{raw}");
            if let Some(w) = want {
                assert_eq!(parse_active_vm_setting_target(raw), w, "{raw}");
            }
        }
        let files = json!({ "active": "vm-file" });
        let settings = json!({ "active_vm": "{\"vm_id\":\"vm-obj\"}" });
        let av = inventory_active_vm(&files, Some(&settings));
        assert_eq!(av, json!({ "file": "vm-file", "settings": "vm-obj" }));
        assert_eq!(
            inventory_active_vm(&files, Some(&json!({ "active_vm": "raw-id" })))["settings"],
            json!("raw-id")
        );
        assert_eq!(
            inventory_active_vm(&files, None),
            json!({ "file": "vm-file" })
        );

        // buildInventory + attach_fixer_fields: the global setting and the file pointer.
        let snap = json!({
            "vms": [], "db": { "settings": settings },
            "activeVm": av, "testSchedules": [], "gemini": { "prefs": {} },
        });
        let report = vm2_afo::slot_inventory::build_inventory(&snap, 0, false);
        let kinds: Vec<&str> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|it| it["check"] == json!("D3"))
            .filter_map(|it| it["kind"].as_str())
            .collect();
        assert!(kinds.contains(&"active_vm:file") && kinds.contains(&"active_vm:settings"));

        let scoped = scoped_active_vm_items(
            &json!({
                "active_vm": "\"vm-global\"",
                "active_vm:a": "vm-a-raw",
                "active_vm:b": "{\"active_vm\":\"vm-b\"}",
                "active_vm:c": "\"gemini-x\"",
                "active_vm:d": "{\"other\":1}",
                "vm_test_schedule:x": "{}",
            }),
            Some(&vec![]),
        );
        let keys: Vec<&str> = scoped
            .iter()
            .filter_map(|it| it["setting_key"].as_str())
            .collect();
        assert_eq!(keys, vec!["active_vm:a", "active_vm:b"]);
        assert_eq!(scoped[0]["raw_value"], json!("vm-a-raw"));
        assert_eq!(scoped[1]["raw_value"], json!("{\"active_vm\":\"vm-b\"}"));
        assert!(scoped_active_vm_items(&json!({ "active_vm:a": "x" }), None).is_empty());
    }

    #[test]
    fn r26_p2_5_queued_socket_discovery_spends_the_host_budget() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, held) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || held.recv());
            let dir = std::env::temp_dir().join("vm2-r26-missing-sockets");
            let local = vm2_slot::docker_engine::Engine::unix(&dir, "");
            let mut phase = Box::pin(inventory_read_hosts(&local, &dir));
            assert!(futures_util::poll!(&mut phase).is_pending());
            tokio::time::advance(INVENTORY_HOSTS_BUDGET + Duration::from_millis(1)).await;
            let result = futures_util::poll!(&mut phase);
            release.send(()).unwrap();
            blocker.await.unwrap().unwrap();
            let std::task::Poll::Ready(hosts) = result else {
                panic!("discovery exceeded host budget")
            };
            assert_eq!(hosts.unwrap_err(), "docker host discovery timed out");
        });
    }

    /// R25 P2-5: hosts are read with bounded parallelism inside one budget; a hung host is a
    /// `timed out` host (incomplete coverage) and the phase ends on time, so the scheduled scan
    /// publishes well before the 180 s job deadline.
    #[tokio::test(start_paused = true)]
    async fn r25_p2_5_slow_hosts_finish_within_the_budget_as_timed_out() {
        let in_flight = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ids: Vec<String> = (0..10).map(|i| format!("node-{i}")).collect();
        let started = tokio::time::Instant::now();
        let hosts = collect_hosts(
            ids,
            |id: String| {
                let (in_flight, peak) = (Arc::clone(&in_flight), Arc::clone(&peak));
                async move {
                    use std::sync::atomic::Ordering::SeqCst;
                    let now = in_flight.fetch_add(1, SeqCst) + 1;
                    peak.fetch_max(now, SeqCst);
                    let n: u64 = id.trim_start_matches("node-").parse().unwrap();
                    // Three hosts never answer; the rest take 5 s each.
                    if n % 4 == 1 {
                        std::future::pending::<()>().await;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    in_flight.fetch_sub(1, SeqCst);
                    json!({ "id": id, "containers": [], "images": [] })
                }
            },
            INVENTORY_HOST_PARALLELISM,
            started + INVENTORY_HOSTS_BUDGET,
        )
        .await;
        let took = started.elapsed();
        assert!(took <= INVENTORY_HOSTS_BUDGET, "{took:?}");
        assert!(INVENTORY_COLLECT_BUDGET < Duration::from_secs(180));
        assert!(peak.load(std::sync::atomic::Ordering::SeqCst) <= INVENTORY_HOST_PARALLELISM);
        assert_eq!(hosts.len(), 10);
        for (i, h) in hosts.iter().enumerate() {
            assert_eq!(h["id"], json!(format!("node-{i}")), "order kept");
            if i % 4 == 1 {
                assert_eq!(h["error"], json!("timed out"), "{h}");
            } else {
                assert!(h["containers"].is_array(), "{h}");
            }
        }
        // A timed-out host is incomplete coverage for its checks, never an orphan source.
        let snap = json!({ "vms": [], "hosts": hosts });
        let report = vm2_afo::slot_inventory::build_inventory(&snap, 0, false);
        let b1: Vec<&Value> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|it| it["check"] == json!("B1"))
            .collect();
        assert_eq!(b1.len(), 3, "{b1:?}");
    }

    /// R25 P2-5: the residue scan (the same Docker as the host listings) is bounded on its own:
    /// a hung scan degrades to `unavailable: [timed_out]` within its share, instead of running
    /// the whole collection into the outer timeout with no report at all.
    #[tokio::test(start_paused = true)]
    async fn r25_p2_5_hung_residue_scan_degrades_to_unavailable_within_its_bound() {
        let files = json!({ "vms": [{ "id": "vm-1" }], "errors": [] });
        let proxies = vec![json!({ "id": "px-1" })];
        let started = tokio::time::Instant::now();
        let hung = |_live: vm2_slot::egress::residue::LiveSet| async {
            std::future::pending::<vm2_slot::egress::residue::Scan>().await
        };
        let out = residue_phase(&files, &proxies, hung, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": ["timed_out"] }));
        assert!(started.elapsed() <= INVENTORY_RESIDUE_SCAN + Duration::from_millis(1));
        let report = vm2_afo::slot_inventory::build_inventory(
            &json!({ "vms": [], "egressResidue": out }),
            0,
            false,
        );
        assert_eq!(
            report["coverage"]["A2_full"],
            json!("partial: unreadable timed_out")
        );

        // A partial slot list is never scanned.
        let partial = json!({ "vms": [], "errors": ["vm-x.json: no id"] });
        let never = |_live: vm2_slot::egress::residue::LiveSet| async {
            panic!("scanned a partial live set")
        };
        let out = residue_phase(&partial, &proxies, never, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": ["slot_files"] }));

        // A scan that answers in time is used as is, against the complete live set.
        let seen = Arc::new(parking_lot::Mutex::new(None));
        let s2 = Arc::clone(&seen);
        let ok = move |live: vm2_slot::egress::residue::LiveSet| async move {
            *s2.lock() = Some(live);
            vm2_slot::egress::residue::Scan::default()
        };
        let out = residue_phase(&files, &proxies, ok, INVENTORY_RESIDUE_SCAN).await;
        assert_eq!(out, json!({ "items": [], "unavailable": [] }));
        let live = seen.lock().clone().expect("scanned");
        assert!(live.complete);
        assert_eq!(live.vm_ids, vec!["vm-1".to_owned()]);
    }
}
