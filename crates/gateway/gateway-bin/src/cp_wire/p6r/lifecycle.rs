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
    use crate::cp_wire::slots::{FlusherLifecycleStore, flush_lifecycles, stored_lifecycle};
    use std::fs;
    use vm2_oauth::lifecycle::{
        CredentialEnded, CredentialLoaded, LifecycleSink as _, LifecycleTracker, TrackerCall,
    };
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
        let Some(url) = gateway_store::test_pg_url() else {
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

    /// One connection, temporary tables only. No writes to the test database's schema.
    async fn codex_store(url: &str) -> (gateway_store::PgPool, vm2_store::Store) {
        let pool = gateway_store::build_pg_pool(url, 1).unwrap();
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig::from_env(),
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.unwrap();
        c.batch_execute(
            "CREATE TEMP TABLE usage_logs(vm_id text, usage_account_id text,
                final_account_id text, account_id text, created_at text);
            SET search_path = pg_temp;",
        )
        .await
        .unwrap();
        for (name, sql) in vm2_store::migrations::EMBEDDED_MIGRATIONS {
            if name.contains("credential_lifecycle") {
                c.batch_execute(sql).await.unwrap();
            }
        }
        drop(c);
        (pool, store)
    }

    fn import(slot: &str) -> TrackerCall {
        TrackerCall::CredentialLoaded(CredentialLoaded {
            slot_id: slot.into(),
            provider: "openai".into(),
            credential_key: "openai:org".into(),
            auth_method: "oauth".into(),
            external_account_id: Some("org".into()),
            email: Some("me@x.io".into()),
            owner_user_id: None,
            load_source: Some("json".into()),
            actor: Some("admin".into()),
            slot_code: None,
            healthy: true,
        })
    }

    fn end(slot: &str) -> TrackerCall {
        TrackerCall::CredentialEnded(CredentialEnded {
            slot_id: slot.into(),
            provider: "openai".into(),
            status: "revoked".into(),
            reason: "revoked".into(),
            end_detail: None,
            actor: "admin".into(),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codex_import_ends_the_stored_row_and_later_usage_follows_the_account() {
        use gateway_store::{CredentialLifecycleDelta, SidebandObservabilitySink as _};
        use std::sync::atomic::{AtomicBool, Ordering};
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let (pool, store) = codex_store(&url).await;
        {
            let c = pool.get().await.unwrap();
            // What a restarted process finds: `same` and `mixed` were opened by a failed attempt
            // (no account), `overlap` still has the row an older version never closed.
            c.batch_execute(
                "INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,load_source,total_cost,
                     last_state,loaded_at,created_at,updated_at)
                SELECT id,key,'openai',split_part(id,'-',1),email,source,5,NULLIF(id,'same-auto'),at,at,at FROM (VALUES
                    ('same-auto','openai:slot:same',NULL,'traffic_auto_open','2026-01-01T00:00:00.000Z'),
                    ('mixed-auto','openai:slot:mixed',NULL,'traffic_auto_open','2026-01-01T00:00:00.000Z'),
                    ('swap-auto','openai:old',NULL,'traffic_auto_open','2026-01-01T00:00:00.000Z'),
                    ('member-json','openai:org','other@x.io','json','2026-01-01T00:00:00.000Z'),
                    ('overlap-auto','openai:org',NULL,'traffic_auto_open','2026-01-01T00:00:00.000Z'),
                    ('overlap-json','openai:org','me@x.io','json','2026-01-02T00:00:00.000Z'),
                    ('pair-json','openai:org','other@x.io','json','2026-01-01T00:00:00.000Z'),
                    ('back-json','openai:org','me@x.io','json','2026-01-01T00:00:00.000Z'),
                    ('late-json','openai:org','me@x.io','json','2026-01-01T00:00:00.000Z')
                ) t(id,key,email,source,at);
                INSERT INTO usage_logs(vm_id,usage_account_id,created_at) VALUES
                    ('same','openai:org','2026-01-03T00:00:00.000Z'),
                    ('mixed','openai:org','2026-01-03T00:00:00.000Z'),
                    ('mixed','openai:earlier','2026-01-02T00:00:00.000Z');",
            )
            .await
            .unwrap();
        }
        let repo = store.credential_lifecycles();
        // While the first import of `pair` is reading, a second one finds nothing stored yet and
        // runs to its end.
        let tracker = Arc::new_cyclic(|me: &std::sync::Weak<LifecycleTracker>| {
            let (me, stored) = (me.clone(), stored_lifecycle(store.clone()));
            let raced = AtomicBool::new(false);
            LifecycleTracker::new().with_cold_lookup(Arc::new(move |c| {
                if c.slot_id == "pair" {
                    if raced.swap(true, Ordering::Relaxed) {
                        return None;
                    }
                    me.upgrade().unwrap().call(import("pair"));
                }
                stored(c)
            }))
        });
        let flusher =
            FlusherLifecycleStore(vm2_store::flushers::LifecycleFlusher::new(store.clone()));
        let evidence = std::env::temp_dir().join(format!("lc-{}", uuid::Uuid::new_v4()));
        let gateway = gateway_store::GatewayObservabilityStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            None,
            evidence,
        );
        let spend = async |slot: &str| {
            gateway.record_lifecycle_delta(CredentialLifecycleDelta {
                slot_id: slot.into(),
                provider: "openai".into(),
                credential_key: Some("openai:org".into()),
                is_success: true,
                http_status: 200,
                total_cost: 2.0,
                ..Default::default()
            });
            gateway.flush().await.unwrap();
        };

        // The slots held `me@x.io` of `org` before the import, except the swapped ones. The
        // import path passes this pre-import record before the lifecycle flush creates the new row.
        for slot in ["same", "mixed"] {
            repo.name_auto_opened_codex(slot, "openai:org", Some("me@x.io"))
                .await
                .unwrap();
        }
        let slots = [
            "same", "mixed", "swap", "member", "overlap", "race", "pair", "back", "late",
        ];
        for slot in slots {
            tracker.call(import(slot));
        }
        // A request between the import and the flush auto-opens a second row.
        spend("race").await;
        flush_lifecycles(&tracker, &flusher).await.unwrap();
        for slot in slots {
            spend(slot).await;
        }
        // `back` ended and a request opened a new row; the end of `late` is not stored yet.
        tracker.call(end("back"));
        flush_lifecycles(&tracker, &flusher).await.unwrap();
        spend("back").await;
        tracker.call(end("late"));
        for slot in ["back", "late"] {
            tracker.call(import(slot));
        }
        assert_ne!(tracker.active("late").unwrap().lifecycle_id, "late-json");
        flush_lifecycles(&tracker, &flusher).await.unwrap();
        for slot in ["back", "late"] {
            spend(slot).await;
        }

        let c = pool.get().await.unwrap();
        for (slot, active, ended) in [
            // Same account: one row, its spend goes on.
            ("same", vec![("same-auto", 7.0)], vec![]),
            (
                "overlap",
                vec![("overlap-json", 7.0)],
                vec![("overlap-auto", 5.0)],
            ),
            // Another account, another member, or an unprovable one: spend starts over.
            ("mixed", vec![("", 2.0)], vec![("mixed-auto", 5.0)]),
            ("swap", vec![("", 2.0)], vec![("swap-auto", 5.0)]),
            ("member", vec![("", 2.0)], vec![("member-json", 5.0)]),
            ("race", vec![("", 2.0)], vec![("", 2.0)]),
            ("pair", vec![("", 2.0)], vec![("pair-json", 5.0)]),
            // The slot's ended row stays ended; the row opened after it goes on.
            ("back", vec![("", 4.0)], vec![("back-json", 7.0)]),
            ("late", vec![("", 2.0)], vec![("late-json", 7.0)]),
        ] {
            let rows = c
                .query(
                    "SELECT lifecycle_id,total_cost,status,ended_at IS NOT NULL,end_reason
                     FROM credential_lifecycles WHERE slot_id=$1",
                    &[&slot],
                )
                .await
                .unwrap();
            let pick = |want_active: bool| {
                rows.iter()
                    .filter(|r| (r.get::<_, &str>(2) == "active") == want_active)
                    .map(|r| {
                        assert_eq!(r.get::<_, bool>(3), !want_active, "{slot}");
                        let id = r.get::<_, &str>(0);
                        (
                            if id.starts_with(slot) { id } else { "" },
                            r.get::<_, f64>(1),
                        )
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(pick(true), active, "{slot}");
            assert_eq!(pick(false), ended, "{slot}");
        }
    }

    /// Every slot starts with $5 of tenant `a` (or of the platform pool) that only the database
    /// knows, as after a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_tenant_starts_from_zero_and_the_old_spend_stays_with_the_previous_one() {
        use crate::cp_wire::owner_change::OwnerChanges;
        use crate::cp_wire::panelwb::slot_lifecycles;
        use gateway_store::{CredentialLifecycleDelta, SidebandObservabilitySink as _};
        use serde_json::{Value, json};
        use vm2_slot::vm_file::Patch;
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let (pool, store) = codex_store(&url).await;
        pool.get()
            .await
            .unwrap()
            .batch_execute(
                "CREATE TEMP TABLE vms(id text, owner_user_id text);
                CREATE TEMP TABLE gemini_environment_owners(env_id text, owner_user_id text, created_at text);
                INSERT INTO vms VALUES ('pool','b'),('kept','b');
                INSERT INTO gemini_environment_owners VALUES ('missed','b','');
                INSERT INTO credential_lifecycles
                    (lifecycle_id,credential_key,provider,slot_id,email,owner_user_id,load_source,
                     total_cost,last_state,loaded_at,created_at,updated_at)
                SELECT slot||'-old',key,provider,slot,email,owner,source,5,'ok',at,at,at FROM (VALUES
                    ('sold','openai:org','openai','me@x.io','a','json'),
                    ('pool','openai:slot:pool','openai',NULL,NULL,'traffic_auto_open'),
                    ('claude','ACC','anthropic',NULL,'a','traffic_auto_open'),
                    ('back','openai:org','openai','me@x.io','a','json'),
                    ('kept','openai:org','openai','me@x.io',NULL,'json'),
                    ('missed','openai:org','openai','me@x.io','a','json'),
                    ('load','openai:org','openai','me@x.io','a','json'),
                    ('gemini:missed','gemini:sub:1','gemini','me@x.io','a','json')
                ) t(slot,key,provider,email,owner,source),
                (VALUES ('2026-01-01T00:00:00.000Z')) d(at);",
            )
            .await
            .unwrap();

        let root = std::env::temp_dir().join(format!("lc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("vms")).unwrap();
        let vms = VmStore::new(
            root.to_string_lossy(),
            Arc::new(vm2_slot::util::SystemClock),
        );
        for (slot, owner) in [
            ("sold", json!("a")),
            ("pool", Value::Null),
            ("claude", json!("a")),
            ("back", json!("a")),
            ("kept", json!("b")),
            // Changed tenants before anything ended its lifecycle.
            ("missed", json!("b")),
            // Its account's spend ended with an earlier lifecycle.
            ("empty", json!("a")),
        ] {
            let mut vm = json!({
                "id": slot, "owner_user_id": owner, "created_at": "2026-01-01T00:00:00.000Z",
            });
            if slot != "claude" {
                vm["platform"] = json!("openai");
                vm["codex"] = json!({ "chatgpt_account_id": "org", "email": "me@x.io" });
            }
            fs::write(root.join(format!("vms/{slot}.json")), vm.to_string()).unwrap();
        }

        let process =
            || Arc::new(LifecycleTracker::new().with_cold_lookup(stored_lifecycle(store.clone())));
        let flusher = vm2_store::flushers::LifecycleFlusher::new(store.clone());
        let gateway = gateway_store::GatewayObservabilityStore::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            None,
            root.join("evidence"),
        );
        let changes = Arc::new(OwnerChanges {
            store: store.clone(),
            tracker: process(),
            flusher: FlusherLifecycleStore(flusher.clone()),
            costs: gateway.clone(),
        });
        let on_owner = changes.clone();
        vms.on_owner_change(Box::new(move |a, b| on_owner.vm_changed(a, b)));
        let spend = |slot: &str, owner: Option<&str>, cost: f64, duration_ms: i64| {
            let provider = match slot {
                "claude" => "anthropic",
                "gemini:missed" => "gemini",
                _ => "openai",
            };
            gateway.record_lifecycle_delta(CredentialLifecycleDelta {
                slot_id: slot.into(),
                provider: provider.into(),
                credential_key: Some("openai:org".into()),
                owner_user_id: owner.map(str::to_owned),
                is_success: true,
                http_status: 200,
                total_cost: cost,
                duration_ms,
                timestamp_iso: vm2_oauth::js::iso_from_ms(vm2_oauth::js::now_ms()),
                ..Default::default()
            });
        };
        let assign = |slot: &str, owner: Option<&str>| {
            let owner = owner.map_or(JsValue::Null, JsValue::from);
            vms.patch(slot, |r| {
                r.set("owner_user_id", owner);
                Patch::Mutated
            })
            .unwrap()
            .unwrap();
        };
        // The database speaks milliseconds.
        let tick = || std::thread::sleep(std::time::Duration::from_millis(3));

        for slot in ["sold", "pool", "claude", "kept"] {
            // Not written yet when the slot is reassigned.
            spend(slot, None, 1.0, 0);
        }
        tick();
        assign("sold", Some("b"));
        assign("pool", Some("b"));
        assign("claude", None);
        assign("kept", Some("b"));
        assign("empty", Some("b"));
        assign("back", Some("b"));
        tick();
        assign("back", Some("a"));
        changes
            .reconcile(
                &vm2_slot::vm_file::scan_vm_records(&vms.vms_dir())
                    .0
                    .into_iter()
                    .map(|(_, vm)| vm)
                    .collect::<Vec<_>>(),
            )
            .await;
        tick();
        for slot in ["sold", "pool", "claude"] {
            // Still running when the slot was reassigned.
            spend(slot, Some("b"), 1.0, 600_000);
        }
        spend("empty", Some("b"), 1.0, 600_000);
        // The next tenant's requests; the scheduler does not know them yet.
        for slot in [
            "sold",
            "pool",
            "claude",
            "back",
            "kept",
            "missed",
            "gemini:missed",
            "empty",
        ] {
            spend(slot, Some("a"), 2.0, 0);
        }
        gateway.flush().await.unwrap();

        // The same account again, then a restart and once more.
        let reimport = |tracker: &LifecycleTracker| {
            for (slot, owner) in [
                ("sold", Some("b")),
                ("pool", Some("b")),
                ("claude", None),
                ("back", Some("a")),
                ("kept", Some("b")),
                ("missed", Some("b")),
                // Only the import tells that this one changed tenants.
                ("load", Some("b")),
            ] {
                let TrackerCall::CredentialLoaded(mut c) = import(slot) else {
                    unreachable!()
                };
                c.owner_user_id = owner.map(str::to_owned);
                if slot == "claude" {
                    c.provider = "anthropic".into();
                    c.credential_key = "claude:acc".into();
                }
                tracker.call(TrackerCall::CredentialLoaded(c));
            }
        };
        reimport(&changes.tracker);
        flush_lifecycles(&changes.tracker, &changes.flusher)
            .await
            .unwrap();
        let restarted = process();
        reimport(&restarted);
        flush_lifecycles(&restarted, &changes.flusher)
            .await
            .unwrap();
        for slot in ["sold", "pool", "claude", "back", "kept", "missed", "load"] {
            spend(slot, None, 1.0, 0);
        }
        gateway.flush().await.unwrap();
        store
            .credential_lifecycles()
            .backfill_missing_owner_user_ids()
            .await
            .unwrap();

        let c = pool.get().await.unwrap();
        for (slot, active, ended) in [
            ("sold", (Some("b"), 3.0), vec![(Some("a"), 7.0)]),
            ("pool", (Some("b"), 3.0), vec![(None, 7.0)]),
            ("claude", (None, 3.0), vec![(Some("a"), 7.0)]),
            (
                "back",
                (Some("a"), 3.0),
                vec![(Some("a"), 5.0), (Some("b"), 0.0)],
            ),
            ("missed", (Some("b"), 3.0), vec![(Some("a"), 5.0)]),
            ("load", (Some("b"), 1.0), vec![(Some("a"), 5.0)]),
            ("gemini:missed", (Some("b"), 2.0), vec![(Some("a"), 5.0)]),
            ("empty", (Some("b"), 2.0), vec![(Some("a"), 1.0)]),
            // Assigned the owner it already had, then named by an import: nothing changed.
            ("kept", (Some("b"), 9.0), vec![]),
        ] {
            let rows = c
                .query(
                    "SELECT status,owner_user_id,total_cost,end_reason FROM credential_lifecycles
                     WHERE slot_id=$1 ORDER BY loaded_at",
                    &[&slot],
                )
                .await
                .unwrap();
            let pick = |want_active: bool| {
                rows.iter()
                    .filter(|r| (r.get::<_, &str>(0) == "active") == want_active)
                    .map(|r| {
                        let reason = (!want_active).then_some("owner_changed");
                        assert_eq!(r.get::<_, Option<&str>>(3), reason, "{slot}");
                        (r.get::<_, Option<&str>>(1), r.get::<_, f64>(2))
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(pick(true), [active], "{slot}");
            assert_eq!(pick(false), ended, "{slot}");
        }
        // What tells the panel not to fall back to the account's archived total.
        drop(c);
        let records: Vec<Value> = ["sold", "back", "empty", "kept", "reused"]
            .map(|slot| {
                let id = if slot == "reused" { "missed" } else { slot };
                let created = if slot == "reused" {
                    "2099-01-01T00:00:00.000Z"
                } else {
                    ""
                };
                json!({ "id": id, "created_at": created,
                        "owner_user_id": if slot == "back" { "a" } else { "b" } })
            })
            .into();
        let (shown, restarted) = slot_lifecycles(&store, &records).await.unwrap();
        // And from when a tenant's own usage counts: "back" changed hands twice.
        let since = |slot: &str| restarted[slot].expect(slot);
        assert!(since("sold") < since("back"), "{restarted:?}");
        assert!(since("back") <= vm2_oauth::js::now_ms());
        let mut restarted: Vec<_> = restarted.into_keys().collect();
        restarted.sort();
        assert_eq!(restarted, ["back", "empty", "sold"]);
        assert_eq!(shown["sold"]["total_cost"], json!(3));
        // A lifecycle of somebody else is not shown at all.
        let (shown, restarted) =
            slot_lifecycles(&store, &[json!({ "id": "kept", "owner_user_id": "c" })])
                .await
                .unwrap();
        assert_eq!(shown["kept"], Value::Null);
        assert_eq!(restarted["kept"], None);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_lifecycle_flush_is_written_by_the_next_one() {
        use std::time::Duration;
        use vm2_oauth::lifecycle::{LifecycleRow, LifecycleStore};
        /// Takes the rows, then hangs on the events.
        struct Stuck<'a>(&'a FlusherLifecycleStore);
        #[async_trait::async_trait]
        impl LifecycleStore for Stuck<'_> {
            async fn upsert_lifecycles(&self, rows: Vec<LifecycleRow>) -> Result<(), String> {
                self.0.upsert_lifecycles(rows).await
            }
            async fn insert_events(&self, _: Vec<serde_json::Value>) -> Result<(), String> {
                std::future::pending().await
            }
            async fn active_by_slot(&self, _: &str) -> Result<Option<LifecycleRow>, String> {
                Ok(None)
            }
        }
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let (pool, store) = codex_store(&url).await;
        let tracker = LifecycleTracker::new();
        let flusher = FlusherLifecycleStore(vm2_store::flushers::LifecycleFlusher::new(store));
        let cut = Duration::from_millis(100);

        tracker.call(import("slot"));
        let id = tracker.active("slot").unwrap().lifecycle_id;
        // Cancelled between the rows and the events.
        tokio::time::timeout(cut, tracker.flush(&Stuck(&flusher)))
            .await
            .unwrap_err();
        // Cancelled while the database does not answer: both connections are taken.
        let c = pool.get().await.unwrap();
        let other = pool.get().await.unwrap();
        tokio::time::timeout(cut, flush_lifecycles(&tracker, &flusher))
            .await
            .unwrap_err();
        // The end reported meanwhile is newer than the restored row.
        tracker.call(end("slot"));
        // Only `c` has the temporary tables, so the other one does not go back.
        drop(deadpool_postgres::Object::take(other));
        drop(c);
        flush_lifecycles(&tracker, &flusher).await.unwrap();

        let c = pool.get().await.unwrap();
        let rows = c
            .query(
                "SELECT l.lifecycle_id, l.status, e.event_type FROM credential_lifecycles l
                 JOIN credential_lifecycle_events e USING (lifecycle_id) ORDER BY e.event_type",
                &[],
            )
            .await
            .unwrap();
        let rows: Vec<(&str, &str, &str)> = rows
            .iter()
            .map(|r| (r.get(0), r.get(1), r.get(2)))
            .collect();
        assert_eq!(
            rows,
            [(&*id, "revoked", "imported"), (&*id, "revoked", "revoked")]
        );
    }

    /// During a handover both instances hold the slot's row, and only one of them hears of its end.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_ended_by_another_instance_is_not_active_again() {
        let Some(url) = gateway_store::test_pg_url() else {
            return;
        };
        let (pool, store) = codex_store(&url).await;
        let tracker = LifecycleTracker::new();
        let flusher = FlusherLifecycleStore(vm2_store::flushers::LifecycleFlusher::new(store));
        tracker.call(import("old"));
        flush_lifecycles(&tracker, &flusher).await.unwrap();
        // The other instance ends it.
        let at = "2026-01-01T00:00:00.000Z";
        let ended = pool
            .get()
            .await
            .unwrap()
            .execute(
                "UPDATE credential_lifecycles SET status = 'swapped', last_state = 'swapped',
                    ended_at = $1, end_reason = 'account_swapped', active_since = NULL, updated_at = $1
                 WHERE slot_id = 'old' AND active_since IS NOT NULL",
                &[&at],
            )
            .await
            .unwrap();
        assert_eq!(ended, 1);

        // This one still has it active, and writes a new row and its event in the same batch.
        tracker.call(TrackerCall::CredentialRefresh {
            slot_id: "old".into(),
            provider: "openai".into(),
            ok: true,
        });
        tracker.call(import("new"));
        flush_lifecycles(&tracker, &flusher).await.unwrap();

        let c = pool.get().await.unwrap();
        let old = c
            .query_one(
                "SELECT status, ended_at, active_since, updated_at FROM credential_lifecycles
                 WHERE slot_id = 'old'",
                &[],
            )
            .await
            .unwrap();
        let new = c
            .query_one(
                "SELECT l.status, e.event_type FROM credential_lifecycles l
                 JOIN credential_lifecycle_events e USING (lifecycle_id) WHERE l.slot_id = 'new'",
                &[],
            )
            .await
            .unwrap();
        assert_eq!((new.get(0), new.get(1)), ("active", "imported"));
        assert_eq!(
            (old.get(0), old.get(1), old.get(2), old.get(3)),
            ("swapped", Some(at), None::<&str>, at)
        );
    }
}
