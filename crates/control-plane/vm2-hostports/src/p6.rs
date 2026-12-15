//! The slot-side and store-backed halves of vm2-panel's P6 runtimes (`SlotOpsRuntime`,
//! `SlotPatchRuntime`, `SlotSchedRuntime`, `SlotFleetRuntime`, `SlotCreateRuntime`,
//! `SlotDataSource`), as one [`P6Host`] the vm2d runtime structs delegate to.
//!
//! P6's traits mix three kinds of methods: (1) the two stores ported here (AFO backend mode,
//! supplier tags), (2) slot-side execution (desktop, KVM probe, kernel health, layout, credential
//! sync, fleet ops / package exit / identity), and (3) control-plane services that live in other
//! crates (account quota, scheduler, request log, health monitors, lifecycle tracker, panel users,
//! test schedule). This module answers (1) and (2) with the exact shapes P6 reads; (3) is
//! vm2d's to forward (I1). See README "P6 runtimes" for the method → source table.

use crate::desktop::SlotDesktop;
use crate::stores::{AfoBackendModeStore, ApplyOpts, StoreFault, SupplierTagStore};
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_panel::handlers::slots::ops::OpsError;

fn ops_err(f: StoreFault) -> OpsError {
    OpsError {
        status: f.status,
        code: f.code,
        message: f.message,
    }
}

/// What P6's runtimes read from this crate.
pub struct P6Host {
    pub afo: Arc<AfoBackendModeStore>,
    pub tags: Arc<SupplierTagStore>,
    pub desktop: Option<Arc<SlotDesktop>>,
    pub kvm: Option<Arc<crate::create_env::LocalKvmProbe>>,
    /// `process.platform === 'linux' && cragTargetArch(project) === 'amd64'`.
    pub crag_supported: bool,
    /// `hasCragDebian13ErofsAssets(projectRoot)` (share/os/crag-debian13: erofs + kernel + initrd).
    pub crag_debian13_assets: Arc<dyn Fn() -> bool + Send + Sync>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

impl P6Host {
    // ---------------------------------------------------------------- AFO backend mode

    /// `afoBackendModeStore.getConfig()` (ops / patch / fleet `afo_config`).
    pub fn afo_config(&self) -> Value {
        self.afo.get_config()
    }

    /// `afoBackendModeStore.getView()` (ops `afo_view`).
    pub fn afo_view(&self) -> Value {
        self.afo.get_view()
    }

    /// `afoBackendModeStore.updateConfig(body)` (ops `afo_update`).
    pub fn afo_update(&self, body: &Value) -> Result<Value, OpsError> {
        self.afo.update_config(body).map_err(ops_err)
    }

    /// `afoBackendModeStore.getConfig().enabled` (create `afo_enabled`).
    pub fn afo_enabled(&self) -> bool {
        self.afo.get_config()["enabled"] == json!(true)
    }

    /// `afoBackendModeStore.getConfig().allow_external_owner_ids` (sched).
    pub fn allow_external_owner_ids(&self) -> bool {
        self.afo.get_config()["allow_external_owner_ids"] == json!(true)
    }

    // ---------------------------------------------------------------- supplier tags

    /// `supplierTagStore.get('vm', id)` (list / sched / ops `supplier_tag`).
    pub fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.tags.get("vm", vm_id)
    }

    /// `supplierTagStore.mapFor(kind)` (ops `supplier_tags`).
    pub fn supplier_tags(&self, kind: &str) -> Vec<(String, Value)> {
        self.tags.map_for(kind)
    }

    /// `supplierTagStore.applyFromBody('vm', id, body, { fallbackOwnerId, afoMode, defaultSource })`
    /// (ops `supplier_apply`).
    pub fn supplier_apply(
        &self,
        vm_id: &str,
        body: &Value,
        fallback_owner: Option<&str>,
        default_source: &str,
    ) -> Result<Option<Value>, OpsError> {
        self.tags
            .apply_from_body(
                "vm",
                vm_id,
                body,
                &ApplyOpts {
                    fallback_owner,
                    afo_mode: self.afo_enabled(),
                    default_source: (!default_source.is_empty()).then_some(default_source),
                },
            )
            .map_err(ops_err)
    }

    /// The patch / fleet / create `apply_supplier` (errors were checked before the write).
    pub fn apply_supplier(&self, vm_id: &str, body: &Value, owner: Option<&str>) -> Option<Value> {
        self.tags
            .apply_from_body(
                "vm",
                vm_id,
                body,
                &ApplyOpts {
                    fallback_owner: owner,
                    afo_mode: self.afo_enabled(),
                    default_source: None,
                },
            )
            .ok()
            .flatten()
    }

    /// `parseSupplierTagInput` validation (fleet / create `check_supplier`):
    /// `Ok(present)` or `Err((status, code, message))`.
    pub fn check_supplier(
        &self,
        body: &Value,
        owner: Option<&str>,
    ) -> Result<bool, (u16, String, String)> {
        let source = if self.afo_enabled() { "afo" } else { "manual" };
        crate::stores::parse_supplier_tag_input(body, owner, source, 0)
            .map(|(present, _, _)| present)
            .map_err(|f| (f.status, f.code, f.message))
    }

    /// The slot-delete cleanup (`PanelPort::supplier_tag_remove`).
    pub fn supplier_tag_remove(&self, vm_id: &str) {
        self.tags.remove("vm", vm_id);
    }

    // ---------------------------------------------------------------- slot-side live parts

    /// `GET /vms/create-options` live parts (ops `create_options`):
    /// `{ kvm: probeLocalKvm, crag_supported, crag_debian13_kvm_ready }`.
    pub async fn create_options(&self) -> Value {
        let kvm = match &self.kvm {
            Some(p) => p.probe(&(self.routing)(), false).await.to_json(),
            None => json!({ "ok": false, "accel": null, "error": "kvm probe unavailable" }),
        };
        let ready = kvm["ok"] == json!(true) && (self.crag_debian13_assets)();
        json!({ "kvm": kvm, "crag_supported": self.crag_supported, "crag_debian13_kvm_ready": ready })
    }

    /// `slotDesktopStatus(vm)` (ops `desktop_status`).
    pub async fn desktop_status(&self, vm: &Value) -> Result<Value, String> {
        match &self.desktop {
            Some(d) => d.status(vm).await,
            None => Err("desktop unavailable".into()),
        }
    }

    /// `setSlotDesktopEnabled(project, id, enabled)` (ops `desktop_set`).
    pub async fn desktop_set(&self, vm_id: &str, enabled: bool) -> Value {
        match &self.desktop {
            Some(d) => d.set_enabled(vm_id, enabled).await,
            None => {
                json!({ "ok": false, "status": 503, "code": "desktop_unavailable", "message": "desktop unavailable" })
            }
        }
    }
}
