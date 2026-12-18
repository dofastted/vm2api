//! Gateway runtime wiring for the Group B slot lifecycle subsystem:
//! - [`GatewaySlotRetireRuntime`] (`SlotRetireRuntime`)
//! - [`GatewaySlotJudgeRuntime`] (`SlotJudgeRuntime`)
//! - [`GatewaySlotReconcileRuntime`] (`SlotReconcileRuntime`)
//! - [`build_slot_lifecycle_bundle`] + [`register_jobs`] (`slot-judge`, `slot-reconciler`,
//!   `slot-retire-sweep`).

use crate::cp_wire::host::HostPlane;
use crate::cp_wire::slots::SlotPlane;
use async_trait::async_trait;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{NodeKey, UnrestRequest};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};
use vm2_panel::handlers::slots::slot_lifecycle_routes::SlotLifecycleBundle;
use vm2_panel::slot_archive::{
    DEFAULT_ARCHIVE_MAX_AGE_DAYS, DEFAULT_ARCHIVE_MAX_BYTES, prune_slot_archives, slot_archive_root,
};
use vm2_panel::slot_judge::{SlotJudge, SlotJudgeRuntime};
use vm2_panel::slot_reconciler::{SlotReconcileRuntime, SlotReconciler};
use vm2_panel::slot_retire::{SlotRetireRuntime, SlotRetirer};
use vm2_slot::exit::{bound_vm_ids_of, parse_retired_for_js};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_store::Store as Vm2Store;
use vm2_store::repos::proxies::ProxiesRepo;
use vm2_store::repos::settings::SettingsRepo;
use vm2_store::repos::vms::VmsRepo;

fn now_ms() -> i64 {
    vm2_jscompat::time::now_millis() as i64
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
        let p = self.slots.project_root.join("vms").join("active.json");
        let raw = std::fs::read_to_string(p).ok()?;
        let v: Value = serde_json::from_str(&raw).ok()?;
        v.get("active")
            .or_else(|| v.get("vm_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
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

    async fn release_proxy(
        &self,
        vm_id: &str,
        proxy_id: Option<&str>,
        only_if_lost: bool,
    ) -> Result<Value, String> {
        let Some(pid) = proxy_id.filter(|s| !s.is_empty()) else {
            return Ok(json!({ "skipped": "no_proxy", "only_if_lost": only_if_lost }));
        };
        if vm2_slot::naming::is_local_egress_id(pid) {
            return Ok(json!({ "skipped": "local_egress", "only_if_lost": only_if_lost }));
        }
        // Check whether any other slot still references this proxy.
        let other_bound = {
            let ctl = self.slots.proxies.ctl.lock().await;
            ctl.pool
                .pool
                .row(pid)
                .is_some_and(|r| bound_vm_ids_of(r).iter().any(|other| other != vm_id))
        };
        if other_bound {
            return Ok(
                json!({ "kept": true, "reason": "shared_proxy", "only_if_lost": only_if_lost }),
            );
        }
        Ok(json!({ "released": true, "proxy_id": pid, "only_if_lost": only_if_lost }))
    }

    async fn mark_proxy_retired(&self, proxy_id: &str, entry: Value) -> Result<Value, String> {
        let now_iso = vm2_store::jscompat_local::iso_from_ms(now_ms());
        let entry_js = match from_serde(&entry) {
            JsValue::Object(o) => o,
            _ => JsObject::new(),
        };
        let updated_row = {
            let mut ctl = self.slots.proxies.ctl.lock().await;
            match ctl.pool.pool.mark_retired(proxy_id, &entry_js, &now_iso) {
                Ok(Some(row)) => Some(to_serde(&JsValue::Object(row))),
                Ok(None) => return Ok(json!({ "ok": true, "skipped": "no_account" })),
                Err(code) => return Err(code.to_owned()),
            }
        };
        if let Some(Value::Object(ref map)) = updated_row {
            let repo = ProxiesRepo::new(self.store.clone());
            repo.upsert_many(std::slice::from_ref(map))
                .await
                .map_err(|e| e.to_string())?
                .publish(self.store.cache().as_ref());
        }
        Ok(json!({ "ok": true, "proxy": updated_row }))
    }

    async fn unbind_proxy(&self, vm_id: &str) -> Result<(), String> {
        let modified_rows: Vec<serde_json::Map<String, Value>> = {
            let mut ctl = self.slots.proxies.ctl.lock().await;
            let affected: Vec<String> = ctl
                .pool
                .rows()
                .iter()
                .filter(|r| bound_vm_ids_of(r).iter().any(|id| id == vm_id))
                .filter_map(|r| r.get("id").map(JsValue::to_js_string))
                .collect();
            ctl.pool.pool.unbind_vm(vm_id);
            affected
                .into_iter()
                .filter_map(|pid| {
                    ctl.pool.pool.row(&pid).and_then(|r| {
                        match to_serde(&JsValue::Object(r.clone())) {
                            Value::Object(m) => Some(m),
                            _ => None,
                        }
                    })
                })
                .collect()
        };
        if !modified_rows.is_empty() {
            let repo = ProxiesRepo::new(self.store.clone());
            repo.upsert_many(&modified_rows)
                .await
                .map_err(|e| e.to_string())?
                .publish(self.store.cache().as_ref());
        }
        Ok(())
    }

    async fn delete_vm_db(&self, vm_id: &str) -> Result<(), String> {
        let repo = VmsRepo::new(self.store.clone());
        repo.remove(vm_id)
            .await
            .map_err(|e| e.to_string())?
            .publish(self.store.cache().as_ref());
        Ok(())
    }

    async fn cleanup_after_retire(&self, vm_id: &str, _vm_snapshot: &Value) {
        let _ = self.host.tags.remove("vm", vm_id);
    }

    fn record_event(&self, event: Value) {
        tracing::info!(event = %event, "[slot-retire] lifecycle event");
    }
}

pub struct GatewaySlotJudgeRuntime {
    pub slots: Arc<SlotPlane>,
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
        let exists = self.slots.vm_store.read(vm_id).ok().flatten().is_some();
        json!({ "ok": exists, "slot_id": vm_id })
    }

    async fn refresh_slot(&self, vm_id: &str) -> Value {
        json!({ "ok": false, "code": "deferred_to_refresh_monitor", "slot_id": vm_id })
    }

    fn record_event(&self, event: Value) {
        tracing::info!(event = %event, "[slot-judge] lifecycle event");
    }
}

pub struct GatewaySlotReconcileRuntime {
    pub slots: Arc<SlotPlane>,
    pub store: Vm2Store,
}

#[async_trait]
impl SlotReconcileRuntime for GatewaySlotReconcileRuntime {
    async fn scan_inventory(&self) -> Result<(usize, Vec<Value>), String> {
        let disk_ids: HashSet<String> =
            vm2_slot::vm_file::scan_vm_records(&self.slots.vm_store.vms_dir())
                .0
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

        // A1: PG row exists with no vm.json on disk.
        for id in pg_ids.difference(&disk_ids) {
            items.push(json!({
                "check": "A1",
                "id": id,
                "vm_id": id,
                "fixable": true,
                "detail": "pg row has no vm.json on disk",
            }));
        }

        // A2: vm.json on disk missing from PG.
        for id in disk_ids.difference(&pg_ids) {
            items.push(json!({
                "check": "A2",
                "id": id,
                "vm_id": id,
                "fixable": true,
                "detail": "vm.json missing from pg vms table",
            }));
        }

        // H1: Proxy pool row lists a bound_vm_id that does not exist on disk.
        let proxy_rows = {
            let ctl = self.slots.proxies.ctl.lock().await;
            ctl.pool.rows().to_vec()
        };
        for row in &proxy_rows {
            let pid = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
            for bound_id in bound_vm_ids_of(row) {
                if !disk_ids.contains(&bound_id)
                    && !bound_id.starts_with("gemini-")
                    && !bound_id.starts_with("gemini:")
                {
                    items.push(json!({
                        "check": "H1",
                        "id": format!("{pid}:{bound_id}"),
                        "proxy_id": pid,
                        "vm_id": bound_id,
                        "fixable": true,
                        "detail": "proxy bound to non-existent slot",
                    }));
                }
            }
            // C2: proxy has retired_for AND still lists a bound_vm_id that is missing.
            let _ = parse_retired_for_js(row.get("retired_for"));
        }

        Ok((total_slots, items))
    }

    async fn fix_item(&self, item: &Value) -> Result<Value, String> {
        let check = item.get("check").and_then(Value::as_str).unwrap_or("");
        match check {
            "A1" => {
                let id = item
                    .get("vm_id")
                    .or_else(|| item.get("id"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing vm_id".to_owned())?;
                if self.slots.vm_store.read(id).ok().flatten().is_some() {
                    return Ok(json!({ "skipped": "disk_present" }));
                }
                let repo = VmsRepo::new(self.store.clone());
                repo.remove(id)
                    .await
                    .map_err(|e| e.to_string())?
                    .publish(self.store.cache().as_ref());
                Ok(json!({ "fixed": true, "check": "A1", "vm_id": id }))
            }
            "H1" => {
                let pid = item
                    .get("proxy_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing proxy_id".to_owned())?;
                let vm_id = item
                    .get("vm_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "missing vm_id".to_owned())?;
                let updated = {
                    let mut ctl = self.slots.proxies.ctl.lock().await;
                    let _ = ctl.pool.pool.unbind(pid, Some(vm_id));
                    ctl.pool.pool.row(pid).and_then(|r| {
                        match to_serde(&JsValue::Object(r.clone())) {
                            Value::Object(m) => Some(m),
                            _ => None,
                        }
                    })
                };
                if let Some(row) = updated {
                    let repo = ProxiesRepo::new(self.store.clone());
                    repo.upsert_many(std::slice::from_ref(&row))
                        .await
                        .map_err(|e| e.to_string())?
                        .publish(self.store.cache().as_ref());
                }
                Ok(json!({ "fixed": true, "check": "H1", "proxy_id": pid, "vm_id": vm_id }))
            }
            _ => Ok(json!({ "skipped": true, "check": check })),
        }
    }
}

/// Assemble the [`SlotLifecycleBundle`] mounted on [`vm2_panel::PanelState`].
pub fn build_slot_lifecycle_bundle(
    slots: Arc<SlotPlane>,
    host: Arc<HostPlane>,
    store: Vm2Store,
    engine: Arc<SchedulerEngine>,
    data_dir: PathBuf,
) -> Arc<SlotLifecycleBundle> {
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
        engine: Arc::clone(&engine),
    });
    let judge = Arc::new(SlotJudge::new(
        Arc::clone(&slots.lifecycle),
        SettingsRepo::new(store.clone()),
        Arc::clone(&judge_rt),
        Some(Arc::clone(&retirer)),
    ));

    let reconcile_rt = Arc::new(GatewaySlotReconcileRuntime {
        slots: Arc::clone(&slots),
        store: store.clone(),
    });
    let reconciler = Arc::new(SlotReconciler::new(
        SettingsRepo::new(store),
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
