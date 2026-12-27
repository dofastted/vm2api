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
                if key.access_mode.is_some() {
                    return Err(StoreError::rejected(
                        "scope_owner_mismatch",
                        "买家密钥不能切换资源授权模式",
                    ));
                }
                if let Some(ref pid) = key.vm_pool_id {
                    let is_sched_pool: bool = tx
                        .query_one(
                            "SELECT EXISTS(SELECT 1 FROM scheduler_pools WHERE id=$1)",
                            &[pid],
                        )
                        .await?
                        .get(0);
                    if !is_sched_pool {
                        return Err(StoreError::rejected(
                            "scope_owner_mismatch",
                            "AFO 买家密钥不能绑定旧版 VM 池",
                        ));
                    }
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
        snap: &scheduler_proto::ConfigSnapshot,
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
        let legacy_only_vm_pool = key.policy_str("vm_pool_id").is_some_and(|pid| {
            !key.has_pool_binding() && !snap.pools.iter().any(|p| p.id.as_str() == pid)
        });
        if !buyer || owner != expected.as_deref() || key.has_resource_scope() || legacy_only_vm_pool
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

#[cfg(test)]
mod overlay_tests {
    use super::*;
    use compact_str::CompactString;
    use gateway_store::{RuntimeViewConfig, build_pg_pool};
    use scheduler_proto::{ConfigSnapshot, PoolConfig};
    use std::collections::HashSet;
    use std::time::Duration;
    use vm2_panel::store::MemorySettings;

    fn test_plugin_with_fleet() -> (std::path::PathBuf, Arc<RuntimeViewStore>, Arc<Plugin>) {
        let root =
            std::env::temp_dir().join(format!("vm2-afo-keys-overlay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("config")).unwrap();
        std::fs::create_dir_all(root.join("vms")).unwrap();
        std::fs::write(root.join("config/routing.json"), "{}").unwrap();
        for (id, owner) in [
            ("cf-official-afo", "sup-afo"),
            ("cf-0inj-afo", "sup-afo"),
            ("cf-official-untagged", "sup-other"),
        ] {
            std::fs::write(
                root.join(format!("vms/{id}.json")),
                json!({
                    "id": id,
                    "provider": "anthropic",
                    "status": "running",
                    "schedulable": true,
                    "owner_id": owner,
                })
                .to_string(),
            )
            .unwrap();
        }
        let fleet = RuntimeViewStore::new(
            RuntimeViewConfig {
                project_root: root.clone(),
                routing_file: root.join("config/routing.json"),
                mtime_fallback_interval: Duration::ZERO,
                enable_watcher: false,
            },
            None,
            None,
        )
        .expect("runtime view");
        let pool =
            build_pg_pool("postgresql://unused@127.0.0.1:1/unused", 2).expect("lazy pg pool");
        let store = Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let mode = Arc::new(AfoBackendModeStore::new(
            None,
            Arc::new(|k| (k == "VM2API_BACKEND_MODE").then(|| "afo".to_owned())),
            Arc::new(|| 1_700_000_000_000),
        ));
        let tags = Arc::new(SupplierTagStore::new(
            None,
            None,
            Arc::new(|| 1_700_000_000_000),
        ));
        tags.set(
            "vm",
            "cf-official-afo",
            &json!({"supplier_id": "sup-afo", "external_source": "afo"}),
        );
        tags.set(
            "vm",
            "cf-0inj-afo",
            &json!({"supplier_id": "sup-afo", "external_source": "afo"}),
        );
        tags.set(
            "vm",
            "cf-official-untagged",
            &json!({"supplier_id": "sup-other", "external_source": "manual"}),
        );
        let context = Arc::new(crate::state::Context::new(
            Arc::new(MemorySettings::default()),
            None,
        ));
        let plugin = Plugin::new(
            store,
            mode,
            tags,
            Arc::downgrade(&fleet),
            context,
            |_, _| {},
        );
        plugin.keys.rows.write().insert(
            "key_afo_buyer_overlay".to_owned(),
            json!({
                "role": "buyer",
                "afo_user_id": "u-buyer-overlay",
                "exclude_from_consumption": false,
                "format": null,
                "dynamic_afo_pool": true,
            }),
        );
        (root, fleet, plugin)
    }

    #[tokio::test]
    async fn plugin_resolve_allows_buyer_scheduler_pool_and_rejects_legacy_vm_pool() {
        let (root, fleet, plugin) = test_plugin_with_fleet();
        let snap = ConfigSnapshot {
            config_version: 1,
            pools: vec![PoolConfig {
                id: CompactString::const_new("pool_official_1"),
                enabled: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let expected_nodes: HashSet<CompactString> = [
            CompactString::const_new("claude_vm:cf-official-afo"),
            CompactString::const_new("claude_vm:cf-0inj-afo"),
        ]
        .into_iter()
        .collect();

        // 1. Buyer key bound to a scheduler pool resolves AFO-tagged nodes with cross_owner=true.
        let bound_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_afo_buyer_overlay"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-buyer-overlay")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            allowed_pool_ids: vec![CompactString::const_new("pool_official_1")],
            tier_policy: Some(json!({
                "owner_id": "afo-buyer:u-buyer-overlay",
                "permission_tier": "tenant",
                "pool_binding_mode": "strict_pool",
                "default_pool_id": "pool_official_1",
                "vm_pool_id": "pool_official_1",
            })),
            ..Default::default()
        };
        let resolved = KeyScopeOverlay::resolve(plugin.as_ref(), &bound_key, &snap)
            .expect("buyer key must receive scope overlay");
        assert!(resolved.cross_owner);
        assert_eq!(resolved.nodes, expected_nodes);

        // 2. Buyer key with only a scheduler pool ID in `vm_pool_id` (present in `snap.pools`)
        // is also allowed.
        let sched_vm_pool_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_afo_buyer_overlay"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-buyer-overlay")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "owner_id": "afo-buyer:u-buyer-overlay",
                "permission_tier": "tenant",
                "vm_pool_id": "pool_official_1",
            })),
            ..Default::default()
        };
        let resolved_sched = KeyScopeOverlay::resolve(plugin.as_ref(), &sched_vm_pool_key, &snap)
            .expect("buyer key referencing scheduler pool must resolve");
        assert!(resolved_sched.cross_owner);
        assert_eq!(resolved_sched.nodes, expected_nodes);

        // 3. Buyer key referencing only a legacy VM pool (absent from `snap.pools`) fails closed.
        let legacy_vm_pool_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_afo_buyer_overlay"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-buyer-overlay")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "owner_id": "afo-buyer:u-buyer-overlay",
                "permission_tier": "tenant",
                "vm_pool_id": "legacy_vm_pool_only",
            })),
            ..Default::default()
        };
        let denied_legacy = KeyScopeOverlay::resolve(plugin.as_ref(), &legacy_vm_pool_key, &snap)
            .expect("legacy vm_pool_id must fail closed");
        assert!(!denied_legacy.cross_owner);
        assert!(denied_legacy.nodes.is_empty());

        // 4. Buyer key with explicit resource scope (`access_mode`) still fails closed.
        let resource_scoped_key = ApiKeyAuthRecord {
            id: CompactString::const_new("key_afo_buyer_overlay"),
            owner_id: Some(CompactString::const_new("afo-buyer:u-buyer-overlay")),
            role: CompactString::const_new("user"),
            status: CompactString::const_new("active"),
            tier_policy: Some(json!({
                "owner_id": "afo-buyer:u-buyer-overlay",
                "access_mode": "scoped",
            })),
            ..Default::default()
        };
        let denied_resource =
            KeyScopeOverlay::resolve(plugin.as_ref(), &resource_scoped_key, &snap)
                .expect("resource-scoped buyer key must fail closed");
        assert!(!denied_resource.cross_owner);
        assert!(denied_resource.nodes.is_empty());

        // 5. Master session bypasses buyer overlay cleanly (`None`).
        let master_key = ApiKeyAuthRecord {
            id: CompactString::const_new("__master__"),
            role: CompactString::const_new("master"),
            ..Default::default()
        };
        assert!(KeyScopeOverlay::resolve(plugin.as_ref(), &master_key, &snap).is_none());

        fleet.close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
