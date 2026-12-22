//! Process-local assembly point. Extension implementations depend on the panel ports.
use crate::cp_wire::{host::HostPlane, p6r::P6Runtime, slots::SlotPlane};
use serde_json::Value;
use std::sync::Arc;
use vm2_panel::ext::{IntegrationExt, PanelExtension, SlotHost};

#[derive(Default)]
pub struct ExtBuilder {
    pub panel: Option<Arc<dyn PanelExtension>>,
    pub integration: Option<Arc<dyn IntegrationExt>>,
    pub scope: Option<Arc<dyn gateway_store::KeyScopeOverlay>>,
    pub lifecycle: Option<Arc<dyn vm2_slot::lifecycle::LifecyclePolicy>>,
    pub eligibility: Option<Arc<dyn vm2_slot::exit::ProxyEligibility>>,
    pub gemini_tags: Option<Arc<vm2_afo::Suppliers>>,
}

impl ExtBuilder {
    pub(crate) fn register_jobs(
        panel: Option<&dyn PanelExtension>,
        jobs: &Arc<vm2_jobs::JobRunner>,
    ) {
        if let Some(ext) = panel {
            ext.register_jobs(jobs);
        }
    }

    pub(crate) fn attach_integration(
        &mut self,
        runtime: &mut crate::cp_routes::integration_v1::IntegrationRuntime,
    ) {
        runtime.extension = self.integration.take();
    }
}

pub(crate) fn install_suppliers(builder: &mut ExtBuilder, ports: &HostPorts) {
    builder.gemini_tags = Some(vm2_afo::supplier_tags(
        ports.host.tags.clone(),
        ports.host.afo.clone(),
    ));
}

pub(crate) async fn install(
    builder: &mut ExtBuilder,
    ports: &HostPorts,
    env: &vm2_core::EnvMap,
    fleet: &Arc<gateway_store::RuntimeViewStore>,
    gemini: &crate::cp_wire::gemini::GeminiPlane,
) {
    use crate::cp_wire::slot_lifecycle::{
        InventorySources, build_slot_lifecycle_bundle, register_jobs,
    };
    if let Some(tags) = builder.gemini_tags.take() {
        tags.attach(gemini.prefs.clone(), gemini.owners_cache.clone());
    }
    let inventory = InventorySources::from_env(
        env,
        &ports.slots.project_root,
        &ports.data_dir,
        Some(gemini.host.clone()),
    );
    let bundle = build_slot_lifecycle_bundle(
        ports.slots.clone(),
        ports.host.clone(),
        ports.runtime.clone(),
        ports.store.clone(),
        ports.engine.clone(),
        ports.role.clone(),
        ports.data_dir.clone(),
        inventory,
    );
    let plugin = vm2_afo::install(
        ports.store.clone(),
        ports.host.afo.clone(),
        ports.host.tags.clone(),
        fleet,
        bundle,
        gemini.panel.clone(),
        register_jobs,
    )
    .await;
    builder.panel = Some(plugin.clone());
    builder.scope = Some(plugin.clone());
    builder.lifecycle = Some(plugin.clone());
    builder.integration = Some(plugin);
    builder.eligibility = Some(Arc::new(vm2_afo::proxy::Reservations));
}

pub(crate) struct HostPorts {
    pub slots: Arc<SlotPlane>,
    pub host: Arc<HostPlane>,
    pub runtime: Arc<P6Runtime>,
    pub store: vm2_store::Store,
    pub engine: Arc<scheduler_core::SchedulerEngine>,
    pub role: Arc<vm2_core::role::RoleCell>,
    pub data_dir: std::path::PathBuf,
    pub gemini: std::sync::OnceLock<std::sync::Weak<dyn vm2_gemini_admin::host_api::HostApi>>,
}

#[async_trait::async_trait]
impl SlotHost for HostPorts {
    fn lifecycle(&self) -> Arc<vm2_slot::lifecycle::SlotLifecycle> {
        self.slots.lifecycle.clone()
    }
    fn store(&self) -> vm2_store::Store {
        self.store.clone()
    }
    fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }
    fn is_leader(&self) -> bool {
        self.role.is_leader()
    }
    fn active_vm_id(&self) -> Option<String> {
        crate::cp_wire::panel::active_vm_id(&self.host.project_root)
    }
    fn operations(&self) -> &dyn vm2_panel::handlers::slots::ops::SlotOpsRuntime {
        self.runtime.as_ref()
    }
    fn live_nodes(&self) -> Vec<Value> {
        self.engine
            .live_snapshot()
            .nodes
            .iter()
            .filter_map(|n| serde_json::to_value(n).ok())
            .collect()
    }
    async fn proxy_row(&self, id: &str) -> Option<Value> {
        let guard = self.slots.proxies.ctl.lock().await;
        guard.pool.pool.row(id).map(|row| {
            vm2_slot::json_bridge::to_serde(&vm2_slot::jscompat_local::json::JsValue::Object(
                row.clone(),
            ))
        })
    }
    fn unrest(&self, request: scheduler_proto::UnrestRequest) -> scheduler_proto::UnrestResponse {
        self.engine.unrest(request)
    }
    fn remove_supplier_tag(&self, vm_id: &str) {
        self.host.tags.remove("vm", vm_id);
    }
    async fn gemini_inventory(&self) -> Result<Value, &'static str> {
        let host = self
            .gemini
            .get()
            .and_then(std::sync::Weak::upgrade)
            .ok_or("gemini_host_unavailable")?;
        host.call("list", serde_json::json!({}))
            .await
            .map_err(|_| "gemini_list_failed")
    }
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    use std::time::Duration;
    use vm2_core::role::{Role, RoleCell};
    use vm2_jobs::{JobOutcome, JobRunner, JobSpec, job};

    #[tokio::test]
    async fn only_installed_extensions_register_leader_jobs() {
        struct Probe;
        impl PanelExtension for Probe {
            fn register_jobs(&self, jobs: &Arc<JobRunner>) {
                jobs.register(
                    JobSpec::leader("probe", Duration::from_secs(60)),
                    job(|_| async { Ok(JobOutcome::Done) }),
                );
            }
        }
        let role = RoleCell::new(Role::Standby);
        let jobs = JobRunner::new(
            tokio::runtime::Handle::current(),
            role.subscribe(),
            Duration::ZERO,
        );
        ExtBuilder::register_jobs(None, &jobs);
        assert!(jobs.names().is_empty());
        ExtBuilder::register_jobs(Some(&Probe), &jobs);
        assert_eq!(jobs.names(), ["probe"]);
    }
}
