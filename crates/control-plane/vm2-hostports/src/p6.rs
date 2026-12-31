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

pub struct P6Host {
    pub afo: Arc<AfoBackendModeStore>,
    pub tags: Arc<SupplierTagStore>,
    pub desktop: Option<Arc<SlotDesktop>>,
    pub kvm: Option<Arc<crate::create_env::LocalKvmProbe>>,
    pub crag_supported: bool,
    pub crag_debian13_assets: Arc<dyn Fn() -> bool + Send + Sync>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
}

impl P6Host {
    pub fn afo_config(&self) -> Value {
        self.afo.get_config()
    }

    pub fn afo_view(&self) -> Value {
        self.afo.get_view()
    }

    pub fn afo_update(&self, body: &Value) -> Result<Value, OpsError> {
        self.afo.update_config(body).map_err(ops_err)
    }

    pub fn afo_enabled(&self) -> bool {
        self.afo.get_config()["enabled"] == json!(true)
    }

    pub fn allow_external_owner_ids(&self) -> bool {
        self.afo.get_config()["allow_external_owner_ids"] == json!(true)
    }

    pub fn supplier_tag(&self, vm_id: &str) -> Option<Value> {
        self.tags.get("vm", vm_id)
    }

    pub fn supplier_tags(&self, kind: &str) -> Vec<(String, Value)> {
        self.tags.map_for(kind)
    }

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

    pub fn supplier_tag_remove(&self, vm_id: &str) {
        self.tags.remove("vm", vm_id);
    }

    pub async fn create_options(&self) -> Value {
        let kvm = match &self.kvm {
            Some(p) => p.probe(&(self.routing)(), false).await.to_json(),
            None => json!({ "ok": false, "accel": null, "error": "kvm probe unavailable" }),
        };
        let ready = kvm["ok"] == json!(true) && (self.crag_debian13_assets)();
        json!({ "kvm": kvm, "crag_supported": self.crag_supported, "crag_debian13_kvm_ready": ready })
    }

    pub async fn desktop_status(&self, vm: &Value) -> Result<Value, String> {
        match &self.desktop {
            Some(d) => d.status(vm).await,
            None => Err("desktop unavailable".into()),
        }
    }

    pub async fn desktop_set(&self, vm_id: &str, enabled: bool) -> Value {
        match &self.desktop {
            Some(d) => d.set_enabled(vm_id, enabled).await,
            None => {
                json!({ "ok": false, "status": 503, "code": "desktop_unavailable", "message": "desktop unavailable" })
            }
        }
    }
}
