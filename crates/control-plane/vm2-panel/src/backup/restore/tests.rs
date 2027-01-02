use super::*;

#[tokio::test]
async fn service_tier_policy_checks_custom_dump_before_restore() {
    let header =
        "COPY public.scheduler_pools (name, service_tier_policy, provider_scope) FROM stdin;\n";
    for (row, valid) in [
        ("a\\tb\tforce_fast\topenai", true),
        ("b\tfollow_client\tmixed", true),
        ("b\tforce_standard\tgoogle", false),
        ("b\tinvalid\topenai", false),
    ] {
        let copy = format!("{header}{row}\n\\.\n");
        assert_eq!(check_pool_copy(copy.as_bytes()).await.is_ok(), valid);
    }
    let old = "COPY public.scheduler_pools (name) FROM stdin;\np\n\\.\n";
    check_pool_copy(old.as_bytes()).await.unwrap();
    assert!(check_pool_copy(header.as_bytes()).await.is_err());
}

#[tokio::test]
async fn service_tier_policy_rejects_invalid_pool_writes_and_rolls_back_restore() {
    let Some(url) = gateway_store::test_pg_url() else {
        return;
    };
    let schema = format!(
        "pool_tier_{}",
        std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos()
    );
    let sep = if url.contains('?') { '&' } else { '?' };
    let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
    let pool = gateway_store::build_pg_pool(&url, 4).unwrap();
    let db = pool.get().await.unwrap();
    db.batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();
    vm2_store::migrations::apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(url),
            ..Default::default()
        },
        &vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let store = Store::new(
        vm2_store::pool::Db::from_pool(pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    let repo = store.scheduler_pools();
    let mut row = json!({"id":"p", "name":"P", "provider_scope":"openai", "service_tier_policy":["force_fast"]});
    let err = repo.insert(row.as_object().unwrap()).await.err().unwrap();
    assert_eq!(err.code(), Some("invalid_service_tier_policy"));
    row["service_tier_policy"] = json!("force_fast");
    repo.insert(row.as_object().unwrap())
        .await
        .unwrap()
        .publish(store.cache().as_ref());
    let patch = json!({"service_tier_policy":"invalid"});
    let err = repo
        .update("p", patch.as_object().unwrap())
        .await
        .err()
        .unwrap();
    assert_eq!(err.code(), Some("invalid_service_tier_policy"));
    db.execute(
        "UPDATE scheduler_pools SET service_tier_policy='invalid' WHERE id='p'",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        repo.get("p").await.unwrap().unwrap().service_tier_policy,
        "follow_client"
    );
    let path = std::env::temp_dir().join(format!("{schema}.pg.ndjson.gz"));
    dump_pg_logical_ndjson_gz(&store, &path, 0).await.unwrap();
    db.execute(
        "UPDATE scheduler_pools SET service_tier_policy='force_standard' WHERE id='p'",
        &[],
    )
    .await
    .unwrap();
    let result = restore_pg_logical_ndjson_gz(&store, &path).await;
    std::fs::remove_file(path).unwrap();
    let current = repo.get("p").await.unwrap().unwrap();
    db.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    assert_eq!(
        result.unwrap_err().code.as_deref(),
        Some("backup_incompatible")
    );
    assert_eq!(current.service_tier_policy, "force_standard");
}
