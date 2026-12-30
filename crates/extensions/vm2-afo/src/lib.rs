pub mod afo;
pub mod afo_key_meta;
pub mod afo_usage;
pub mod gemini_viewer;
mod list;
pub mod pool_share;
pub mod pool_share_page;
pub mod pool_viewer;
pub mod proxy;
pub mod security;
pub mod slot_archive;
pub mod slot_inventory;
pub mod slot_inventory_collect;
pub mod slot_judge;
pub mod slot_lifecycle_routes;
pub mod slot_lifecycle_support;
pub mod slot_reconciler;
pub mod slot_retire;
pub mod state;
pub use proxy::mark_retired;
use std::sync::Arc;
use vm2_panel::{acl::PanelRole, ext::RoleSpec};
const VIEWERS: &[RoleSpec] = &[
    RoleSpec {
        name: "gemini_viewer",
        views: &["vm", "logs"],
        capabilities: &["panel.read"],
        read_only: true,
    },
    RoleSpec {
        name: "pool_viewer",
        views: &["vm", "logs"],
        capabilities: &["panel.read"],
        read_only: true,
    },
];
pub const GEMINI: PanelRole = PanelRole::Extension(&VIEWERS[0]);
pub const POOL: PanelRole = PanelRole::Extension(&VIEWERS[1]);
async fn load_admin_vms_snapshot(
    svc: &Arc<vm2_panel::handlers::slots::SlotsService>,
) -> Vec<serde_json::Value> {
    let (records, complete) = svc.data.records_snapshot().await;
    if !complete {
        return Vec::new();
    }
    let inputs = svc.data.inputs(&records, false).await;
    let result = vm2_panel::handlers::slots::list::build_vm_list(
        &records,
        &inputs,
        PanelRole::Admin,
        None,
        (svc.clock)() as f64,
    );
    if result["data"]["stale"] == true {
        return Vec::new();
    }
    result["data"]["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}
mod gemini;
mod integration;
mod keys;
pub mod panel;
#[cfg(test)]
mod test_support;
pub use gemini::{Suppliers, supplier_tags};
use slot_lifecycle_routes::SlotLifecycleBundle;
use vm2_hostports::stores::{AfoBackendModeStore, SupplierTagStore};
use vm2_panel::store::PgSettings;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::{LifecyclePolicy, SlotCmd, StepError};

type RegisterJobs = fn(&Arc<vm2_jobs::JobRunner>, Arc<SlotLifecycleBundle>);
pub struct Plugin {
    context: Arc<state::Context>,
    keys: Arc<keys::Keys>,
    register: RegisterJobs,
    listen: std::sync::Once,
}

pub async fn install(
    store: vm2_store::Store,
    mode: Arc<AfoBackendModeStore>,
    tags: Arc<SupplierTagStore>,
    fleet: &Arc<gateway_store::RuntimeViewStore>,
    bundle: Arc<SlotLifecycleBundle>,
    gemini: Arc<vm2_gemini_admin::panel::GeminiPanel>,
    register: RegisterJobs,
) -> Arc<Plugin> {
    let settings = Arc::new(PgSettings::new(
        store.db().pool(vm2_store::pool::PoolRole::Heavy).clone(),
    ));
    let mut context = state::Context::new(settings, Some(bundle));
    context.gemini_panel_envs = Some(Arc::new(gemini::GeminiPanelLoader(gemini)));
    let plugin = Plugin::new(
        store,
        mode,
        tags,
        Arc::downgrade(fleet),
        Arc::new(context),
        register,
    );
    plugin.keys.refresh().await;
    plugin
}

impl Plugin {
    pub fn new(
        store: vm2_store::Store,
        mode: Arc<AfoBackendModeStore>,
        tags: Arc<SupplierTagStore>,
        fleet: std::sync::Weak<gateway_store::RuntimeViewStore>,
        context: Arc<state::Context>,
        register: RegisterJobs,
    ) -> Arc<Self> {
        let keys = Arc::new(keys::Keys {
            store: store.clone(),
            meta: afo_key_meta::AfoKeyMetaStore::new(context.settings.clone(), None),
            mode,
            tags,
            fleet,
            rows: Default::default(),
            serial: Default::default(),
        });
        let weak = Arc::downgrade(&keys);
        let (listener, mut signal) = tokio::sync::mpsc::channel(1);
        store.cache().register_listener(move |prefixes, _| {
            if prefixes.is_empty()
                || prefixes
                    .iter()
                    .any(|p| p == "afo:" || "entity:setting:afo_key_meta".starts_with(p.as_str()))
            {
                let _ = listener.try_send(());
            }
        });
        tokio::spawn(async move {
            while signal.recv().await.is_some() {
                let Some(keys) = weak.upgrade() else {
                    break;
                };
                keys.refresh().await;
            }
        });
        Arc::new(Self {
            context,
            keys,
            register,
            listen: std::sync::Once::new(),
        })
    }
}

impl LifecyclePolicy for Plugin {
    fn check(&self, record: &JsObject, cmd: &SlotCmd) -> Result<(), StepError> {
        if vm2_slot::schedule_state::is_retiring(record)
            && !matches!(cmd, SlotCmd::Delete { .. } | SlotCmd::Stop { .. })
        {
            return Err(StepError::new(
                409,
                "slot_retiring",
                "槽位正在退役中，暂不能修改",
            ));
        }
        if vm2_slot::schedule_state::is_quarantined(record)
            && matches!(
                cmd,
                SlotCmd::Start { .. } | SlotCmd::Restart { .. } | SlotCmd::Recover { .. }
            )
        {
            return Err(StepError::new(409, "slot_quarantined", "槽位已隔离"));
        }
        Ok(())
    }
    fn state(&self, record: &JsObject) -> Option<JsObject> {
        match from_serde(&slot_archive::lifecycle_view(&to_serde(&JsValue::Object(
            record.clone(),
        )))?) {
            JsValue::Object(row) => Some(row),
            _ => None,
        }
    }
}
