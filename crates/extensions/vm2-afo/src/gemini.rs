use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, OnceLock},
};
use vm2_gemini_admin::prefs::SlotPrefs;
type Owners = Arc<parking_lot::RwLock<BTreeMap<String, String>>>;
use serde_json::Value;
use vm2_gemini_admin::collab::SupplierTags;
use vm2_hostports::stores::{AfoBackendModeStore, GeminiSupplierTags, SupplierTagStore};

pub fn supplier_tags(
    tags: Arc<SupplierTagStore>,
    mode: Arc<AfoBackendModeStore>,
) -> Arc<Suppliers> {
    Arc::new(Suppliers {
        tags: GeminiSupplierTags::with_afo(tags, mode),
        inventory: OnceLock::new(),
    })
}
pub struct Suppliers {
    tags: GeminiSupplierTags,
    inventory: OnceLock<(Arc<SlotPrefs>, Owners)>,
}
impl Suppliers {
    pub fn attach(&self, prefs: Arc<SlotPrefs>, owners: Owners) {
        self.inventory.get_or_init(|| (prefs, owners));
    }
}

impl SupplierTags for Suppliers {
    fn external_mode(&self) -> bool {
        self.tags.external_mode()
    }
    fn allow_platform_proxy_fallback(&self) -> bool {
        self.tags.allow_platform_proxy_fallback()
    }
    fn allow_external_owner_ids(&self) -> bool {
        self.tags.allow_external_owner_ids()
    }
    fn get(&self, id: &str) -> Option<Value> {
        self.tags.get(id)
    }
    fn set(&self, id: &str, tag: Option<&Value>) -> Option<Value> {
        self.tags.set(id, tag)
    }
    fn map(&self) -> HashMap<String, Value> {
        self.tags.map()
    }
    fn apply_from_body(
        &self,
        id: &str,
        body: &Value,
        owner: Option<&str>,
        source: &str,
    ) -> Result<Option<Value>, vm2_gemini_admin::supplier::TagError> {
        let source = if self.external_mode() { "afo" } else { source };
        let previous = self.tags.get(id);
        let next = self.tags.apply_from_body(id, body, owner, source)?;
        if let Some((prefs, owners)) = self.inventory.get() {
            let previous_owner = owners.read().get(id).cloned();
            apply_supplier_default_schedule_level(
                prefs,
                id,
                previous.as_ref(),
                previous_owner.as_deref(),
                next.as_ref(),
                owner,
                Some(body),
            );
        }
        Ok(next)
    }
}
pub struct GeminiPanelLoader(pub Arc<vm2_gemini_admin::panel::GeminiPanel>);

#[async_trait::async_trait]
impl crate::state::GeminiPanelEnvsLoader for GeminiPanelLoader {
    async fn load_environments(&self) -> Vec<serde_json::Value> {
        let mut req = vm2_gemini_admin::request::PanelRequest::new("GET", "/api/panel/gemini");
        req.identity = vm2_gemini_admin::request::PanelIdentity {
            role: "admin".to_owned(),
            user: Some("master".to_owned()),
            user_id: None,
        };
        req.api_key_master = true;
        let Some(ans) = self.0.handle(&req).await else {
            return Vec::new();
        };
        if ans.status >= 400 {
            return Vec::new();
        }
        let Some(body) = ans.body else {
            return Vec::new();
        };
        body.pointer("/data/environments")
            .or_else(|| body.get("environments"))
            .and_then(serde_json::Value::as_array)
            .cloned()
            .unwrap_or_default()
    }
}

use serde_json::Map;
/// Default schedule level for newly created/tagged AFO supplier-owned Gemini accounts
/// (`legacy/node/src/lib/afo/supplier-priority.mjs`).
pub const SUPPLIER_DEFAULT_SCHEDULE_LEVEL: i64 = 10;

/// Whether `tag` is an AFO supplier tag whose `supplier_id` matches the environment's owner.
pub fn is_supplier_owned_tag(tag: Option<&Value>, owner_user_id: Option<&str>) -> bool {
    let Some(t) = tag else {
        return false;
    };
    let source = t
        .get("external_source")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let supplier_id = t
        .get("supplier_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let owner = owner_user_id.map(str::trim).unwrap_or("");
    source == "afo" && !supplier_id.is_empty() && !owner.is_empty() && supplier_id == owner
}

/// Port of `applySupplierDefaultScheduleLevel` (`legacy/node/src/lib/afo/supplier-priority.mjs`):
/// writes `schedule_level: 10` once when an environment first becomes a supplier-owned AFO account
/// and neither the incoming request nor existing prefs already specify a manual `schedule_level`.
pub fn apply_supplier_default_schedule_level(
    slot_prefs: &SlotPrefs,
    env_id: &str,
    previous_tag: Option<&Value>,
    previous_owner: Option<&str>,
    next_tag: Option<&Value>,
    next_owner: Option<&str>,
    body: Option<&Value>,
) -> bool {
    if env_id.is_empty() {
        return false;
    }
    if body
        .and_then(Value::as_object)
        .is_some_and(|m| m.contains_key("schedule_level"))
    {
        return false;
    }
    if !is_supplier_owned_tag(next_tag, next_owner) {
        return false;
    }
    if is_supplier_owned_tag(previous_tag, previous_owner) {
        return false;
    }
    let existing = slot_prefs.get(env_id);
    if existing.get("schedule_level").is_some_and(|v| !v.is_null()) {
        return false;
    }
    let mut patch = Map::new();
    patch.insert(
        "schedule_level".into(),
        Value::from(SUPPLIER_DEFAULT_SCHEDULE_LEVEL),
    );
    slot_prefs.patch(env_id, &patch).is_ok()
}
