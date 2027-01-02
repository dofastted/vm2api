use super::*;
use crate::handlers::slots::detail::{
    BillingScope, ClosedWindowMeta, DetailFacts, OpenWindowSnapshot,
};

#[tokio::test]
async fn pg_fill_detail_usage_merges_hourly_rollups_and_survives_usage_log_pruning() {
    let Some(url) = gateway_store::test_pg_url() else {
        return;
    };
    let schema = format!(
        "su_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    );
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    admin
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();

    let scoped_url = if url.contains('?') {
        format!("{url}&options=-csearch_path%3D{schema}")
    } else {
        format!("{url}?options=-csearch_path%3D{schema}")
    };
    let cfg = gateway_store::StoreConfig {
        database_url: Some(scoped_url.clone()),
        ..Default::default()
    };
    vm2_store::migrations::apply_migrations(
        &cfg,
        &vm2_store::migrations::MigrateOptions {
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .expect("apply migrations");
    let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("build scoped pool");
    let store = Store::new(
        vm2_store::pool::Db::from_pool(pool),
        std::sync::Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig::from_env(),
        vm2_store::secure::SecretBox::new(None),
    );

    let w = store.db().write().await.unwrap();
    w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ('usage_logs_pruned_through', '\"2026-12-20T07:00:00Z\"', '2026-12-20T07:00:00.000Z')",
            &[],
        )
        .await
        .unwrap();
    w.execute(
            "INSERT INTO usage_dashboard_hourly_accounts (
                bucket_start, account_id, vm_id, lifetime_account_id, is_fable, has_negative,
                total_requests, sla_success, sla_errors, unpriced,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost
             ) VALUES (
                '2026-12-20T05:00:00Z'::timestamptz, 'acct-a', 'vm-01', 'acct-a', 0, 0,
                12, 11, 1, 0,
                1000, 500, 2000, 100, 3100,
                2.0, 4.0, 0.5, 0.5, 7.0
             )",
            &[],
        )
        .await
        .unwrap();
    w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES (
                'log-1', '2026-12-20T08:30:00.000Z', '/v1/messages', 'POST', 200, 'vm-01', 'acct-a', 'acct-a',
                2000, 1000, 4000, 200,
                3.0, 6.0, 1.0, 1.0, 11.0
             )",
            &[],
        )
        .await
        .unwrap();
    drop(w);

    let now = vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap();
    let end_ms = vm2_core::jscompat_local::time::date_parse("2026-12-20T10:00:00.000Z").unwrap();
    let scope = BillingScope {
        vm_id: Some(json!("vm-01")),
        account_id: Some(json!("acct-a")),
        credential_key: Some("anthropic:acct-a".into()),
        provider: "anthropic".into(),
        owner_user_id: None,
        lifecycle_id: None,
        credential_loaded_at_ms: None,
        caller_role: "admin".into(),
        closed_windows: vec![("5h", json!("2026-12-20T05:00:00.000Z"), end_ms - 1.0)],
        closed_window_meta: vec![ClosedWindowMeta {
            key: "5h",
            start: "2026-12-20T05:00:00.000Z".into(),
            end: "2026-12-20T10:00:00.000Z".into(),
            used_ratio: 0.75,
            coverage_complete: true,
        }],
        open_windows: vec![OpenWindowSnapshot {
            key: "5h",
            start: "2026-12-20T10:00:00.000Z".into(),
            end: "2026-12-20T15:00:00.000Z".into(),
            used_ratio: 0.4,
            period: json!({ "requests": 5, "total_cost": 8.0, "input_tokens": 500, "output_tokens": 250 }),
            unpriced: 0,
            coverage_complete: true,
        }],
        has_cost: true,
        owner_change: None,
        now,
    };

    let mut facts1 = DetailFacts::default();
    fill_detail_usage(&store, &scope, &mut facts1).await;
    assert_eq!(facts1.prev_window_costs["5h"]["requests"], json!(13));
    assert_eq!(facts1.prev_window_costs["5h"]["total_cost"], json!(18));
    assert_eq!(facts1.persisted_window_summaries.len(), 2);

    let w = store.db().write().await.unwrap();
    w.execute("DELETE FROM usage_logs", &[]).await.unwrap();
    w.execute("DELETE FROM usage_dashboard_hourly_accounts", &[])
        .await
        .unwrap();
    drop(w);

    let mut facts2 = DetailFacts::default();
    fill_detail_usage(&store, &scope, &mut facts2).await;
    let closed = facts2
        .persisted_window_summaries
        .iter()
        .find(|r| r.window_kind == "5h" && r.status == "closed")
        .expect("persisted closed 5h summary survived log pruning");
    assert_eq!(closed.requests, 13);
    assert_eq!(closed.total_cost, 18.0);
    assert_eq!(closed.estimated_total_usd, Some(24.0));

    drop(store);
    let _ = admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await;
}

#[test]
fn plan_rollup_partition_never_overcounts_sub_hour_boundaries() {
    let ts = |iso: &str| vm2_core::jscompat_local::time::date_parse(iso).unwrap() as i64;
    assert_eq!(
        plan_rollup_partition(
            ts("2026-12-20T05:00:00.000Z"),
            ts("2026-12-20T09:59:59.999Z"),
            ts("2026-12-20T07:00:00.000Z"),
        ),
        RollupPartition {
            rollup_range: Some((
                ts("2026-12-20T05:00:00.000Z"),
                ts("2026-12-20T07:00:00.000Z")
            )),
            raw_start_ms: Some(ts("2026-12-20T07:00:00.000Z")),
            coverage_complete: true,
        }
    );

    assert_eq!(
        plan_rollup_partition(
            ts("2026-12-20T05:23:00.000Z"),
            ts("2026-12-20T10:22:59.999Z"),
            ts("2026-12-20T07:00:00.000Z"),
        ),
        RollupPartition {
            rollup_range: Some((
                ts("2026-12-20T06:00:00.000Z"),
                ts("2026-12-20T07:00:00.000Z")
            )),
            raw_start_ms: Some(ts("2026-12-20T07:00:00.000Z")),
            coverage_complete: false,
        }
    );

    assert_eq!(
        plan_rollup_partition(
            ts("2026-12-20T05:23:00.000Z"),
            ts("2026-12-20T10:22:59.999Z"),
            ts("2026-12-20T05:45:00.000Z"),
        ),
        RollupPartition {
            rollup_range: None,
            raw_start_ms: Some(ts("2026-12-20T05:23:00.000Z")),
            coverage_complete: false,
        }
    );

    assert_eq!(
        plan_rollup_partition(
            ts("2026-12-20T05:00:00.000Z"),
            ts("2026-12-20T10:22:59.999Z"),
            ts("2026-12-20T12:00:00.000Z"),
        ),
        RollupPartition {
            rollup_range: Some((
                ts("2026-12-20T05:00:00.000Z"),
                ts("2026-12-20T10:00:00.000Z")
            )),
            raw_start_ms: None,
            coverage_complete: false,
        }
    );

    assert_eq!(
        plan_rollup_partition(
            ts("2026-12-20T05:23:00.000Z"),
            ts("2026-12-20T10:22:59.999Z"),
            ts("2026-12-20T05:00:00.000Z"),
        ),
        RollupPartition {
            rollup_range: None,
            raw_start_ms: Some(ts("2026-12-20T05:23:00.000Z")),
            coverage_complete: true,
        }
    );
}

#[tokio::test]
async fn pg_mid_hour_boundary_no_overcount_and_reused_slot_loaded_at_isolation() {
    let Some(url) = gateway_store::test_pg_url() else {
        return;
    };
    let schema = format!(
        "sub_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    );
    let (admin, conn) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(conn);
    admin
        .batch_execute(&format!("CREATE SCHEMA {schema}"))
        .await
        .unwrap();

    let scoped_url = if url.contains('?') {
        format!("{url}&options=-csearch_path%3D{schema}")
    } else {
        format!("{url}?options=-csearch_path%3D{schema}")
    };
    let cfg = gateway_store::StoreConfig {
        database_url: Some(scoped_url.clone()),
        ..Default::default()
    };
    vm2_store::migrations::apply_migrations(
        &cfg,
        &vm2_store::migrations::MigrateOptions {
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .expect("apply migrations");
    let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("build scoped pool");
    let store = Store::new(
        vm2_store::pool::Db::from_pool(pool),
        std::sync::Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig::from_env(),
        vm2_store::secure::SecretBox::new(None),
    );

    let w = store.db().write().await.unwrap();
    w.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES ('usage_logs_pruned_through', '\"2026-12-20T07:00:00Z\"', '2026-12-20T07:00:00.000Z')",
            &[],
        )
        .await
        .unwrap();
    w.execute(
            "INSERT INTO usage_dashboard_hourly_accounts (
                bucket_start, account_id, vm_id, lifetime_account_id, is_fable, has_negative,
                total_requests, sla_success, sla_errors, unpriced,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, prompt_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost
             ) VALUES
             ('2026-12-20T05:00:00Z'::timestamptz, 'acct-mid', 'vm-mid', 'acct-mid', 0, 0,
              99, 99, 0, 0, 10000, 5000, 0, 0, 10000, 20.0, 30.0, 0.0, 0.0, 50.0),
             ('2026-12-20T06:00:00Z'::timestamptz, 'acct-mid', 'vm-mid', 'acct-mid', 0, 0,
              4, 4, 0, 0, 400, 200, 0, 0, 400, 4.0, 6.0, 0.0, 0.0, 10.0)",
            &[],
        )
        .await
        .unwrap();
    w.execute(
            "INSERT INTO usage_logs (
                id, created_at, path, method, status, vm_id, account_id, final_account_id,
                input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
                input_cost, output_cost, cache_read_cost, cache_creation_cost, actual_cost
             ) VALUES
             ('mid-live', '2026-12-20T08:30:00.000Z', '/v1/messages', 'POST', 200, 'vm-mid', 'acct-mid', 'acct-mid',
              500, 250, 0, 0, 2.0, 3.0, 0.0, 0.0, 5.0),
             ('reuse-old', '2026-12-20T07:30:00.000Z', '/v1/responses', 'POST', 200, 'vm-reuse', 'org-shared', 'org-shared',
              2000, 1000, 0, 0, 8.0, 12.0, 0.0, 0.0, 20.0),
             ('reuse-new', '2026-12-20T09:00:00.000Z', '/v1/responses', 'POST', 200, 'vm-reuse', 'org-shared', 'org-shared',
              1500, 750, 0, 0, 6.0, 9.0, 0.0, 0.0, 15.0)",
            &[],
        )
        .await
        .unwrap();
    drop(w);

    let now = vm2_core::jscompat_local::time::date_parse("2026-12-20T12:00:00.000Z").unwrap();

    let end_mid = vm2_core::jscompat_local::time::date_parse("2026-12-20T10:23:00.000Z").unwrap();
    let scope_mid = BillingScope {
        vm_id: Some(json!("vm-mid")),
        account_id: Some(json!("acct-mid")),
        credential_key: Some("anthropic:acct-mid".into()),
        provider: "anthropic".into(),
        caller_role: "admin".into(),
        closed_windows: vec![("5h", json!("2026-12-20T05:23:00.000Z"), end_mid - 1.0)],
        closed_window_meta: vec![ClosedWindowMeta {
            key: "5h",
            start: "2026-12-20T05:23:00.000Z".into(),
            end: "2026-12-20T10:23:00.000Z".into(),
            used_ratio: 0.5,
            coverage_complete: true,
        }],
        has_cost: true,
        now,
        ..Default::default()
    };
    let mut facts_mid = DetailFacts::default();
    fill_detail_usage(&store, &scope_mid, &mut facts_mid).await;
    assert_eq!(facts_mid.prev_window_costs["5h"]["total_cost"], json!(15));
    assert_eq!(facts_mid.prev_window_costs["5h"]["requests"], json!(5));
    assert_eq!(
        facts_mid.prev_window_costs["5h"]["partial_rollup_gap"],
        json!(true)
    );
    let mid_rec = facts_mid
        .persisted_window_summaries
        .iter()
        .find(|r| r.window_kind == "5h")
        .expect("persisted mid-hour summary");
    assert_eq!(mid_rec.total_cost, 15.0);
    assert!(!mid_rec.coverage_complete);
    assert_eq!(mid_rec.estimated_total_usd, None);

    let end_reuse = vm2_core::jscompat_local::time::date_parse("2026-12-20T10:00:00.000Z").unwrap();
    let loaded_b =
        vm2_core::jscompat_local::time::date_parse("2026-12-20T08:00:00.000Z").unwrap() as i64;
    let scope_reuse = BillingScope {
        vm_id: Some(json!("vm-reuse")),
        account_id: Some(json!("org-shared")),
        credential_key: Some("openai:org-shared:member-b@example.com".into()),
        provider: "openai".into(),
        credential_loaded_at_ms: Some(loaded_b),
        caller_role: "admin".into(),
        closed_windows: vec![("5h", json!("2026-12-20T05:00:00.000Z"), end_reuse - 1.0)],
        closed_window_meta: vec![ClosedWindowMeta {
            key: "5h",
            start: "2026-12-20T05:00:00.000Z".into(),
            end: "2026-12-20T10:00:00.000Z".into(),
            used_ratio: 0.6,
            coverage_complete: true,
        }],
        has_cost: true,
        now,
        ..Default::default()
    };
    let mut facts_reuse = DetailFacts::default();
    fill_detail_usage(&store, &scope_reuse, &mut facts_reuse).await;
    assert_eq!(facts_reuse.prev_window_costs["5h"]["total_cost"], json!(15));
    assert_eq!(facts_reuse.prev_window_costs["5h"]["requests"], json!(1));
    let reuse_rec = facts_reuse
        .persisted_window_summaries
        .iter()
        .find(|r| r.credential_key == "openai:org-shared:member-b@example.com")
        .expect("persisted reused-slot summary");
    assert_eq!(reuse_rec.total_cost, 15.0);
    assert_eq!(reuse_rec.requests, 1);
    assert!(!reuse_rec.coverage_complete);

    let loaded_c =
        vm2_core::jscompat_local::time::date_parse("2026-12-20T10:30:00.000Z").unwrap() as i64;
    let scope_c = BillingScope {
        credential_key: Some("openai:org-shared:member-c@example.com".into()),
        credential_loaded_at_ms: Some(loaded_c),
        ..scope_reuse
    };
    let mut facts_c = DetailFacts::default();
    fill_detail_usage(&store, &scope_c, &mut facts_c).await;
    assert!(!facts_c.prev_window_costs.contains_key("5h"));
    assert!(facts_c.persisted_window_summaries.is_empty());

    drop(store);
    let _ = admin
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await;
}
