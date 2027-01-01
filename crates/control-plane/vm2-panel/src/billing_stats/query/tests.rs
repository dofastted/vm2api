use super::*;

#[test]
fn health_query_minute_bucket_is_anchored_to_utc() {
    let (q, _, _) = health_query(1_797_487_200_000, 48, 30);
    assert!(
        q.sql.contains("(bucket || ':00Z')::timestamptz"),
        "{}",
        q.sql
    );
    assert!(!q.sql.contains("bucket::timestamptz"), "{}", q.sql);
}

#[test]
fn agg_rollup_query_keeps_pre_prune_hourly_accounts_and_avoids_archive_double_count() {
    let now = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
    let sealed = parse_iso("2026-12-17T14:00:00.000Z").unwrap();
    let pruned = parse_iso("2026-12-09T06:53:09.416Z").unwrap();
    let b = Bounds {
        windows: &[],
        today_start: "2026-12-16T16:00:00.000Z",
        five_h_start: "2026-12-17T10:00:00.000Z",
        seven_d_start: "2026-12-10T15:00:00.000Z",
        now,
        slot_accounts: &[],
        cut: false,
    };
    let q = agg_rollup_query(&b, sealed, Some(pruned)).expect("rollup query must stay active");
    let rollup_where = q
        .sql
        .split("FROM usage_dashboard_hourly_accounts r")
        .nth(1)
        .and_then(|s| s.split("UNION ALL").next())
        .unwrap_or("");
    assert!(
        !rollup_where.contains("r.bucket_start >="),
        "WHERE must not drop pre-prune hourly_accounts:\n{rollup_where}"
    );
    assert!(
        q.sql.contains("AS in_lifetime"),
        "must split in_lifetime from in_all:\n{}",
        q.sql
    );
    assert!(
        q.sql.contains("FALSE AS in_all") && q.sql.contains("TRUE AS in_lifetime"),
        "surviving mid-hour head scan must feed lifetime only:\n{}",
        q.sql
    );
    assert!(agg_rollup_query(&b, sealed, Some(sealed + 60_000)).is_some());

    let rows = vec![json!({
        "account_id": "acct-1",
        "vm_id": "vm-1",
        "lifetime_account_id": "life-1",
        "all_requests": 10,
        "all_total_cost": 187.5,
        "all_input_tokens": 1000,
        "all_output_tokens": 200,
        "all_cache_read_tokens": 0,
        "all_cache_creation_tokens": 0,
        "lifetime_requests": 2,
        "lifetime_total_cost": 17.5,
        "lifetime_total_tokens": 200,
    })];
    let result = assemble(
        Assemble {
            windows: &[],
            now,
            today_start: b.today_start,
            five_h_start: b.five_h_start,
            seven_d_start: b.seven_d_start,
            lifetime_rows: vec![json!({
                "account_id": "life-1",
                "total_cost": 170.0,
                "total_tokens": 1000,
            })],
            coverage: None,
        },
        unpack(&rows, false, false),
        HashMap::new(),
    );
    assert_eq!(result["total"]["total_cost"], json!(187.5));
    assert_eq!(result["accounts"][0]["total_cost"], json!(187.5));
    assert_eq!(
        result["lifetime_accounts"],
        json!([{"account_id": "life-1", "total_cost": 187.5, "total_tokens": 1200}])
    );
}

fn split_windows(now: i64) -> Vec<Value> {
    vec![
        json!({"account_id": "acct-1", "vm_id": "vm-1",
                "reset_5h": iso(now + 2 * 3_600_000 + 17 * 60_000 + 13_000),
                "reset_7d": iso(now + 3 * 86_400_000 + 41 * 60_000),
                "reset_7d_oi": iso(now - 6 * 3_600_000 - 50 * 60_000)}),
        json!({"account_id": "acct-2", "vm_id": "vm-2",
                "reset_5h": iso(now + 3_600_000 + 29 * 60_000)}),
        json!({"account_id": "acct-3", "vm_id": "vm-3"}),
    ]
}

#[test]
fn split_hours_replaces_only_the_boundary_account_tuples() {
    let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
    let sealed = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
    let windows = split_windows(now);
    let b = Bounds {
        windows: &windows,
        today_start: "2026-12-16T16:00:00.000Z",
        five_h_start: &iso(now - WINDOW_5H_MS),
        seven_d_start: &iso(now - WINDOW_7D_MS),
        now,
        slot_accounts: &[("vm-3".into(), "acct-3b".into())],
        cut: false,
    };
    let q = agg_rollup_query(&b, sealed, None).expect("rollup");
    assert!(q.sql.contains(SPLIT_KEY_ANTI_JOIN), "{}", q.sql);
    assert!(
        !q.sql.contains(
            "NOT EXISTS (SELECT 1 FROM split_hours sh WHERE sh.bucket_start = r.bucket_start)"
        ),
        "{}",
        q.sql
    );
    let keys = q.sql.split("split_hours(").next().unwrap_or("");
    assert!(keys.contains("LEFT JOIN win_exact we"), "{keys}");
    assert!(keys.contains("LEFT JOIN slot_acct fa"), "{keys}");
    assert!(keys.contains("base.k_fable = 1 AND"), "{keys}");
    assert!(keys.contains("r.has_negative = 1"), "{keys}");
    assert!(q.sql.contains("u.vm_id = ANY(sh.vm_ids)"), "{}", q.sql);
    assert!(q.sql.contains(&split_key_match_sql()), "{}", q.sql);
    let rolling = Bounds { windows: &[], ..b };
    let rq = agg_rollup_query(&rolling, sealed, None).expect("rollup");
    assert!(!rq.sql.contains("has_negative = 1"), "{}", rq.sql);
}

#[test]
fn pg_opt_text_array_and_unnest_cte_keep_params_constant_for_hundreds_of_windows() {
    assert_eq!(
        pg_opt_text_array(&[
            Some("a".into()),
            Some(String::new()),
            None,
            Some("NULL".into()),
            Some("x\"y\\z".into()),
        ]),
        r#"{"a","",NULL,"NULL","x\"y\\z"}"#
    );
    assert_eq!(
        text_bound_sql("SELECT CAST($1 AS TEXT[]), $12, $foo, $"),
        "SELECT CAST($1::text AS TEXT[]), $12::text, $foo, $"
    );
    let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
    let sealed = parse_iso("2026-12-17T15:00:00.000Z").unwrap();
    let windows: Vec<Value> = (0..341)
        .map(|i| {
            json!({
                "account_id": format!("acct-{i}"),
                "vm_id": format!("vm-{i}"),
                "reset_5h": iso(now + 3_600_000 + i * 1_000),
                "reset_7d": iso(now + 2 * 86_400_000 + i * 1_000),
            })
        })
        .collect();
    let b = Bounds {
        windows: &windows,
        today_start: "2026-12-16T16:00:00.000Z",
        five_h_start: &iso(now - WINDOW_5H_MS),
        seven_d_start: &iso(now - WINDOW_7D_MS),
        now,
        slot_accounts: &[],
        cut: false,
    };
    let q = agg_rollup_query(&b, sealed, None).expect("rollup");
    assert!(q.params.0.len() <= 25, "params={}", q.params.0.len());
    assert!(q.sql.contains("SELECT * FROM unnest("), "{}", q.sql);
}

async fn pg_schema(
    tag: &str,
) -> Option<(
    gateway_store::PgPool,
    String,
    gateway_store::PgPool,
    vm2_store::Store,
)> {
    let Some(url) = gateway_store::test_pg_url() else {
        eprintln!("skip: VM2API_TEST_PG_URL not set");
        return None;
    };
    let schema = format!(
        "{tag}_{}_{}",
        std::process::id(),
        chrono_like_ms() % 1_000_000
    );
    let admin = gateway_store::build_pg_pool(&url, 2).expect("admin pool");
    admin
        .get()
        .await
        .expect("admin conn")
        .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
        .await
        .expect("create schema");
    let sep = if url.contains('?') { '&' } else { '?' };
    let schema_url = format!("{url}{sep}options=-csearch_path%3D{schema}");
    vm2_store::migrations::apply_migrations(
        &gateway_store::StoreConfig {
            database_url: Some(schema_url.clone()),
            ..Default::default()
        },
        &vm2_store::migrations::MigrateOptions {
            source: vm2_store::migrations::MigrationSource::Embedded,
            lock_scope: vm2_store::migrations::LockScope::Schema,
            ..Default::default()
        },
    )
    .await
    .expect("migrate");
    let pool = gateway_store::build_pg_pool(&schema_url, 4).expect("pool");
    let store = vm2_store::Store::new(
        vm2_store::pool::Db::from_pool(pool.clone()),
        Arc::new(vm2_store::time::SystemClock),
        vm2_store::config::CacheConfig {
            disabled: true,
            ..vm2_store::config::CacheConfig::from_env()
        },
        vm2_store::secure::SecretBox::new(None),
    );
    Some((admin, schema, pool, store))
}

async fn drop_schema(admin: &gateway_store::PgPool, schema: &str) {
    admin
        .get()
        .await
        .expect("admin conn")
        .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
        .await
        .expect("drop schema");
}

async fn aggregate(deps: &crate::usage::UsageDeps) {
    let state = crate::aggregator::AggState::new();
    let opts = crate::aggregator::AggOptions {
        full_backfill: true,
        ..Default::default()
    };
    while crate::aggregator::run_aggregation(deps, &state, opts)
        .await
        .expect("aggregate")
        .reason
        == Some("lock_busy")
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_split_hours_rewrite_matches_raw_scan() {
    let Some((admin, schema, pool, store)) = pg_schema("billsplit").await else {
        return;
    };
    let c = pool.get().await.expect("conn");
    let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
    c.batch_execute(&format!(
            "INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               usage_account_id, model, pricing_model, input_tokens, output_tokens, cache_read_tokens,
               cache_creation_tokens, input_cost, output_cost, cache_read_cost, cache_creation_cost, total_cost)
             SELECT 'r'||g, 'q'||g,
               to_char(to_timestamp(({now} - g * 420000 - (g % 13) * 1000) / 1000.0) AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"'),
               CASE WHEN g % 17 = 0 THEN 500 ELSE 200 END,
               CASE WHEN g % 29 = 0 THEN NULL ELSE 'vm-'||(g % 6) END,
               CASE WHEN g % 6 = 5 THEN 'craggemini' ELSE 'claude' END,
               CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
               CASE WHEN g % 6 = 3 THEN 'vm-3' ELSE 'acct-'||(g % 6) END,
               CASE WHEN g % 19 = 0 THEN 'life-'||(g % 6) END,
               CASE WHEN g % 5 = 0 THEN 'claude-fable-5-2' ELSE 'claude-sonnet-5-5' END, 'claude-sonnet-5-5',
               100 + g % 50, 20 + g % 9, g % 300, g % 40,
               0.01 * (g % 7), 0.02 * (g % 5), 0.001 * (g % 11), 0.003 * (g % 3),
               0.01 * (g % 7) + 0.02 * (g % 5) + 0.001 * (g % 11) + 0.003 * (g % 3)
             FROM generate_series(1, 1100) g;
             INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               model, pricing_model, input_tokens, output_tokens, input_cost, total_cost)
             VALUES ('neg1', 'qneg1', '{}', 200, 'vm-1', 'claude', 'acct-1', 'acct-1', 'claude-sonnet-5-5',
               'claude-sonnet-5-5', -40, 0, -0.75, -0.75);
             -- Neighbours that must stay on the rollup: another lifetime of the negative tuple's
             -- hour, and acct-2 on vm-1 (same lifetime, fable like acct-1's g=25 row) in the hour
             -- acct-1's 5h boundary splits.
             INSERT INTO usage_logs (id, request_id, created_at, status, vm_id, via, account_id, final_account_id,
               usage_account_id, model, pricing_model, input_tokens, output_tokens, input_cost, total_cost)
             VALUES ('life9', 'qlife9', '{}', 200, 'vm-1', 'claude', 'acct-1', 'acct-1', 'life-9',
               'claude-sonnet-5-5', 'claude-sonnet-5-5', 70, 7, 0.31, 0.31),
               ('a2v1', 'qa2v1', '{}', 200, 'vm-1', 'claude', 'acct-2', 'acct-2', 'acct-1',
               'claude-fable-5-2', 'claude-sonnet-5-5', 90, 9, 0.47, 0.47);
             UPDATE usage_logs SET actual_cost = total_cost * 1.5;
             INSERT INTO settings (key, value) VALUES ('dashboard_rollup_schema_version', '2')
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;",
            iso(now - 26 * 3_600_000 - 11 * 60_000),
            iso(now - 26 * 3_600_000 - 2 * 60_000),
            iso(now - 2 * 3_600_000 - 41 * 60_000)
        ))
        .await
        .expect("seed");
    drop(c);
    let deps = crate::usage::UsageDeps::new(store);
    aggregate(&deps).await;
    let c = pool.get().await.expect("conn");
    let state = crate::aggregator::read_rollup_state(&c)
        .await
        .expect("state");
    assert!(state.ready, "rollup must be ready");
    let sealed = state.sealed_hour_ms.expect("sealed");
    let windows = split_windows(now);
    let five = iso(now - WINDOW_5H_MS);
    let seven = iso(now - WINDOW_7D_MS);
    let folds = [("vm-3".to_owned(), "acct-3b".to_owned())];
    let sorted = |mut rows: Vec<Value>| {
        rows.sort_by_key(|r| r.to_string());
        rows
    };
    for (label, wins) in [("aligned", &windows[..]), ("rolling", &[][..])] {
        let b = Bounds {
            windows: wins,
            today_start: "2026-12-16T16:00:00.000Z",
            five_h_start: &five,
            seven_d_start: &seven,
            now,
            slot_accounts: &folds,
            cut: false,
        };
        let new_q = agg_rollup_query(&b, sealed, state.pruned_through_ms).expect("agg");
        let new_rows = sorted(run(&c, &new_q).await.expect("new agg"));
        let raw_rows = sorted(run(&c, &rollup_query(&b)).await.expect("raw"));
        let strip = |rows: &[Value]| -> Vec<Value> {
            rows.iter()
                .map(|r| {
                    let mut m = r.as_object().cloned().unwrap_or_default();
                    m.retain(|k, _| !k.starts_with("lifetime_") || k == "lifetime_account_id");
                    Value::Object(m)
                })
                .collect()
        };
        assert_eq!(new_rows.len(), raw_rows.len(), "{label}: row count");
        let (n, r) = (strip(&new_rows), strip(&raw_rows));
        for (a, e) in n.iter().zip(&r) {
            for (k, ev) in e.as_object().unwrap() {
                let av = &a[k];
                match (av.as_f64(), ev.as_f64()) {
                    (Some(x), Some(y)) => {
                        assert!((x - y).abs() < 1e-9, "{label}: {k} {x} != {y}\n{a}\n{e}")
                    }
                    _ => assert_eq!(av, ev, "{label}: {k}"),
                }
            }
        }
        if label == "aligned" {
            let plan: Value = c
                .query_one(
                    &format!(
                        "EXPLAIN (ANALYZE, FORMAT JSON) {}",
                        text_bound_sql(&new_q.sql)
                    ),
                    &new_q
                        .params
                        .0
                        .iter()
                        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
                        .collect::<Vec<_>>(),
                )
                .await
                .expect("explain")
                .get(0);
            assert!(plan.to_string().contains("split_keys"), "{plan}");
        }
    }
    let stats = BillingStats::new(Arc::new(deps));
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = calls.clone();
    stats.set_slot_accounts(Arc::new(move || {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        folds.to_vec()
    }));
    let gemini = stats.get_rolling_unfolded(true).await.expect("unfolded");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let vms = stats.get(&[], true).await.expect("folded");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    for out in [&gemini, &vms] {
        assert!(out["lifetime_accounts"].is_array(), "{out}");
        assert!(
            out["accounts"].as_array().is_some_and(|a| !a.is_empty()),
            "{out}"
        );
    }
    let acc_ids = |v: &Value| -> Vec<String> {
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| to_js_string(&r["account_id"]))
            .collect()
    };
    assert!(acc_ids(&vms).iter().any(|a| a == "acct-3b"), "{vms}");
    assert!(!acc_ids(&gemini).iter().any(|a| a == "acct-3b"), "{gemini}");
    drop(c);
    drop_schema(&admin, &schema).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pg_usage_since_owner_change_leaves_out_the_previous_tenant() {
    let Some((admin, schema, pool, store)) = pg_schema("billowner").await else {
        return;
    };
    let now = parse_iso("2026-12-17T15:20:00.000Z").unwrap();
    let recent = parse_iso("2026-12-17T12:30:00.000Z").unwrap();
    let earlier = parse_iso("2026-12-14T09:30:00.000Z").unwrap();
    let c = pool.get().await.expect("conn");
    c.batch_execute(
            r#"INSERT INTO usage_logs (id, request_id, created_at, duration_ms, status, vm_id, via, account_id,
               final_account_id, model, pricing_model, input_tokens, total_cost, actual_cost, image_billing_snapshot)
             SELECT id, id, at, ms, 200, vm, via, 'acct', 'acct', 'claude-sonnet-5-5', 'claude-sonnet-5-5', 1,
               cost, cost, CASE WHEN via = 'codex-images' THEN '{"v":1,"locked":true,"mode":"per_image"}'::jsonb END
             FROM (VALUES
               -- Changed tenants at 12:30 today.
               ('a0', 'vm-1', 'claude', '2026-12-11T08:00:00.000Z', 1000, 256),
               ('a1', 'vm-1', 'claude', '2026-12-17T11:00:00.000Z', 1000, 1),
               ('a2', 'vm-1', 'claude', '2026-12-17T12:10:00.000Z', 1000, 2),
               -- Started at 12:20 for the previous tenant.
               ('a3', 'vm-1', 'claude', '2026-12-17T12:40:00.000Z', 1200000, 4),
               ('a4', 'vm-1', 'claude', '2026-12-17T12:45:00.000Z', 300000, 8),
               -- Started the moment the slot changed hands.
               ('a5', 'vm-1', 'claude', '2026-12-17T12:31:00.000Z', 60000, 16),
               ('a6', 'vm-1', 'claude', '2026-12-17T13:05:00.000Z', NULL, 32),
               -- An image key's row is dated by its start.
               ('a7', 'vm-1', 'codex-images', '2026-12-17T12:32:00.000Z', 300000, 64),
               ('a8', 'vm-1', 'claude', '2026-12-17T15:10:00.000Z', 1000, 128),
               -- Changed tenants at 09:30 three days ago.
               ('b1', 'vm-2', 'claude', '2026-12-14T09:10:00.000Z', 1000, 1),
               ('b2', 'vm-2', 'claude', '2026-12-14T10:10:00.000Z', 2700000, 2),
               ('b3', 'vm-2', 'claude', '2026-12-14T10:20:00.000Z', 1000, 4),
               ('b4', 'vm-2', 'claude', '2026-12-14T11:20:00.000Z', 1000, 64),
               ('b5', 'vm-2', 'claude', '2026-12-16T03:00:00.000Z', 1000, 16),
               ('b6', 'vm-2', 'claude', '2026-12-17T14:00:00.000Z', 1000, 32),
               -- Never changed tenants.
               ('c1', 'vm-3', 'claude', '2026-12-14T09:10:00.000Z', 1000, 1),
               ('c2', 'vm-3', 'claude', '2026-12-17T14:00:00.000Z', 1000, 2),
               -- A Gemini environment, and a slot with the same bare id.
               ('g1', 'env', 'craggemini', '2026-12-17T12:00:00.000Z', 1000, 1),
               ('g2', 'env', 'craggemini', '2026-12-17T13:00:00.000Z', 1000, 2),
               ('g3', 'gemini:env', 'gemini-images', '2026-12-17T13:10:00.000Z', 1000, 4),
               ('g4', 'env', 'claude', '2026-12-17T13:00:00.000Z', 1000, 8)
             ) t(id, vm, via, at, ms, cost);
             INSERT INTO credential_lifecycles (lifecycle_id, credential_key, provider, slot_id, status,
               loaded_at, last_used_at, end_reason, created_at, updated_at)
             VALUES ('old', 'acct', 'anthropic', 'vm-2', 'superseded', '2026-12-01T00:00:00.000Z',
               '2026-12-14T10:10:00.000Z', 'owner_changed', '2026-12-01T00:00:00.000Z', '2026-12-14T10:10:00.000Z');
             INSERT INTO settings (key, value) VALUES ('dashboard_rollup_schema_version', '2')
               ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;"#,
        )
        .await
        .expect("seed");
    let deps = Arc::new(crate::usage::UsageDeps::new(store.clone()));
    let stats = BillingStats::new(deps.clone());
    let cuts =
        [("vm-1", recent), ("vm-2", earlier), ("gemini:env", recent)].map(|(vm, since_ms)| {
            OwnerCut {
                vm: vm.to_owned(),
                since_ms,
            }
        });
    let aligned = [json!({"account_id": "acct", "vm_id": "vm-1",
            "reset_5h": "2026-12-17T17:58:00.000Z"})];
    let costs = |out: &Value| -> std::collections::BTreeMap<String, [f64; 4]> {
        out["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                let cost = |k: &str| r[k].as_f64().unwrap();
                (
                    to_js_string(&r["vm_id"]),
                    [
                        cost("total_cost"),
                        cost("today_cost"),
                        cost("window_7d_cost"),
                        cost("window_5h_cost"),
                    ],
                )
            })
            .collect()
    };
    let health = |out: &Value, vm: &str| -> f64 {
        let rows = out["accounts"].as_array().unwrap();
        let row = rows.iter().find(|r| r["vm_id"] == vm).unwrap();
        let buckets = row["health_24h"].as_array().unwrap();
        buckets.iter().map(|b| b[0].as_f64().unwrap()).sum()
    };
    for (step, vm_2) in [
        ("logs", 4.0 + 64.0 + 16.0 + 32.0),
        ("rollup", 4.0 + 64.0 + 16.0 + 32.0),
        ("pruned", 64.0 + 16.0 + 32.0),
    ] {
        match step {
            "rollup" => {
                aggregate(&deps).await;
                let state = crate::aggregator::read_rollup_state(&c).await.unwrap();
                assert!(state.ready, "{state:?}");
            }
            "pruned" => c
                .batch_execute(
                    "DELETE FROM usage_logs WHERE created_at < '2026-12-15T00:00:00.000Z';
                         INSERT INTO settings (key, value)
                           VALUES ('usage_logs_pruned_through', '\"2026-12-15T00:00:00.000Z\"');",
                )
                .await
                .unwrap(),
            _ => {}
        }
        for (windows, five_h) in [(&[][..], 248.0), (&aligned[..], 160.0)] {
            let out = stats
                .compute_since_owner_change(windows, &cuts, now, true)
                .await
                .unwrap();
            assert_eq!(
                costs(&out),
                [
                    ("gemini:env".to_owned(), [6.0; 4]),
                    ("vm-1".to_owned(), [248.0, 248.0, 248.0, five_h]),
                    ("vm-2".to_owned(), [vm_2, 32.0, vm_2, 32.0]),
                ]
                .into(),
                "{step}"
            );
            assert_eq!(health(&out, "vm-1"), 5.0, "{step}");
            let shared = stats.compute(windows, now, true).await.unwrap();
            let all = costs(&shared);
            assert_eq!(all["vm-1"][0], 511.0, "{step}");
            assert_eq!(all["vm-2"][0], 119.0, "{step}");
            assert_eq!(all["vm-3"], [3.0, 2.0, 3.0, 2.0], "{step}");
            assert_eq!(health(&shared, "vm-1"), 8.0, "{step}");
        }
        let (vm, day) = (Some("vm-1"), json!(1));
        let hour = [
            json!("2026-12-17T12:00:00.000Z"),
            json!("2026-12-17T12:59:59.999Z"),
        ];
        for (since, by_model, last_day, last_hour) in [
            (Some(recent), 248.0, 248.0, 88.0),
            (
                None,
                if step == "pruned" { 255.0 } else { 511.0 },
                255.0,
                94.0,
            ),
        ] {
            let sum = |rows: &[Value]| -> f64 {
                rows.iter().map(|r| r["total_cost"].as_f64().unwrap()).sum()
            };
            let models = crate::slot_usage::cost_by_model(&store, vm, None, since)
                .await
                .unwrap();
            assert_eq!(sum(&models), by_model, "{step} {since:?}");
            let days = crate::slot_usage::vm_usage_stats(&store, vm, &day, now, since)
                .await
                .unwrap();
            for k in ["history", "models", "endpoints"] {
                let rows = days[k].as_array().unwrap();
                assert_eq!(sum(rows), last_day, "{step} {since:?} {k}");
            }
            let window = crate::slot_usage::cost_between(
                &store,
                Some(&hour[0]),
                Some(&hour[1]),
                vm,
                None,
                since,
            )
            .await
            .unwrap();
            assert_eq!(
                window["total_cost"].as_f64(),
                Some(last_hour),
                "{step} {since:?}"
            );
        }
    }
    drop(c);
    drop_schema(&admin, &schema).await;
}

fn chrono_like_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
