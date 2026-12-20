//! Resolve the live slot grants once per tenant request, before paging or aggregating.
use std::sync::Arc;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::vm_file::VmStore;

pub(super) async fn owned_slots(
    store: &vm2_store::Store,
    vms: &Arc<VmStore>,
    owner: &str,
    env_owner: impl Fn(&str) -> Option<String>,
) -> Option<(Vec<String>, Vec<String>)> {
    // Both owner tables are written asynchronously. Use their indexes to
    // bound the work, then verify against the current VM files and Gemini cache.
    let mut vm_ids = store.vms().ids_by_owner(owner).await.ok()?;
    let mut env_ids = store
        .gemini_owners()
        .list_env_ids_by_owner(owner)
        .await
        .ok()?;
    env_ids.retain(|id| env_owner(id).as_deref() == Some(owner));
    if !vm_ids.is_empty() {
        let vms = Arc::clone(vms);
        let owner = owner.to_owned();
        vm_ids = tokio::task::spawn_blocking(move || {
            vm_ids.retain(|id| vm_is_owned(&vms, id, &owner));
            vm_ids
        })
        .await
        .ok()?;
    }
    Some((vm_ids, env_ids))
}

fn vm_is_owned(vms: &VmStore, id: &str, owner: &str) -> bool {
    let Ok(Some(vm)) = vms.read(id) else {
        return false;
    };
    vm.get("id").and_then(JsValue::as_str) == Some(id)
        && vm
            .get("owner_user_id")
            .and_then(JsValue::as_str)
            .map(str::trim)
            == Some(owner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use vm2_store::repos::credential_lifecycles::LifecycleScope;

    #[test]
    fn lifecycle_vm_grant_follows_the_record_even_when_the_mirror_lags() {
        let root = std::env::temp_dir().join(format!("lc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("vms")).unwrap();
        let vms = VmStore::new(
            root.to_string_lossy(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        let path = root.join("vms/slot.json");
        assert!(!vm_is_owned(&vms, "slot", "a"));
        fs::write(&path, r#"{"id":"slot","owner_user_id":"a"}"#).unwrap();
        assert!(vm_is_owned(&vms, "slot", "a"));
        for data in [
            r#"{"id":"slot","owner_user_id":null}"#,
            r#"{"id":"slot","owner_user_id":"b"}"#,
            r#"{"id":"other","owner_user_id":"a"}"#,
            "invalid",
        ] {
            fs::write(&path, data).unwrap();
            assert!(!vm_is_owned(&vms, "slot", "a"));
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn lifecycle_tenant_scope_pg() {
        let Ok(url) = std::env::var("VM2API_TEST_PG_URL") else {
            return;
        };
        // One connection, temporary tables only. No writes to the test database's schema.
        let pool = gateway_store::build_pg_pool(&url, 2).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        {
            let c = pool.get().await.unwrap();
            c.batch_execute("CREATE TEMP TABLE vms(id text, owner_user_id text);
                CREATE TEMP TABLE gemini_environment_owners(env_id text, owner_user_id text, created_at text);
                SET search_path = pg_temp;
                INSERT INTO vms VALUES ('slot','a'),('keep','a');
                INSERT INTO gemini_environment_owners VALUES ('env','a'),('gone','a');").await.unwrap();
            for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
                if name.contains("credential_lifecycle") {
                    c.batch_execute(sql).await.unwrap();
                }
            }
            c.batch_execute("INSERT INTO credential_lifecycles
                (lifecycle_id,slot_id,provider,owner_user_id,requests,credential_key,loaded_at,created_at,updated_at)
                SELECT id,slot,provider,owner,n,'shared',id,id,id FROM (VALUES
                ('1','slot','anthropic','a',80), ('2','keep','openai','a',1),
                ('3','keep','openai','b',90), ('4','env','gemini','a',2),
                ('5','gemini:env','gemini','a',3), ('6','gone','gemini','a',40),
                ('7','keep','gemini','a',50), ('8','env','anthropic','a',60)
                ) t(id,slot,provider,owner,n);
                INSERT INTO credential_lifecycle_events
                (event_id,lifecycle_id,slot_id,provider,owner_user_id,credential_key,event_type,created_at)
                SELECT lifecycle_id,lifecycle_id,slot_id,provider,owner_user_id,credential_key,
                CASE WHEN requests > 10 THEN 'revoked' ELSE 'imported' END,created_at FROM credential_lifecycles;").await.unwrap();
        }
        let root = std::env::temp_dir().join(format!("lc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("vms")).unwrap();
        let vms = Arc::new(VmStore::new(
            root.to_string_lossy(),
            Arc::new(vm2_slot::util::SystemClock),
        ));
        let slot = root.join("vms/slot.json");
        fs::write(&slot, r#"{"id":"slot","owner_user_id":"a"}"#).unwrap();
        fs::write(
            root.join("vms/keep.json"),
            r#"{"id":"keep","owner_user_id":"a"}"#,
        )
        .unwrap();
        let repo = store.credential_lifecycles();
        let scope = async || {
            let (vm_ids, gemini_env_ids) = owned_slots(&store, &vms, "a", |id| {
                (id == "env").then(|| "a".to_owned())
            })
            .await
            .unwrap();
            LifecycleScope::Tenant {
                owner: "a".into(),
                vm_ids,
                gemini_env_ids,
            }
        };
        let mut f = serde_json::Map::new();
        f.insert("credentialKey".into(), "shared".into());
        assert_eq!(repo.list(&f, &scope().await).await.unwrap().1, 4);
        fs::write(&slot, r#"{"id":"slot","owner_user_id":null}"#).unwrap();
        let after = scope().await;
        f.insert("limit".into(), 1.into());
        let (rows, total) = repo.list(&f, &after).await.unwrap();
        assert_eq!((rows.len(), total), (1, 3));
        let sum = repo.summarize(&f, &after).await.unwrap();
        assert_eq!(sum["totals"]["requests"], 6);
        let (events, total, counts) = repo.query_events(&f, &after).await.unwrap();
        assert_eq!((events.len(), total), (1, 3));
        assert_eq!(counts["imported"], 3);
        assert!(!counts.contains_key("revoked"));
        fs::write(&slot, r#"{"id":"slot","owner_user_id":"b"}"#).unwrap();
        f.insert("slotId".into(), "slot".into());
        assert_eq!(repo.list(&f, &scope().await).await.unwrap().1, 0);
        assert_eq!(repo.query_events(&f, &scope().await).await.unwrap().1, 0);
        let b = LifecycleScope::Tenant {
            owner: "b".into(),
            vm_ids: vec!["slot".into()],
            gemini_env_ids: vec![],
        };
        assert_eq!(repo.list(&f, &b).await.unwrap().1, 0);
        assert_eq!(
            repo.list(&f, &LifecycleScope::Operator(Some("a".into())))
                .await
                .unwrap()
                .1,
            1
        );
        fs::remove_dir_all(root).unwrap();
    }
}
