use crate::{Plugin, afo::AfoRuntimeSnapshot, afo_key_meta::*};
use gateway_store::{
    ApiKeyAuthRecord, FleetSnapshotStore, KeyScopeOverlay, RuntimeViewStore,
    resource_scope::ScopeOverride,
};
use parking_lot::{Mutex, RwLock};
use serde_json::{Value, json};
use std::sync::{Arc, Weak};
use vm2_hostports::stores::{AfoBackendModeStore, SupplierTagStore};
use vm2_panel::{
    ext::KeyWriteContext,
    handlers::keyscope::{KeyError, normalize_key_owner_id},
};
use vm2_store::{
    Store, StoreError,
    repos::api_keys::{ApiKeyRecord, KeyHookFuture, KeyMutation, KeyWriteHook},
};

pub struct Keys {
    pub store: Store,
    pub meta: AfoKeyMetaStore,
    pub mode: Arc<AfoBackendModeStore>,
    pub tags: Arc<SupplierTagStore>,
    pub fleet: Weak<RuntimeViewStore>,
    pub rows: RwLock<serde_json::Map<String, Value>>,
    pub serial: tokio::sync::Mutex<()>,
}
impl Keys {
    pub fn enabled(&self) -> bool {
        self.mode.get_config()["enabled"] == true
    }
    pub async fn refresh(&self) {
        let _serial = self.serial.lock().await;
        match self.meta.get_all_map(false).await {
            Ok(rows) => *self.rows.write() = rows.into_iter().collect(),
            Err(_) => {
                tracing::warn!("AFO metadata unavailable, retaining last successful snapshot")
            }
        }
    }
    pub fn attach(&self, row: &mut Value) {
        let id = row["id"].as_str().unwrap_or_default().to_owned();
        *row = attach_afo_key_meta(row.take(), self.rows.read().get(&id));
    }
    pub fn prepare(
        self: &Arc<Self>,
        ctx: KeyWriteContext<'_>,
        body: &mut Value,
    ) -> Result<Option<Arc<dyn KeyWriteHook>>, KeyError> {
        let current = ctx.existing.unwrap_or(&Value::Null);
        let id = current["id"].as_str().unwrap_or_default();
        let previous = self.rows.read().get(id).cloned();
        let owner = normalize_key_owner_id(body.get("owner_id").or_else(|| body.get("user_id")));
        let user = owner.as_deref().or(ctx.auth.user_id.as_deref());
        let parsed = parse_afo_key_meta_input(body, previous.as_ref(), user).map_err(key_error)?;
        if !ctx.deleting {
            if parsed.present
                && (!self.enabled() || ctx.auth.identity().role != vm2_panel::acl::PanelRole::Admin)
            {
                return Err(KeyError::new(
                    "afo_mode_required",
                    "AFO key metadata requires an administrator in AFO mode",
                )
                .with_status(403));
            }
            if (previous.is_some() || parsed.present || !body["afo_meta"].is_null())
                && (current["access_mode"].is_string()
                    || body.get("access_mode").is_some()
                    || body.get("platforms").is_some()
                    || body["key_mode"] == "image_only"
                    || current["key_mode"] == "image_only")
            {
                return Err(KeyError::new(
                    "afo_scope_conflict",
                    "AFO 密钥保留原授权，不能切换资源范围",
                )
                .with_status(409));
            }
            if let Some(meta) = &parsed.meta {
                if meta["role"] == "buyer" {
                    if ["default_pool_id", "vm_pool_id"]
                        .iter()
                        .any(|k| normalize_key_owner_id(body.get(*k)).is_some())
                        || body["allowed_pool_ids"]
                            .as_array()
                            .is_some_and(|a| !a.is_empty())
                    {
                        return Err(KeyError::new(
                            "scope_owner_mismatch",
                            "AFO 买家密钥不能绑定平台调度池或 VM 池",
                        )
                        .with_status(403));
                    }
                    let owner = meta["afo_user_id"]
                        .as_str()
                        .and_then(afo_buyer_owner_id)
                        .ok_or_else(|| {
                            KeyError::new(
                                "key_owner_required",
                                "buyer key requires a non-empty afo_user_id",
                            )
                            .with_status(400)
                        })?;
                    body["owner_id"] = json!(owner);
                    body["permission_tier"] = json!("tenant");
                }
                let (category, auto) = reconcile_afo_format_category(
                    body.get("format"),
                    previous.as_ref().and_then(|m| m["format"].as_str()),
                    body.get("format").is_some(),
                    body.get("category"),
                    body.get("category").is_some(),
                    current["category"].as_str(),
                )
                .map_err(key_error)?;
                if auto {
                    body["category"] = json!(category);
                }
            }
        }
        Ok(Some(Arc::new(Write {
            keys: self.clone(),
            previous,
            parsed,
            saved: Mutex::new(None),
        })))
    }
}
fn key_error(e: AfoKeyMetaError) -> KeyError {
    KeyError::new(e.code, e.message).with_status(e.status)
}
struct Write {
    keys: Arc<Keys>,
    previous: Option<Value>,
    parsed: ParsedAfoKeyMeta,
    saved: Mutex<Option<Value>>,
}
impl KeyWriteHook for Write {
    fn before_in_tx<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        op: KeyMutation,
        key: &'a ApiKeyRecord,
    ) -> KeyHookFuture<'a> {
        Box::pin(async move {
            if op == KeyMutation::Update {
                let locked = self
                    .keys
                    .meta
                    .load_locked_entry_in_tx(tx, &key.id)
                    .await
                    .map_err(StoreError::Invalid)?;
                // Old settings without timestamps synthesize a fresh one on each read.
                let same = match (&locked, &self.previous) {
                    (Some(a), Some(b)) => [
                        "role",
                        "afo_user_id",
                        "format",
                        "exclude_from_consumption",
                        "dynamic_afo_pool",
                    ]
                    .iter()
                    .all(|k| a[*k] == b[*k]),
                    (None, None) => true,
                    _ => false,
                };
                if !same {
                    return Err(StoreError::rejected(
                        "key_config_conflict",
                        "密钥元数据已更新，请刷新后重试",
                    ));
                }
            }
            Ok(())
        })
    }
    fn in_tx<'a>(
        &'a self,
        tx: &'a tokio_postgres::Transaction<'_>,
        op: KeyMutation,
        key: &'a ApiKeyRecord,
    ) -> KeyHookFuture<'a> {
        Box::pin(async move {
            if op == KeyMutation::Delete {
                return self.keys.meta.archive_in_tx(tx, &key.id).await;
            }
            if self
                .parsed
                .meta
                .as_ref()
                .is_some_and(|m| m["role"] == "buyer")
            {
                let bound: bool = tx
                    .query_one(
                        "SELECT EXISTS(SELECT 1 FROM api_key_pool_bindings WHERE api_key_id=$1)",
                        &[&key.id],
                    )
                    .await?
                    .get(0);
                if bound
                    || key.vm_pool_id.is_some()
                    || key.default_pool_id.is_some()
                    || key.access_mode.is_some()
                {
                    return Err(StoreError::rejected(
                        "scope_owner_mismatch",
                        "买家密钥不能绑定调度池",
                    ));
                }
            }
            if self.parsed.present {
                let edit = self
                    .parsed
                    .meta
                    .as_ref()
                    .map_or(AfoMetaTxOp::Remove, AfoMetaTxOp::Set);
                let saved = self
                    .keys
                    .meta
                    .apply_meta_in_tx(tx, &key.id, edit, &self.keys.store.now_iso())
                    .await
                    .map_err(StoreError::Invalid)?;
                *self.saved.lock() = saved;
            }
            Ok(())
        })
    }
    fn after_commit(&self, id: &str, op: KeyMutation) {
        if op != KeyMutation::Delete && !self.parsed.present {
            return;
        }
        let mut rows = self.keys.rows.write();
        if let Some(saved) = self.saved.lock().take() {
            rows.insert(id.to_owned(), saved);
        } else {
            rows.shift_remove(id);
        }
        drop(rows);
        self.keys
            .store
            .cache()
            .invalidate(vm2_store::cache::Invalidation::prefixes([
                "afo:",
                "entity:setting:afo_key_meta",
            ]));
    }
}
impl KeyScopeOverlay for Plugin {
    fn delegate_to_node(&self, family: scheduler_proto::ModelFamily) -> bool {
        family == scheduler_proto::ModelFamily::Gemini
            && self.keys.enabled()
            && self.keys.mode.get_config()["gemini_mock"] == true
    }
    fn resolve(
        &self,
        key: &ApiKeyAuthRecord,
        _: &scheduler_proto::ConfigSnapshot,
    ) -> Option<ScopeOverride> {
        if key.is_master_session() {
            return None;
        }
        let meta = self.keys.rows.read().get(key.id.as_str()).cloned();
        let owner = key.policy_str("owner_id").or(key.owner_id.as_deref());
        let buyer = owner.is_some_and(is_afo_buyer_owner_id);
        if !self.keys.enabled() || !meta.as_ref().is_some_and(|v| v["role"] == "buyer") {
            return buyer.then(ScopeOverride::default);
        }
        let expected = meta
            .as_ref()
            .and_then(|m| m["afo_user_id"].as_str())
            .and_then(afo_buyer_owner_id);
        if !buyer
            || owner != expected.as_deref()
            || key.has_resource_scope()
            || key.has_pool_binding()
            || key.policy_str("vm_pool_id").is_some()
        {
            return Some(ScopeOverride::default());
        }
        let Some(fleet) = self.keys.fleet.upgrade() else {
            return Some(ScopeOverride::default());
        };
        let mut tags = serde_json::Map::new();
        for kind in ["vm", "endpoint", "gemini"] {
            for (id, tag) in self.keys.tags.map_for(kind) {
                tags.insert(format!("{kind}:{id}"), tag);
            }
        }
        let snap = AfoRuntimeSnapshot::from_settings_values(
            None,
            Some(&json!({(key.id.as_str()):meta})),
            Some(&Value::Object(tags)),
            Some("afo"),
            None,
        );
        let Some(scope) =
            snap.resolve_buyer_scope(key, &fleet.list_vms(), &fleet.list_api_endpoints())
        else {
            return Some(ScopeOverride::default());
        };
        let nodes = scope
            .allowed_vm_node_keys
            .into_iter()
            .chain(scope.allowed_gemini_node_keys)
            .chain(scope.allowed_endpoint_node_keys)
            .collect();
        Some(ScopeOverride {
            nodes,
            cross_owner: true,
        })
    }
}
