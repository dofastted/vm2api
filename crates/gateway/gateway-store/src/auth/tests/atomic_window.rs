use super::*;
use crate::cache::GatewayCacheConfig;
use crate::db::build_pg_pool;
use crate::db::test_pg::IsolatedPgSchema;
use crate::traits::AuthStore;

#[tokio::test]
async fn billing_ledger_rejects_a_conflicting_type_and_can_retry() {
    let Some(pg) = IsolatedPgSchema::open("auth_ledger_type", 2).await else {
        return;
    };
    let client = pg.pool.get().await.unwrap();
    let ready = AtomicBool::new(false);
    client
        .batch_execute("CREATE TYPE billing_applied_ops AS ENUM ('conflict')")
        .await
        .unwrap();
    assert!(ensure_billing_ops_table_pg(&client, &ready).await.is_err());
    assert!(!ready.load(std::sync::atomic::Ordering::Acquire));
    client
        .batch_execute("DROP TYPE billing_applied_ops")
        .await
        .unwrap();
    ensure_billing_ops_table_pg(&client, &ready).await.unwrap();
    assert!(ready.load(std::sync::atomic::Ordering::Acquire));
}

#[tokio::test]
async fn redisless_dual_process_concurrent_pg_billing_preserves_every_cent_and_rolls_windows_atomically()
 {
    let Some(pg) = IsolatedPgSchema::open("auth_atomic", 8).await else {
        return;
    };
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 0, deleted_at TEXT);
                 CREATE TABLE groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 CREATE TABLE api_keys (
                    id TEXT PRIMARY KEY,
                    name TEXT,
                    key_hash TEXT,
                    key_prefix TEXT,
                    key_suffix TEXT,
                    user_id TEXT,
                    status TEXT DEFAULT 'active',
                    allowed_vms TEXT DEFAULT '[]',
                    vm_pool_id TEXT,
                    allowed_models TEXT DEFAULT '[]',
                    quota DOUBLE PRECISION DEFAULT 0,
                    quota_used DOUBLE PRECISION DEFAULT 0,
                    rate_limit_5h DOUBLE PRECISION DEFAULT 0,
                    usage_5h DOUBLE PRECISION DEFAULT 0,
                    window_5h_start TEXT,
                    rate_limit_1d DOUBLE PRECISION DEFAULT 0,
                    usage_1d DOUBLE PRECISION DEFAULT 0,
                    window_1d_start TEXT,
                    rate_limit_7d DOUBLE PRECISION DEFAULT 0,
                    usage_7d DOUBLE PRECISION DEFAULT 0,
                    window_7d_start TEXT,
                    max_concurrency BIGINT DEFAULT 0,
                    category TEXT DEFAULT 'oauth',
                    group_type TEXT DEFAULT 'all',
                    group_id BIGINT,
                    expires_at TEXT,
                    quota_requests BIGINT DEFAULT 0,
                    quota_requests_used BIGINT DEFAULT 0,
                    requests BIGINT DEFAULT 0,
                    tokens_in BIGINT DEFAULT 0,
                    tokens_out BIGINT DEFAULT 0,
                    cache_read_tokens BIGINT DEFAULT 0,
                    cache_creation_tokens BIGINT DEFAULT 0,
                    rpm BIGINT DEFAULT 0,
                    owner_id TEXT,
                    permission_tier TEXT,
                    pool_binding_mode TEXT,
                    default_pool_id TEXT,
                    api_endpoint_id TEXT,
                    allowed_endpoints TEXT,
                    allowed_gemini_envs TEXT,
                    created_at TEXT,
                    last_used_at TEXT,
                    updated_at TEXT,
                    deleted_at TEXT
                );
                INSERT INTO api_keys (id, key_hash, status, quota)
                VALUES ('k-race-1', 'hash-race-1', 'active', 100.0);",
            )
            .await
            .unwrap();
    }

    // Two completely independent GatewayAuthStore instances without Redis (simulating Rust + sibling writer)
    let db_a = pg.db();
    let pool_b = build_pg_pool(&pg.url, 8).unwrap();
    let db_b = StoreDatabase::Postgres(pool_b.clone());
    let store_a = GatewayAuthStore::new(
        db_a.clone(),
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig {
            write_behind_enabled: false,
            ..AuthStoreConfig::default()
        },
    );
    let store_b = GatewayAuthStore::new(
        db_b,
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig {
            write_behind_enabled: false,
            ..AuthStoreConfig::default()
        },
    );

    let base_ms: u64 = 1_796_601_600_000; // 2026-12-07T00:00:00.000Z
    let mut handles = Vec::new();
    for i in 0..40u64 {
        let st = if i % 2 == 0 {
            Arc::clone(&store_a)
        } else {
            Arc::clone(&store_b)
        };
        handles.push(tokio::spawn(async move {
            st.record_billing_delta(BillingDelta {
                api_key_id: CompactString::const_new("k-race-1"),
                requests: 1,
                tokens_in: 100,
                tokens_out: 50,
                cache_read: 20,
                cache_write: 10,
                cost_usd: 0.25,
                now_ms: base_ms + (i * 10),
                force_sync_flush: true,
            })
            .await
            .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let ops: i64 = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one("SELECT count(*) FROM billing_applied_ops", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(ops, 40);

    // Verify 40 concurrent dual-instance writes produced ZERO lost updates!
    let check_row = |pool: deadpool_postgres::Pool| async move {
        let client = pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT requests, quota_requests_used, tokens_in, tokens_out,
                        quota_used, usage_5h, window_5h_start, usage_1d, usage_7d
                 FROM api_keys WHERE id = 'k-race-1'",
                &[],
            )
            .await
            .unwrap();
        (
            r.get::<_, i64>(0),
            r.get::<_, i64>(1),
            r.get::<_, i64>(2),
            r.get::<_, i64>(3),
            r.get::<_, f64>(4),
            r.get::<_, f64>(5),
            r.get::<_, Option<String>>(6),
            r.get::<_, f64>(7),
            r.get::<_, f64>(8),
        )
    };

    let (reqs, q_reqs, t_in, t_out, q_used, u5h, w5_start, u1d, u7d) =
        check_row(pg.pool.clone()).await;
    assert_eq!(reqs, 40);
    assert_eq!(q_reqs, 40);
    assert_eq!(t_in, 4_000);
    assert_eq!(t_out, 2_000);
    assert!((q_used - 10.0).abs() < 1e-9);
    assert!((u5h - 10.0).abs() < 1e-9);
    assert!((u1d - 10.0).abs() < 1e-9);
    assert!((u7d - 10.0).abs() < 1e-9);
    let initial_w5_ms = parse_iso_to_ms(w5_start.as_deref().unwrap()).unwrap();

    // 1ms BEFORE 5h window expiry -> still accumulates into `usage_5h`!
    let before_5h_iso = ms_to_iso(initial_w5_ms + WINDOW_5H_MS - 1);
    let tbl_ready_before = AtomicBool::new(false);
    commit_billing_ops_pg(
        &pg.pool,
        &[(
            "op-before-5h-1".to_string(),
            AccumulatedBillingDelta {
                key_id: "k-race-1".to_string(),
                requests: 1,
                quota_requests_used: 1,
                cost_usd: 1.5,
                last_used_at: Some(before_5h_iso.clone()),
                ..Default::default()
            },
        )],
        &before_5h_iso,
        true,
        &tbl_ready_before,
        None,
    )
    .await
    .unwrap();
    let (_, _, _, _, _, u5h_before, w5_before, u1d_before, _) = check_row(pg.pool.clone()).await;
    assert!((u5h_before - 11.5).abs() < 1e-9);
    assert_eq!(w5_before, w5_start);
    assert!((u1d_before - 11.5).abs() < 1e-9);

    // Exact 5h boundary (`+18_000_000 ms`) -> `usage_5h` resets to `2.0`, while `usage_1d` & `usage_7d` accumulate to `13.5`!
    let at_5h_iso = ms_to_iso(initial_w5_ms + WINDOW_5H_MS);
    let at_5h_expected = at_5h_iso.clone();
    let tbl_ready = AtomicBool::new(false);
    commit_billing_ops_pg(
        &pg.pool,
        &[(
            "op-5h-boundary-1".to_string(),
            AccumulatedBillingDelta {
                key_id: "k-race-1".to_string(),
                requests: 1,
                quota_requests_used: 1,
                cost_usd: 2.0,
                last_used_at: Some(at_5h_iso.clone()),
                ..Default::default()
            },
        )],
        &at_5h_iso,
        true,
        &tbl_ready,
        None,
    )
    .await
    .unwrap();
    let (_, _, _, _, q_after, u5h_after, w5_after, u1d_after, u7d_after) =
        check_row(pg.pool.clone()).await;
    assert!((q_after - 13.5).abs() < 1e-9);
    assert!((u5h_after - 2.0).abs() < 1e-9);
    assert_eq!(w5_after.as_deref(), Some(at_5h_expected.as_str()));
    assert!((u1d_after - 13.5).abs() < 1e-9);
    assert!((u7d_after - 13.5).abs() < 1e-9);

    pool_b.close();
    pg.cleanup().await;
}

#[tokio::test]
async fn p2_key_gate_expires_requests_rpm_and_user_concurrency_parity() {
    let Some(pg) = IsolatedPgSchema::open("auth_p2_gate", 8).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let past_iso = ms_to_iso(base_ms - 1_000);
    let future_iso = ms_to_iso(base_ms + 3_600_000);

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_tenant', 'user', 'active', 1), ('u_admin', 'admin', 'active', 1);",
            )
            .await
            .unwrap();
        let secret = resolve_api_key_hash_secret(None);
        let h_exp = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-expired");
        let h_req = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-req");
        let h_u2 = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-user2");
        let h_adm = hmac_sha256_hex(secret.as_bytes(), b"sk-p2-admin");
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, expires_at, quota_requests, quota_requests_used, rpm)
                 VALUES ($1, 'exp-key', $2, 'sk-vm-aa', '1111', 'active', 'u_tenant', 1, 4, $3, 0, 0, 0),
                        ($4, 'req-key', $5, 'sk-vm-bb', '2222', 'active', 'u_tenant', 1, 4, $6, 2, 1, 2),
                        ($7, 'user2-key', $8, 'sk-vm-cc', '3333', 'active', 'u_tenant', 1, 4, NULL, 0, 0, 0),
                        ($9, 'admin-key', $10, 'sk-vm-dd', '4444', 'active', 'u_admin', 1, 4, NULL, 0, 0, 0)",
                &[
                    &"ak_exp", &h_exp, &past_iso,
                    &"ak_req", &h_req, &future_iso,
                    &"ak_u2", &h_u2,
                    &"ak_adm", &h_adm,
                ],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

    // 1. Expired key check
    let rec_exp = auth
        .authenticate_api_key("sk-p2-expired")
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        check_api_key_quota(&rec_exp, base_ms),
        QuotaCheckVerdict::Expired { .. }
    ));
    assert_eq!(rec_exp.effective_owner_max_concurrency(), 1);
    assert_eq!(rec_exp.key_prefix.as_deref(), Some("sk-vm-aa"));

    // 2. Admin owner is never capped by `users.concurrency`
    let rec_adm = auth
        .authenticate_api_key("sk-p2-admin")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec_adm.effective_owner_max_concurrency(), 0);

    // 3. Request quota tracking & cap hit flip to `quota_exhausted`
    let rec_req = auth
        .authenticate_api_key("sk-p2-req")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        check_api_key_quota(&rec_req, base_ms),
        QuotaCheckVerdict::Allowed
    );
    assert_eq!(rec_req.effective_rpm(), 2);
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("ak_req"),
        requests: 1,
        cost_usd: 0.0,
        now_ms: base_ms,
        force_sync_flush: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let rec_req_after = auth
        .authenticate_api_key("sk-p2-req")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec_req_after.status.as_str(), "quota_exhausted");
    assert!(matches!(
        check_api_key_quota(&rec_req_after, base_ms),
        QuotaCheckVerdict::RequestsQuotaExhausted { limit: 2, used: 2 }
    ));

    // 4. RPM sliding/minute bucket check without inflating rejected counter
    let r1 = auth.check_and_incr_rpm("ak_req", 2, base_ms).await.unwrap();
    assert!(r1.allowed && r1.current == 1);
    let r2 = auth
        .check_and_incr_rpm("ak_req", 2, base_ms + 1_000)
        .await
        .unwrap();
    assert!(r2.allowed && r2.current == 2);
    let r3 = auth
        .check_and_incr_rpm("ak_req", 2, base_ms + 2_000)
        .await
        .unwrap();
    assert!(!r3.allowed && r3.current == 2 && r3.retry_after_sec >= 1);
    assert_eq!(auth.peek_rpm_count("ak_req", base_ms + 2_000).await, 2);
    let peek_full = auth
        .check_rpm_peek("ak_req", 2, base_ms + 2_000)
        .await
        .unwrap();
    assert!(!peek_full.allowed && peek_full.current == 2 && peek_full.retry_after_sec >= 1);
    auth.rollback_rpm("ak_req", r2.reset_at_ms).await;
    let peek_after_rb = auth
        .check_rpm_peek("ak_req", 2, base_ms + 2_000)
        .await
        .unwrap();
    assert!(peek_after_rb.allowed && peek_after_rb.current == 1);
    assert_eq!(auth.peek_rpm_count("ak_req", base_ms + 2_000).await, 1);
    let r4 = auth
        .check_and_incr_rpm("ak_req", 2, base_ms + 60_000)
        .await
        .unwrap();
    assert!(r4.allowed && r4.current == 1);

    // 5. User concurrency cap shared across two keys + key-slot rollback on user-cap hit
    let p1 = auth
        .acquire_key_and_user_concurrency("ak_req", 4, Some("u_tenant"), 1)
        .await
        .unwrap();
    let err = auth
        .acquire_key_and_user_concurrency("ak_u2", 4, Some("u_tenant"), 1)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::UserConcurrencyLimitExceeded { max: 1, .. }
    ));
    assert_eq!(
        auth.active_concurrency_counts("ak_u2", Some("u_tenant"))
            .await,
        (0, 1)
    );
    drop(p1);
    let _p2 = auth
        .acquire_key_and_user_concurrency("ak_u2", 4, Some("u_tenant"), 1)
        .await
        .unwrap();

    pg.cleanup().await;
}

#[tokio::test]
async fn p2_key_usage_periods_and_recent_requests_cursor_pagination_parity() {
    let Some(pg) = IsolatedPgSchema::open("auth_p2_self", 4).await else {
        return;
    };
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                r#"
                CREATE TABLE usage_logs (
                  id TEXT PRIMARY KEY,
                  request_id TEXT,
                  created_at TEXT NOT NULL,
                  model TEXT,
                  requested_model TEXT,
                  upstream_model TEXT,
                  status BIGINT,
                  error_code TEXT,
                  api_key_id TEXT,
                  input_tokens BIGINT DEFAULT 0,
                  output_tokens BIGINT DEFAULT 0,
                  cache_read_tokens BIGINT DEFAULT 0,
                  cache_creation_tokens BIGINT DEFAULT 0,
                  actual_cost DOUBLE PRECISION,
                  duration_ms BIGINT
                );
                INSERT INTO usage_logs (id, request_id, created_at, model, requested_model, status, error_code, api_key_id, input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens, actual_cost, duration_ms)
                VALUES
                  ('log-1', 'req-1', '2026-12-01T10:00:00.000Z', 'claude-sonnet-4-5', 'claude-sonnet-4-5', 200, NULL, 'ak_1', 100, 50, 0, 0, 0.01, 120),
                  ('log-2', 'req-2', '2026-12-07T08:00:00.000Z', NULL, 'claude-opus-4-6', 200, NULL, 'ak_1', 200, 100, 50, 10, 0.05, 250),
                  ('log-3', 'req-3', '2026-12-07T09:00:00.000Z', 'claude-sonnet-4-5', 'claude-sonnet-4-5', 429, 'rate_limited', 'ak_1', 10, 0, 0, 0, 0.0, 15);
                "#,
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::connect(GatewayCacheConfig::default()).await);
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());
    let periods = vec![
        KeyUsagePeriodSpec {
            name: "today".to_owned(),
            since: "2026-12-07T00:00:00.000Z".to_owned(),
        },
        KeyUsagePeriodSpec {
            name: "30d".to_owned(),
            since: "2026-11-08T00:00:00.000Z".to_owned(),
        },
    ];
    let buckets = auth.key_usage_periods("ak_1", &periods).await.unwrap();
    assert_eq!(buckets["today"].requests, 2);
    assert_eq!(buckets["today"].total_tokens, 370);
    assert_eq!(buckets["30d"].requests, 3);
    assert_eq!(
        buckets["30d"].models[0].model.as_deref(),
        Some("claude-opus-4-6")
    );

    let page1 = auth.key_recent_requests("ak_1", 2, None).await.unwrap();
    assert!(page1.has_more);
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items[0].id, "log-3");
    assert_eq!(page1.items[1].id, "log-2");
    assert_eq!(page1.items[1].model.as_deref(), Some("claude-opus-4-6"));

    let page2 = auth
        .key_recent_requests("ak_1", 2, page1.next.as_ref())
        .await
        .unwrap();
    assert!(!page2.has_more);
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].id, "log-1");

    pg.cleanup().await;
}

#[tokio::test]
async fn local_rpm_peek_does_not_burn_slots_and_rollback_restores_exact_bucket() {
    let pool = build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap();
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        crate::db::StoreDatabase::Postgres(pool),
        cache,
        AuthStoreConfig::default(),
    );
    let base_ms: u64 = 1_800_000_000_000;

    for offset in [0_u64, 1_000, 2_000] {
        let peek = auth
            .check_rpm_peek("ak_local_1", 1, base_ms + offset)
            .await
            .unwrap();
        assert!(peek.allowed && peek.current == 0);
    }
    assert_eq!(auth.peek_rpm_count("ak_local_1", base_ms + 2_000).await, 0);

    let acq = auth
        .check_and_incr_rpm("ak_local_1", 1, base_ms + 59_000)
        .await
        .unwrap();
    assert!(acq.allowed && acq.current == 1);
    let blocked = auth
        .check_rpm_peek("ak_local_1", 1, base_ms + 59_500)
        .await
        .unwrap();
    assert!(!blocked.allowed && blocked.current == 1 && blocked.retry_after_sec >= 1);

    // Rollback via `reset_at_ms` targets the exact bucket even if called after minute rollover.
    auth.rollback_rpm("ak_local_1", acq.reset_at_ms).await;
    assert_eq!(auth.peek_rpm_count("ak_local_1", base_ms + 59_500).await, 0);
    let re_peek = auth
        .check_rpm_peek("ak_local_1", 1, base_ms + 59_500)
        .await
        .unwrap();
    assert!(re_peek.allowed && re_peek.current == 0);
}

#[tokio::test]
async fn stage_billing_overlay_exposes_cap_hit_before_async_db_flush_without_double_counting() {
    let Some(pg) = IsolatedPgSchema::open("auth_stage_overlay", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_stage', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        let secret = resolve_api_key_hash_secret(None);
        let h = hmac_sha256_hex(secret.as_bytes(), b"sk-stage-cap-test");
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                 VALUES ('ak_stage', 'stage-key', $1, 'sk-vm-st', '1111', 'active', 'u_stage', 1, 1, 10.0, 0.0, 1, 0, 0)",
                &[&h],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

    let initial = auth
        .authenticate_api_key("sk-stage-cap-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(initial.status.as_str(), "active");
    assert_eq!(initial.effective_quota_requests_used(), 0);

    let delta = BillingDelta {
        api_key_id: CompactString::const_new("ak_stage"),
        requests: 1,
        tokens_in: 40,
        tokens_out: 10,
        cost_usd: 1.25,
        now_ms: base_ms,
        force_sync_flush: true,
        ..Default::default()
    };
    assert!(auth.stage_billing_overlay(&delta));

    // Immediately visible BEFORE async DB persistence finishes!
    let staged_view = auth
        .authenticate_api_key("sk-stage-cap-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(staged_view.effective_quota_requests_used(), 1);
    assert!((staged_view.quota_used - 1.25).abs() < 1e-9);
    assert_eq!(staged_view.status.as_str(), "quota_exhausted");

    // Persisting with `already_staged == true` must flush once to DB and clear overlay with ZERO double count!
    auth.record_billing_delta_with_stage(delta, true)
        .await
        .unwrap();
    assert!(auth.pending_overlay.get("ak_stage").is_none());

    let flushed_view = auth
        .authenticate_api_key("sk-stage-cap-test")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(flushed_view.effective_quota_requests_used(), 1);
    assert!((flushed_view.quota_used - 1.25).abs() < 1e-9);
    assert_eq!(flushed_view.status.as_str(), "quota_exhausted");

    pg.cleanup().await;
}

#[tokio::test]
async fn subtract_local_overlay_preserves_concurrently_merged_delta_atomically() {
    let pool = build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap();
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        crate::db::StoreDatabase::Postgres(pool),
        cache,
        AuthStoreConfig::default(),
    );
    let base_ms: u64 = 1_800_000_000_000;

    let delta1 = BillingDelta {
        api_key_id: CompactString::const_new("ak_atomic_overlay"),
        requests: 1,
        tokens_in: 100,
        tokens_out: 20,
        cost_usd: 1.5,
        now_ms: base_ms,
        ..Default::default()
    };
    let delta2 = BillingDelta {
        api_key_id: CompactString::const_new("ak_atomic_overlay"),
        requests: 2,
        tokens_in: 50,
        tokens_out: 10,
        cost_usd: 0.75,
        now_ms: base_ms + 1_000,
        ..Default::default()
    };
    assert!(auth.stage_billing_overlay(&delta1));
    let op1_id = {
        let map = auth.pending_overlay.get("ak_atomic_overlay").unwrap();
        assert_eq!(map.len(), 1);
        map.keys().next().unwrap().clone()
    };
    assert!(auth.stage_billing_overlay(&delta2));
    let op2_id = {
        let map = auth.pending_overlay.get("ak_atomic_overlay").unwrap();
        assert_eq!(map.len(), 2);
        map.keys().find(|k| *k != &op1_id).unwrap().clone()
    };

    let acc1 = AccumulatedBillingDelta::from_billing_delta(&delta1);
    auth.retire_local_overlay_ops(&[(op1_id, acc1)]).await;

    {
        let map = auth
            .pending_overlay
            .get("ak_atomic_overlay")
            .expect("second concurrently staged op must survive retirement of op1");
        assert_eq!(map.len(), 1);
        let remaining = map.get(&op2_id).unwrap();
        assert_eq!(remaining.delta.requests, 2);
        assert_eq!(remaining.delta.quota_requests_used, 2);
        assert_eq!(remaining.delta.tokens_in, 50);
        assert_eq!(remaining.delta.tokens_out, 10);
        assert!((remaining.delta.cost_usd - 0.75).abs() < 1e-9);
    }

    let acc2 = AccumulatedBillingDelta::from_billing_delta(&delta2);
    auth.retire_local_overlay_ops(&[(op2_id, acc2)]).await;
    assert!(auth.pending_overlay.get("ak_atomic_overlay").is_none());
}

#[tokio::test]
async fn stage_billing_overlay_drained_on_shutdown_without_double_charge_when_record_runs_later() {
    let Some(pg) = IsolatedPgSchema::open("auth_stage_drain", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_drain', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        let secret = resolve_api_key_hash_secret(None);
        let h = hmac_sha256_hex(secret.as_bytes(), b"sk-stage-drain-test");
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                 VALUES ('ak_drain', 'drain-key', $1, 'sk-vm-dr', '2222', 'active', 'u_drain', 1, 1, 10.0, 0.0, 5, 0, 0)",
                &[&h],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

    let delta = BillingDelta {
        api_key_id: CompactString::const_new("ak_drain"),
        requests: 1,
        tokens_in: 40,
        tokens_out: 10,
        cost_usd: 1.25,
        now_ms: base_ms,
        force_sync_flush: false,
        ..Default::default()
    };
    assert!(auth.stage_billing_overlay(&delta));
    assert_eq!(auth.pending_local_dirty_count(), 1);

    // Simulate shutdown drain running BEFORE delayed `record_billing_delta_with_stage` starts.
    let drained = auth
        .drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(drained, 1);
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(auth.pending_overlay.get("ak_drain").is_none());

    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_drain'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert!((row.get::<_, f64>(1) - 1.25).abs() < 1e-9);

    // Now let the late async task run `record_billing_delta_with_stage(..., true)`: ZERO double charge!
    auth.record_billing_delta_with_stage(delta, true)
        .await
        .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(auth.pending_overlay.get("ak_drain").is_none());

    let row_after = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_drain'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row_after.get::<_, i64>(0), 1);
    assert!((row_after.get::<_, f64>(1) - 1.25).abs() < 1e-9);

    pg.cleanup().await;
}

#[tokio::test]
async fn post_commit_refresh_failure_does_not_requeue_or_double_charge() {
    let Some(pg) = IsolatedPgSchema::open("auth_postcommit_err", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let h_sync = hmac_sha256_hex(secret.as_bytes(), b"sk-sync-postcommit");
    let h_async = hmac_sha256_hex(secret.as_bytes(), b"sk-async-postcommit");
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_pc', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, key_prefix, key_suffix, status, user_id, group_id, max_concurrency, quota, quota_used, quota_requests, quota_requests_used, rpm)
                 VALUES ('ak_sync_postcommit', 'sync-pc', $1, 'sk-vm-s1', '3333', 'active', 'u_pc', 1, 1, 10.0, 0.0, 1, 0, 0),
                        ('ak_async_postcommit', 'async-pc', $2, 'sk-vm-a1', '4444', 'active', 'u_pc', 1, 1, 10.0, 0.0, 10, 0, 0)",
                &[&h_sync, &h_async],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

    // Warm L1 cache + key_snapshots for both keys while `users` table still exists.
    assert!(
        auth.authenticate_api_key("sk-sync-postcommit")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        auth.authenticate_api_key("sk-async-postcommit")
            .await
            .unwrap()
            .is_some()
    );
    let l1_sync_key = format!("{}{}", APIKEY_AUTH_PREFIX, h_sync);
    let l1_async_key = format!("{}{}", APIKEY_AUTH_PREFIX, h_async);
    assert!(cache.get_l1_raw(&l1_sync_key).is_some());
    assert!(cache.get_l1_raw(&l1_async_key).is_some());

    // Drop `users` so `APPLY_BILLING_BATCH_PG_SQL` commits on `api_keys` while post-commit
    // `load_api_key_pg_with_client` fails.
    {
        let client = pg.pool.get().await.unwrap();
        client.batch_execute("DROP TABLE users").await.unwrap();
    }

    // 1. Sync immediate-flush path.
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("ak_sync_postcommit"),
        requests: 1,
        cost_usd: 1.25,
        now_ms: base_ms,
        force_sync_flush: true,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(auth.pending_overlay.get("ak_sync_postcommit").is_none());
    assert!(cache.get_l1_raw(&l1_sync_key).is_none());
    assert_eq!(auth.flush_pending_billing(50).await.unwrap().flushed, 0);

    // 2. Async batch-flush path.
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("ak_async_postcommit"),
        requests: 1,
        cost_usd: 0.50,
        now_ms: base_ms,
        force_sync_flush: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let rep = auth.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep.flushed, 1);
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(auth.pending_overlay.get("ak_async_postcommit").is_none());
    assert!(cache.get_l1_raw(&l1_async_key).is_none());
    assert_eq!(auth.flush_pending_billing(50).await.unwrap().flushed, 0);

    let client = pg.pool.get().await.unwrap();
    let sync_row = client
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_sync_postcommit'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(sync_row.get::<_, i64>(0), 1);
    assert!((sync_row.get::<_, f64>(1) - 1.25).abs() < 1e-9);

    let async_row = client
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_async_postcommit'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(async_row.get::<_, i64>(0), 1);
    assert!((async_row.get::<_, f64>(1) - 0.50).abs() < 1e-9);

    pg.cleanup().await;
}

#[tokio::test]
async fn cancelled_flush_completes_uncancellably_without_losing_local_billing() {
    let Some(pg) = IsolatedPgSchema::open("auth_cancel_flush", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_cf', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                 INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_cf', 'cf', 'h_cf', 'active', 'u_cf', 1, 10.0, 0.0, 5, 0);",
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());
    assert!(auth.stage_billing_overlay(&BillingDelta {
        api_key_id: CompactString::const_new("ak_cf"),
        requests: 1,
        cost_usd: 2.5,
        now_ms: base_ms,
        ..Default::default()
    }));

    // Drop/cancel caller future via an ultra-short 1us timeout after local claim starts.
    let _ = tokio::time::timeout(Duration::from_micros(1), auth.flush_pending_billing(50)).await;
    // Shutdown drain waits for any in-flight uncancellable flush and ensures zero loss & 1x commit.
    let _ = auth
        .drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(auth.pending_overlay.get("ak_cf").is_none());

    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_cf'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 1);
    assert!((row.get::<_, f64>(1) - 2.5).abs() < 1e-9);
    pg.cleanup().await;
}

#[tokio::test]
async fn redis_timeout_duplicate_fallback_and_unacked_expired_lease_replay_never_double_charge() {
    let Some(pg) = IsolatedPgSchema::open("auth_idemp_replay", 4).await else {
        return;
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        pg.cleanup().await;
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_ir', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                 INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_dup_op', 'dup', 'h_dup', 'active', 'u_ir', 1, 100.0, 0.0, 100, 0),
                        ('ak_unacked_op', 'unacked', 'h_unack', 'active', 'u_ir', 1, 100.0, 0.0, 100, 0);",
            )
            .await
            .unwrap();
    }

    let prefix = format!("test_r8_idemp_{}:", uuid::Uuid::new_v4().simple());
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(redis_url),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth_a = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            inflight_lease_ms: 120,
            ..AuthStoreConfig::default()
        },
    );
    let auth_b = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            inflight_lease_ms: 120,
            ..AuthStoreConfig::default()
        },
    );

    // 1. Ambiguous Redis timeout fallback: same op_id exists in BOTH Redis and local_dirty_queue.
    let dup_acc = AccumulatedBillingDelta {
        key_id: "ak_dup_op".to_string(),
        requests: 1,
        quota_requests_used: 1,
        cost_usd: 1.75,
        last_used_at: Some(ms_to_iso(base_ms)),
        ..Default::default()
    };
    auth_a
        .accumulate_dirty_usage_with_op("op-dup-timeout-1", &dup_acc)
        .await;
    auth_a.accumulate_local_dirty_with_op("op-dup-timeout-1", &dup_acc);
    let rep1 = auth_a.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep1.flushed, 1);

    // 2. PG committed while Redis ACK was lost -> expired lease replayed by peer worker `auth_b`.
    let unack_acc = AccumulatedBillingDelta {
        key_id: "ak_unacked_op".to_string(),
        requests: 1,
        quota_requests_used: 1,
        cost_usd: 3.25,
        last_used_at: Some(ms_to_iso(base_ms)),
        ..Default::default()
    };
    auth_a
        .accumulate_dirty_usage_with_op("op-unack-1", &unack_acc)
        .await;
    let (_claimed_batch, redis_ops, _) = auth_a.claim_dirty_billing_ops_internal(50).await;
    assert_eq!(redis_ops.len(), 1);
    let committed = auth_a
        .commit_billing_ops_to_db(&redis_ops, &ms_to_iso(base_ms), false)
        .await
        .unwrap();
    assert_eq!(committed, vec!["ak_unacked_op".to_string()]);
    // Intentionally SKIP ack_claimed_billing_entries! Wait past 120ms lease so `auth_b` reclaims & replays.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rep2 = auth_b.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep2.flushed, 1);

    let client = pg.pool.get().await.unwrap();
    let row_dup = client
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_dup_op'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row_dup.get::<_, i64>(0), 1);
    assert!((row_dup.get::<_, f64>(1) - 1.75).abs() < 1e-9);

    let row_unack = client
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_unacked_op'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row_unack.get::<_, i64>(0), 1);
    assert!((row_unack.get::<_, f64>(1) - 3.25).abs() < 1e-9);

    if let Some(mut rconn) = cache.state_redis_connection() {
        for suffix in [
            BILLING_DIRTY_SET_KEY.to_string(),
            BILLING_INFLIGHT_ZSET_KEY.to_string(),
            format!("{BILLING_DELTA_HASH_PREFIX}ak_dup_op"),
            format!("{BILLING_INFLIGHT_PREFIX}ak_dup_op"),
            format!("{BILLING_DELTA_HASH_PREFIX}ak_unacked_op"),
            format!("{BILLING_INFLIGHT_PREFIX}ak_unacked_op"),
        ] {
            let _: Option<i64> = cache
                .state_redis_op(async {
                    redis::cmd("DEL")
                        .arg(cache.redis_key(&suffix))
                        .query_async(&mut rconn)
                        .await
                })
                .await;
        }
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn foreign_redis_flush_does_not_erase_newly_staged_local_overlay() {
    let Some(pg) = IsolatedPgSchema::open("auth_foreign_overlay", 4).await else {
        return;
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        pg.cleanup().await;
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let raw_key = "sk-foreign-overlay-test";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_fo', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_fo', 'fo', $1, 'active', 'u_fo', 1, 100.0, 0.0, 10, 0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: format!("test_r8_fo_{}:", uuid::Uuid::new_v4().simple()),
            redis_url: Some(redis_url),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth_foreign =
        GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());
    let auth_local = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

    // Foreign worker accumulates a Redis delta directly.
    auth_foreign
        .accumulate_dirty_usage_with_op(
            "foreign-op-1",
            &AccumulatedBillingDelta {
                key_id: "ak_fo".to_string(),
                requests: 1,
                quota_requests_used: 1,
                cost_usd: 2.0,
                last_used_at: Some(ms_to_iso(base_ms)),
                ..Default::default()
            },
        )
        .await;

    // Meanwhile local worker stages a brand-new request delta that has NOT been flushed yet.
    assert!(auth_local.stage_billing_overlay(&BillingDelta {
        api_key_id: CompactString::const_new("ak_fo"),
        requests: 1,
        cost_usd: 0.75,
        now_ms: base_ms + 500,
        ..Default::default()
    }));

    // Local worker claims & commits ONLY foreign Redis op (simulating foreign delta claimed before local).
    let foreign_claim = auth_foreign.claim_dirty_billing_entries(50).await;
    assert_eq!(foreign_claim.entries.len(), 1);
    let ops = vec![("foreign-op-1".to_string(), foreign_claim.entries[0].clone())];
    auth_local
        .commit_billing_ops_to_db(&ops, &ms_to_iso(base_ms), false)
        .await
        .unwrap();
    let _ = auth_local
        .ack_claimed_billing_entries(&foreign_claim.redis_claims)
        .await;
    let _ = auth_local
        .apply_cache_and_retire_after_commit(&["ak_fo".to_string()], &ops, base_ms + 500, false)
        .await;

    // Local overlay must STILL retain the 0.75 / 1-req unpersisted local op -> total view = 2 reqs, 2.75 USD!
    let map = auth_local
        .pending_overlay
        .get("ak_fo")
        .expect("local staged overlay op must not be erased by foreign op commit");
    assert_eq!(map.len(), 1);
    drop(map);

    let rec = auth_local
        .authenticate_api_key(raw_key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec.effective_quota_requests_used(), 2);
    assert!((rec.quota_used - 2.75).abs() < 1e-9);

    if let Some(mut rconn) = cache.state_redis_connection() {
        for suffix in [
            BILLING_DIRTY_SET_KEY.to_string(),
            BILLING_INFLIGHT_ZSET_KEY.to_string(),
            format!("{BILLING_DELTA_HASH_PREFIX}ak_fo"),
            format!("{BILLING_INFLIGHT_PREFIX}ak_fo"),
        ] {
            let _: Option<i64> = cache
                .state_redis_op(async {
                    redis::cmd("DEL")
                        .arg(cache.redis_key(&suffix))
                        .query_async(&mut rconn)
                        .await
                })
                .await;
        }
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn l2_invalidation_failure_bypasses_stale_l2_and_seqlock_prevents_stale_baseline_without_overlay()
 {
    let Some(pg) = IsolatedPgSchema::open("auth_l2_bypass_seqlock", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let raw_key = "sk-l2-seqlock-test";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_l2', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_l2s', 'l2s', $1, 'active', 'u_l2', 1, 10.0, 0.0, 1, 0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }

    // Configure Redis to an unreachable port so `is_redis_configured() == true` and L2 ops fail -> false,
    // forcing `mark_l2_stale` bypass path cleanly.
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
        redis_url: Some("redis://127.0.0.1:1".to_string()),
        ..GatewayCacheConfig::default()
    }));
    let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

    let initial = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(initial.status.as_str(), "active");
    assert_eq!(initial.effective_quota_requests_used(), 0);

    // Stage overlay BEFORE spawning readers so EVERY concurrent read during flush
    // must ALWAYS see used >= 1 (quota_exhausted) and NEVER observe stale baseline (used == 0)
    // with empty overlay across PG commit -> L1/L2 invalidation -> overlay retirement.
    let delta = BillingDelta {
        api_key_id: CompactString::const_new("ak_l2s"),
        requests: 1,
        cost_usd: 1.0,
        now_ms: base_ms,
        force_sync_flush: true,
        ..Default::default()
    };
    let staged = auth.stage_billing_overlay(&delta);
    assert!(staged);

    let auth_r = Arc::clone(&auth);
    let auth_w = Arc::clone(&auth);
    let reader_task = tokio::spawn(async move {
        for _ in 0..40 {
            let rec = auth_r
                .authenticate_api_key("sk-l2-seqlock-test")
                .await
                .unwrap()
                .unwrap();
            assert!(
                rec.effective_quota_requests_used() >= 1
                    && rec.status.as_str() == "quota_exhausted",
                "observed stale quota read: used={}, status={}",
                rec.effective_quota_requests_used(),
                rec.status
            );
            tokio::task::yield_now().await;
        }
    });
    auth_w
        .record_billing_delta_with_stage(delta, staged)
        .await
        .unwrap();
    reader_task.await.unwrap();

    let hash = auth.hash_api_key(raw_key);
    assert!(auth.is_l2_bypassed(&hash));
    let post = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(post.effective_quota_requests_used(), 1);
    assert_eq!(post.status.as_str(), "quota_exhausted");

    pg.cleanup().await;
}

#[tokio::test]
async fn p1_1_redis_lua_claim_and_reclaim_prevent_duplicate_counter_amplification() {
    let Some(pg) = IsolatedPgSchema::open("auth_p1_1_lua", 4).await else {
        return;
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        pg.cleanup().await;
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_p11', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);
                 INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_p11', 'p11', 'h_p11', 'active', 'u_p11', 1, 100.0, 0.0, 100, 0)",
            )
            .await
            .unwrap();
    }
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: format!("test_r9_p11_{}:", uuid::Uuid::new_v4().simple()),
            redis_url: Some(redis_url),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

    // 1. Seed mixed legacy counters (raw HINCRBYFLOAT without `_op:`) + per-op `op-a` into delta hash.
    let delta_key = cache.redis_key(&format!("{BILLING_DELTA_HASH_PREFIX}ak_p11"));
    let dirty_key = cache.redis_key(BILLING_DIRTY_SET_KEY);
    let inflight_key = cache.redis_key(&format!("{BILLING_INFLIGHT_PREFIX}ak_p11"));
    let zset_key = cache.redis_key(BILLING_INFLIGHT_ZSET_KEY);
    {
        let mut rconn = cache.state_redis_connection().unwrap();
        let _: String = redis::cmd("HINCRBYFLOAT")
            .arg(&delta_key)
            .arg("requests")
            .arg(1.0)
            .query_async(&mut rconn)
            .await
            .unwrap();
        let _: String = redis::cmd("HINCRBYFLOAT")
            .arg(&delta_key)
            .arg("quota_requests_used")
            .arg(1.0)
            .query_async(&mut rconn)
            .await
            .unwrap();
        let _: String = redis::cmd("HINCRBYFLOAT")
            .arg(&delta_key)
            .arg("cost")
            .arg(1.5)
            .query_async(&mut rconn)
            .await
            .unwrap();
        let _: i64 = redis::cmd("SADD")
            .arg(&dirty_key)
            .arg("ak_p11")
            .query_async(&mut rconn)
            .await
            .unwrap();
    }
    let op_a = AccumulatedBillingDelta {
        key_id: "ak_p11".to_string(),
        requests: 1,
        quota_requests_used: 1,
        cost_usd: 2.0,
        last_used_at: Some(ms_to_iso(base_ms)),
        ..Default::default()
    };
    auth.accumulate_dirty_usage_with_op("op-a", &op_a).await;

    // 2. Claim into inflight, then simulate timed-out ACCUMULATE retry for `op-a` (must return 2, NOT add counters).
    let (ops1, lease1) = auth
        .claim_single_key_ops_from_redis("ak_p11", base_ms)
        .await
        .unwrap();
    auth.accumulate_dirty_usage_with_op("op-a", &op_a).await;

    // Commit ops1 to PG WITHOUT acking Redis, then force-expire lease1 so reclaim + re-claim runs!
    auth.commit_billing_ops_to_db(&ops1, &ms_to_iso(base_ms), false)
        .await
        .unwrap();
    {
        let mut rconn = cache.state_redis_connection().unwrap();
        let _: i64 = redis::cmd("ZADD")
            .arg(&zset_key)
            .arg(0)
            .arg("ak_p11")
            .query_async(&mut rconn)
            .await
            .unwrap();
    }
    let batch2 = auth.claim_dirty_billing_entries(50).await;
    assert!(!batch2.redis_claims.is_empty());
    let rep = auth.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep.failed, 0);

    // PG must reflect exact 1 legacy + 1 op-a = 2 requests, 3.5 USD (ZERO double charge!).
    let client = pg.pool.get().await.unwrap();
    let row = client
        .query_one(
            "SELECT requests::bigint, quota_used::double precision FROM api_keys WHERE id = 'ak_p11'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert!((row.get::<_, f64>(1) - 3.5).abs() < 1e-9);
    let _ = lease1;

    if let Some(mut rconn) = cache.state_redis_connection() {
        let _: Option<i64> = cache
            .state_redis_op(async {
                redis::cmd("DEL")
                    .arg(&delta_key)
                    .arg(&dirty_key)
                    .arg(&inflight_key)
                    .arg(&zset_key)
                    .query_async(&mut rconn)
                    .await
            })
            .await;
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn p1_2_foreign_flusher_retires_originating_overlay_via_pubsub_and_mvcc_pg_reconcile() {
    let Some(pg) = IsolatedPgSchema::open("auth_p1_2_foreign_retire", 4).await else {
        return;
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        pg.cleanup().await;
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let raw_key = "sk-p1-2-foreign";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_p12', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_p12', 'p12', $1, 'active', 'u_p12', 1, 100.0, 0.0, 10, 0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }
    let prefix = format!("test_r9_p12_{}:", uuid::Uuid::new_v4().simple());
    let cache_a = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(redis_url.clone()),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let cache_b = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(redis_url),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth_a = GatewayAuthStore::new(pg.db(), Arc::clone(&cache_a), AuthStoreConfig::default());
    let auth_b = GatewayAuthStore::new(pg.db(), Arc::clone(&cache_b), AuthStoreConfig::default());

    assert!(
        auth_a
            .authenticate_api_key(raw_key)
            .await
            .unwrap()
            .is_some()
    );

    // Case A: Worker A writes op1 -> hands off to Redis. Worker B flushes op1. NO pub/sub delivered to A yet!
    auth_a
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("ak_p12"),
            requests: 1,
            cost_usd: 2.0,
            now_ms: base_ms,
            force_sync_flush: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(auth_b.flush_pending_billing(50).await.unwrap().flushed, 1);

    // Meanwhile Worker A also stages local uncommitted op2 (1 req, 0.50 USD).
    assert!(auth_a.stage_billing_overlay(&BillingDelta {
        api_key_id: CompactString::const_new("ak_p12"),
        requests: 1,
        cost_usd: 0.5,
        now_ms: base_ms + 100,
        force_sync_flush: false,
        ..Default::default()
    }));

    // Even with ZERO pub/sub delivered, auth_a reconciles via REPEATABLE READ PG snapshot:
    // op1 is retired (present in billing_applied_ops), op2 stays staged -> total = 2 reqs, 2.50 USD (NOT 3 reqs / 4.50)!
    let rec_a = auth_a.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(rec_a.effective_quota_requests_used(), 2);
    assert!((rec_a.quota_used - 2.5).abs() < 1e-9);
    assert_eq!(
        auth_a.pending_overlay.get("ak_p12").map(|m| m.len()),
        Some(1)
    );

    // Case B: Eager retirement via `apply_remote_invalidation` payload carrying `committed_billing_ops`.
    let op2_id = auth_a
        .pending_overlay
        .get("ak_p12")
        .unwrap()
        .keys()
        .next()
        .unwrap()
        .clone();
    let msg = serde_json::json!({
        "origin": "worker-b",
        "keys": [format!("{APIKEY_AUTH_PREFIX}{key_hash}")],
        "prefixes": [APIKEY_AUTH_PREFIX],
        "committed_billing_ops": [["ak_p12", op2_id]],
    })
    .to_string();
    cache_a.apply_remote_invalidation(&msg);
    assert!(auth_a.pending_overlay.get("ak_p12").is_none());

    if let Some(mut rconn) = cache_a.state_redis_connection() {
        for sfx in [
            BILLING_DIRTY_SET_KEY.to_string(),
            BILLING_INFLIGHT_ZSET_KEY.to_string(),
            format!("{BILLING_DELTA_HASH_PREFIX}ak_p12"),
            format!("{BILLING_INFLIGHT_PREFIX}ak_p12"),
        ] {
            let _: Option<i64> = cache_a
                .state_redis_op(async {
                    redis::cmd("DEL")
                        .arg(cache_a.redis_key(&sfx))
                        .query_async(&mut rconn)
                        .await
                })
                .await;
        }
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn p1_3_mixed_duplicate_and_new_key_batch_invalidates_both_keys() {
    let Some(pg) = IsolatedPgSchema::open("auth_p1_3_mixed", 4).await else {
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let h_dup = hmac_sha256_hex(secret.as_bytes(), b"sk-p13-dup");
    let h_new = hmac_sha256_hex(secret.as_bytes(), b"sk-p13-new");
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_p13', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_p13_dup', 'dup', $1, 'active', 'u_p13', 1, 100.0, 0.0, 10, 0),
                        ('ak_p13_new', 'new', $2, 'active', 'u_p13', 1, 100.0, 0.0, 10, 0)",
                &[&h_dup, &h_new],
            )
            .await
            .unwrap();
    }
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), Arc::clone(&cache), AuthStoreConfig::default());

    // Populate stale L1 for ak_p13_dup and pre-commit op-dup-already-in-pg.
    assert!(
        auth.authenticate_api_key("sk-p13-dup")
            .await
            .unwrap()
            .is_some()
    );
    let l1_dup_key = format!("{APIKEY_AUTH_PREFIX}{h_dup}");
    assert!(cache.get_l1_raw(&l1_dup_key).is_some());

    let dup_acc = AccumulatedBillingDelta {
        key_id: "ak_p13_dup".to_string(),
        requests: 1,
        quota_requests_used: 1,
        cost_usd: 1.0,
        last_used_at: Some(ms_to_iso(base_ms)),
        ..Default::default()
    };
    let new_acc = AccumulatedBillingDelta {
        key_id: "ak_p13_new".to_string(),
        requests: 1,
        quota_requests_used: 1,
        cost_usd: 1.0,
        last_used_at: Some(ms_to_iso(base_ms)),
        ..Default::default()
    };
    auth.commit_billing_ops_to_db(
        &[("op-dup-already".to_string(), dup_acc.clone())],
        &ms_to_iso(base_ms),
        false,
    )
    .await
    .unwrap();

    // Now flush a mixed batch containing the already-committed dup op + new op.
    auth.accumulate_local_dirty_with_op("op-dup-already", &dup_acc);
    auth.accumulate_local_dirty_with_op("op-new-fresh", &new_acc);
    let rep = auth.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep.flushed, 2);

    // Stale L1 for `ak_p13_dup` MUST have been invalidated even though PG `RETURNING` omitted it!
    assert!(cache.get_l1_raw(&l1_dup_key).is_none());
    let rec_dup = auth
        .authenticate_api_key("sk-p13-dup")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(rec_dup.effective_quota_requests_used(), 1);

    pg.cleanup().await;
}

#[tokio::test]
async fn p1_5_two_cache_workers_propagate_l2_bypass_so_peer_avoids_stale_redis_l2() {
    let Some(pg) = IsolatedPgSchema::open("auth_p1_5_peer_l2", 4).await else {
        return;
    };
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        pg.cleanup().await;
        return;
    };
    let base_ms: u64 = 1_800_000_000_000;
    let secret = resolve_api_key_hash_secret(None);
    let raw_key = "sk-p15-peer-l2";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_p15', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used)
                 VALUES ('ak_p15', 'p15', $1, 'active', 'u_p15', 1, 10.0, 0.0, 1, 0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }

    let prefix = format!("test_r9_p15_{}:", uuid::Uuid::new_v4().simple());
    // Worker B has live Redis; warm stale `used=0, active` into BOTH Worker B's L1 and Redis L2!
    let cache_b = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(redis_url),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    let auth_b = GatewayAuthStore::new(pg.db(), Arc::clone(&cache_b), AuthStoreConfig::default());
    let pre_b = auth_b.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(pre_b.status.as_str(), "active");
    assert_eq!(pre_b.effective_quota_requests_used(), 0);

    let pg_url = std::env::var("VM2API_TEST_PG_URL").unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let listener_handle =
        crate::cache::spawn_pg_notify_listener(pg_url, Arc::clone(&cache_b), shutdown_rx);
    // Wait until Worker B's PG LISTEN connection is active (`ping` notify roundtrip).
    {
        let client = pg.pool.get().await.unwrap();
        let mut connected = false;
        for _ in 0..40 {
            let probe = serde_json::json!({
                "origin": "probe-wait",
                "keys": [],
                "prefixes": [format!("probe:{}", uuid::Uuid::new_v4().simple())],
            })
            .to_string();
            let before = cache_b.invalidation_count();
            let _ = client
                .execute(
                    "SELECT pg_notify($1, $2)",
                    &[&crate::cache::PG_NOTIFY_CHANNEL, &probe],
                )
                .await;
            for _ in 0..10 {
                if cache_b.invalidation_count() > before {
                    connected = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            if connected {
                break;
            }
        }
        assert!(
            connected,
            "PG notify listener on Worker B did not become ready in time"
        );
    }

    // Worker A's Redis is broken, so Worker A commits exhaustion to PG and fails L2 DEL,
    // automatically propagating `bypass_l2_keys` over real PG NOTIFY to Worker B.
    let cache_a = Arc::new(GatewayCache::new(GatewayCacheConfig {
        key_prefix: prefix,
        redis_url: Some("redis://127.0.0.1:1".to_string()),
        ..GatewayCacheConfig::default()
    }));
    let auth_a = GatewayAuthStore::new(pg.db(), Arc::clone(&cache_a), AuthStoreConfig::default());
    auth_a
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("ak_p15"),
            requests: 1,
            cost_usd: 1.0,
            now_ms: base_ms,
            force_sync_flush: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(auth_a.is_l2_bypassed(&key_hash));

    // Poll up to 2s for Worker B's real PG LISTEN task to receive A's `bypass_l2_keys` while L2 Redis STILL holds stale `used=0`.
    let cache_key = format!("{APIKEY_AUTH_PREFIX}{key_hash}");
    let mut peer_bypassed = false;
    for _ in 0..200 {
        if auth_b.is_l2_bypassed(&key_hash) {
            peer_bypassed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        peer_bypassed,
        "Worker B did not receive bypass_l2_keys via real PG NOTIFY"
    );

    let post_b = auth_b.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(post_b.effective_quota_requests_used(), 1);
    assert_eq!(post_b.status.as_str(), "quota_exhausted");

    let _ = shutdown_tx.send(true);
    listener_handle.abort();
    let _ = cache_b
        .invalidate_key_checked(&cache_key, &[APIKEY_DOMAIN_PREFIX, APIKEY_AUTH_PREFIX])
        .await;
    pg.cleanup().await;
}

#[tokio::test]
async fn direct_pg_flush_marks_ops_in_flight_so_mvcc_auth_never_double_counts() {
    let Some(pg) = IsolatedPgSchema::open("auth_direct_pg_mvcc", 4).await else {
        return;
    };

    let key_id = "k-direct-pg-mvcc";
    let raw_key = "sk-direct-pg-mvcc";
    let secret = resolve_api_key_hash_secret(None);
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    let now_ms = current_time_ms();
    let now_iso = ms_to_iso(now_ms);
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS users (id TEXT PRIMARY KEY, role TEXT, status TEXT, concurrency INTEGER DEFAULT 5, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS groups (id BIGINT PRIMARY KEY, rate_multiplier DOUBLE PRECISION DEFAULT 1.0, deleted_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY, name TEXT, key TEXT, key_hash TEXT, key_prefix TEXT, key_suffix TEXT, status TEXT, user_id TEXT, group_id BIGINT, max_concurrency INTEGER, quota DOUBLE PRECISION, quota_used DOUBLE PRECISION, rate_limit_5h DOUBLE PRECISION, rate_limit_1d DOUBLE PRECISION, rate_limit_7d DOUBLE PRECISION, usage_5h DOUBLE PRECISION, usage_1d DOUBLE PRECISION, usage_7d DOUBLE PRECISION, window_5h_start TEXT, window_1d_start TEXT, window_7d_start TEXT, deleted_at TEXT, category TEXT, group_type TEXT, allowed_vms TEXT, vm_pool_id TEXT, allowed_models TEXT, expires_at TEXT, quota_requests BIGINT, quota_requests_used BIGINT, rpm INTEGER, requests BIGINT DEFAULT 0, tokens_in BIGINT DEFAULT 0, tokens_out BIGINT DEFAULT 0, cache_read_tokens BIGINT DEFAULT 0, cache_creation_tokens BIGINT DEFAULT 0, owner_id TEXT, permission_tier TEXT, pool_binding_mode TEXT, default_pool_id TEXT, api_endpoint_id TEXT, allowed_endpoints TEXT, allowed_gemini_envs TEXT, created_at TEXT, updated_at TEXT, last_used_at TEXT);
                 CREATE TABLE IF NOT EXISTS api_key_pool_bindings (api_key_id TEXT, pool_id TEXT, is_default INTEGER);
                 INSERT INTO api_key_pool_bindings VALUES ('k-direct-pg-mvcc', '__virtual_claude__', 1);
                 INSERT INTO users (id, role, status, concurrency) VALUES ('u_direct_mvcc', 'user', 'active', 5);
                 INSERT INTO groups (id, rate_multiplier) VALUES (1, 1.0);",
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, key_prefix, status, user_id, group_id, quota, quota_used, quota_requests, quota_requests_used, requests, created_at, updated_at)
                 VALUES ($1, 'direct-mvcc', $2, 'sk-', 'active', 'u_direct_mvcc', 1, 100.0, 0.0, 5, 0, 0, $3, $3)",
                &[&key_id, &key_hash, &now_iso],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(pg.db(), cache, AuthStoreConfig::default());

    // 1. Locally stage an op (starts with handed_off = false).
    let delta = BillingDelta {
        api_key_id: CompactString::from(key_id),
        requests: 1,
        tokens_in: 10,
        tokens_out: 5,
        cost_usd: 0.25,
        now_ms,
        force_sync_flush: true,
        ..Default::default()
    };
    assert!(auth.stage_billing_overlay(&delta));
    let staged_ops: Vec<(String, AccumulatedBillingDelta)> = auth
        .pending_overlay
        .get(key_id)
        .map(|m| {
            m.iter()
                .map(|(id, entry)| (id.clone(), entry.delta.clone()))
                .collect()
        })
        .unwrap_or_default();
    assert_eq!(staged_ops.len(), 1);

    // 2. Simulate the exact commit-before-retire window in direct PG flush:
    //    `mark_ops_in_flight_for_commit` + `commit_billing_ops_to_db` WITHOUT `retire_local_overlay_ops`.
    auth.mark_ops_in_flight_for_commit(&staged_ops);
    auth.commit_billing_ops_to_db(&staged_ops, &now_iso, true)
        .await
        .unwrap();

    // 3. Cold auth read between PG commit and overlay retirement must reconcile via MVCC and read 1 (not 2!).
    let rec = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    // The binding survives even when the legacy schema has no scheduler_pools.
    assert_eq!(
        rec.policy_str("default_pool_id"),
        Some("__virtual_claude__")
    );
    assert_eq!(rec.effective_quota_requests_used(), 1);
    assert!((rec.quota_used - 0.25).abs() < 1e-9);
    assert!(auth.pending_overlay.get(key_id).is_none());

    pg.cleanup().await;
}

#[tokio::test]
async fn acquire_key_and_user_concurrency_cancel_mid_user_slot_releases_key_slot_immediately() {
    let db = StoreDatabase::Postgres(
        build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
    );
    let auth = GatewayAuthStore::new(
        db,
        Arc::new(GatewayCache::new(GatewayCacheConfig::default())),
        AuthStoreConfig::default(),
    );
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new(tokio::sync::Notify::new());

    let auth_task = Arc::clone(&auth);
    let entered_task = Arc::clone(&entered);
    let gate_task = Arc::clone(&gate);
    let mut fut = Box::pin(async move {
        auth_task
            .acquire_key_and_user_concurrency_inner(
                "ak_cancel_conc",
                1,
                Some("u_cancel_conc"),
                1,
                Some((entered_task.as_ref(), gate_task.as_ref())),
            )
            .await
    });

    let notified = entered.notified();
    tokio::select! {
        _ = &mut fut => panic!("paused acquire finished unexpectedly"),
        _ = notified => {}
    }
    assert_eq!(
        auth.active_concurrency_counts("ak_cancel_conc", Some("u_cancel_conc"))
            .await,
        (1, 0),
        "key slot must be held while paused before user slot"
    );

    // Cancel/drop the in-flight concurrency future without opening the gate.
    drop(fut);

    assert_eq!(
        auth.active_concurrency_counts("ak_cancel_conc", Some("u_cancel_conc"))
            .await,
        (0, 0),
        "dropping in-flight concurrency acquire must immediately release key slot"
    );

    let next_permit = auth
        .acquire_key_and_user_concurrency("ak_cancel_conc", 1, Some("u_cancel_conc"), 1)
        .await
        .expect("follow-up acquire must succeed immediately without 429");
    drop(next_permit);
}

#[tokio::test]
async fn check_and_incr_rpm_atomic_limit_and_rollback_with_optional_redis() {
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let prefix = format!("test_rpm_lua_{}:", uuid::Uuid::new_v4().simple());
    let cache = if let Some(url) = redis_url {
        Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix,
                redis_url: Some(url),
                ..GatewayCacheConfig::default()
            })
            .await,
        )
    } else {
        Arc::new(GatewayCache::new(GatewayCacheConfig::default()))
    };
    let db = StoreDatabase::Postgres(
        build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
    );
    let auth = GatewayAuthStore::new(db, cache, AuthStoreConfig::default());
    let now_ms = current_time_ms();

    let r1 = auth
        .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
        .await
        .unwrap();
    assert!(r1.allowed && r1.current == 1 && r1.reset_at_ms > 0);
    let r2 = auth
        .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
        .await
        .unwrap();
    assert!(!r2.allowed && r2.current == 1 && r2.retry_after_sec >= 1);
    assert_eq!(auth.peek_rpm_count("ak_atomic_rpm", now_ms).await, 1);

    auth.rollback_rpm("ak_atomic_rpm", r1.reset_at_ms).await;
    assert_eq!(auth.peek_rpm_count("ak_atomic_rpm", now_ms).await, 0);
    let r3 = auth
        .check_and_incr_rpm("ak_atomic_rpm", 1, now_ms)
        .await
        .unwrap();
    assert!(r3.allowed && r3.current == 1);
    auth.rollback_rpm("ak_atomic_rpm", r3.reset_at_ms).await;
}

async fn rpm_test_store(url: &str, prefix: String) -> (Arc<GatewayAuthStore>, Arc<GatewayCache>) {
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
        key_prefix: prefix,
        ..GatewayCacheConfig::default()
    }));
    cache.connect_state_redis(url).await.unwrap();
    let db = StoreDatabase::Postgres(
        build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
    );
    let auth = GatewayAuthStore::new(db, Arc::clone(&cache), AuthStoreConfig::default());
    (auth, cache)
}

#[tokio::test]
async fn redis_slot_release_retries_after_disconnect_and_preserves_other_tokens() {
    let Ok(url) = std::env::var("VM2API_TEST_REDIS_STATE_URL") else {
        return;
    };
    let prefix = format!("release_retry_{}:", uuid::Uuid::new_v4().simple());
    let (auth, cache) = rpm_test_store(&url, prefix).await;
    let key = ApiKeyAuthRecord {
        id: "a".into(),
        owner_id: Some("u".into()),
        rpm: 10,
        max_concurrency: Some(2),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };
    let (_, pair) = auth
        .admit_ingress(&key, current_time_ms(), "pair")
        .await
        .unwrap();
    let single = auth
        .acquire_key_and_user_concurrency("a", 2, None, 0)
        .await
        .unwrap();
    let survivor = single.slot_token.to_string();
    let mut conn = cache.state_redis_connection().unwrap();
    let mut observer = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut slots = redis::pipe();
    slots
        .cmd("ZRANGE")
        .arg(cache.redis_key("conc:slot:key:a"))
        .arg(0)
        .arg(-1)
        .cmd("ZCARD")
        .arg(cache.redis_key("conc:slot:user:u"));

    for (permit, remaining) in [(pair.unwrap(), vec![survivor]), (single, vec![])] {
        // QUIT closes only this manager's socket. The first release discovers the
        // disconnect and triggers reconnection. Observe from a separate socket.
        let errors = cache.state_l2_error_count();
        redis::cmd("QUIT")
            .query_async::<()>(&mut conn)
            .await
            .unwrap();
        drop(permit);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let (tokens, users): (Vec<String>, usize) =
                    slots.query_async(&mut observer).await.unwrap();
                if tokens == remaining && users == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("release after reconnect");
        assert!(cache.state_l2_error_count() > errors);
    }
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_unconfirmed_requires_exact_live_pair_and_original_minute() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (_, cache) = rpm_test_store(&url, format!("recover_{}:", uuid::Uuid::new_v4())).await;
    let mut c = cache.state_redis_connection().unwrap();
    let (now, _): (u64, u64) = redis::cmd("TIME").query_async(&mut c).await.unwrap();
    let slots = ["key", "user"].map(|k| cache.redis_key(k));
    let buckets = ["prev", "current"].map(|k| cache.redis_key(k));
    let prev = now / 60 - 1;
    let _: () = redis::pipe()
        .cmd("SET")
        .arg(&buckets[1])
        .arg(1)
        .arg("EX")
        .arg(180)
        .ignore()
        .cmd("ZADD")
        .arg(&slots[0])
        .arg(now)
        .arg("ours")
        .ignore()
        .cmd("EXPIRE")
        .arg(&slots[0])
        .arg(360)
        .ignore()
        .query_async(&mut c)
        .await
        .unwrap();
    for (stamp, expected) in [(now - 300, false), (now - 1, false), (now, true)] {
        let _: () = redis::pipe()
            .cmd("ZADD")
            .arg(&slots[1])
            .arg(stamp)
            .arg("ours")
            .ignore()
            .cmd("EXPIRE")
            .arg(&slots[1])
            .arg(360)
            .ignore()
            .query_async(&mut c)
            .await
            .unwrap();
        let found = admission::recover_admission(&mut c, &buckets, &slots, "ours", 300, prev)
            .await
            .unwrap();
        assert_eq!(found, expected.then_some((1, 1, now, 0, 0)));
        assert!(
            admission::recover_admission(&mut c, &buckets, &slots, "other", 300, prev)
                .await
                .unwrap()
                .is_none()
        );
    }
    assert_eq!(
        redis::cmd("GET")
            .arg(&buckets[1])
            .query_async::<i32>(&mut c)
            .await
            .unwrap(),
        1
    );
    let stalled = std::future::pending::<redis::RedisResult<(i32, u32, u64, i32, u64)>>();
    let proof = admission::recover_admission(&mut c, &buckets, &slots, "ours", 300, prev);
    let (reply, confirmed) = tokio::time::timeout(
        Duration::from_secs(2),
        crate::cache::confirm_redis_write(Duration::from_millis(50), stalled, proof),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(confirmed);
    assert_eq!(reply, (1, 1, now, 0, 0));
    assert_eq!(
        redis::cmd("GET")
            .arg(&buckets[1])
            .query_async::<i32>(&mut c)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_timeout_charges_local_rpm_and_releases_both_slots() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("p13_timeout_{}:", uuid::Uuid::new_v4().simple());
    let (auth, cache) = rpm_test_store(&url, prefix).await;
    let key = ApiKeyAuthRecord {
        id: "a".into(),
        owner_id: Some("u".into()),
        rpm: 10,
        max_concurrency: Some(1),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };

    // Stall only this multiplexed connection, past both the admission and the
    // read that settles its nonce. Redis can still run the queued admission
    // after the caller gave up, before SlotLease's release.
    let mut conn = cache.state_redis_connection().unwrap();
    let mut observer = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut block = redis::cmd("BLPOP");
    block
        .arg(cache.redis_key("empty"))
        .arg(cache.command_timeout().as_secs_f64() * 2.0 + 0.3);
    let (blocked, admission) = tokio::join!(
        biased;
        block.query_async::<()>(&mut conn),
        auth.admit_ingress(&key, current_time_ms(), "timeout"),
    );
    assert!(blocked.unwrap_err().is_timeout());
    let (rpm, permit) = admission.unwrap();
    assert!(rpm.allowed);
    assert_eq!(rpm.current, 1);
    assert_eq!(rpm.reservation.unwrap().backend, RpmChargeBackend::Local);
    // A missing permit would make the gateway issue a second token.
    let permit = permit.expect("unknown fate keeps the original token");
    let held = vec![permit.slot_token.to_string()];
    for scope in ["key:a", "user:u"] {
        assert_eq!(local_tokens(&auth, scope), held);
    }

    // The original lands late. It must be the only token in either scope.
    let mut slots = redis::pipe();
    for scope in ["key:a", "user:u"] {
        slots
            .cmd("ZRANGE")
            .arg(cache.redis_key(&format!("conc:slot:{scope}")))
            .arg(0)
            .arg(-1);
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (a, b): (Vec<String>, Vec<String>) =
                slots.query_async(&mut observer).await.unwrap();
            if !a.is_empty() || !b.is_empty() {
                assert_eq!((a, b), (held.clone(), held.clone()));
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the late original grant was observed");

    drop(permit);
    for scope in ["key:a", "user:u"] {
        assert!(local_tokens(&auth, scope).is_empty());
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (a, b): (Vec<String>, Vec<String>) =
                slots.query_async(&mut observer).await.unwrap();
            if a.is_empty() && b.is_empty() {
                break;
            }
            assert!(a.iter().chain(&b).all(|token| *token == held[0]));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both ingress slots released after Redis recovery");
}

fn local_tokens(auth: &GatewayAuthStore, scope: &str) -> Vec<String> {
    auth.local_slots
        .get(scope)
        .map(|held| held.keys().cloned().collect())
        .unwrap_or_default()
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn unconfirmed_admission_respects_a_full_local_scope_and_refunds_local_rpm() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("p1t_full_{}:", uuid::Uuid::new_v4().simple());
    let (auth, cache) = rpm_test_store(&url, prefix).await;
    let key = ApiKeyAuthRecord {
        id: "a".into(),
        owner_id: Some("u".into()),
        rpm: 10,
        max_concurrency: Some(1),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };
    let occupied = auth
        .try_local_scopes(&["user:u".to_string()], [1, 0], "held")
        .unwrap_or_else(|_| panic!("empty scope"));
    let mut conn = cache.state_redis_connection().unwrap();
    let mut observer = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let mut block = redis::cmd("BLPOP");
    block
        .arg(cache.redis_key("empty"))
        .arg(cache.command_timeout().as_secs_f64() * 2.0 + 0.3);
    let (_, admission) = tokio::join!(
        biased;
        block.query_async::<()>(&mut conn),
        auth.admit_ingress(&key, current_time_ms(), "full"),
    );
    assert!(matches!(
        admission,
        Err(StoreError::UserConcurrencyLimitExceeded { max: 1, .. })
    ));
    assert!(local_tokens(&auth, "key:a").is_empty());
    assert_eq!(local_tokens(&auth, "user:u"), ["held"]);
    assert!(auth.local_rpm.iter().all(|bucket| bucket.value().0 == 0));
    drop(occupied);

    let mut counts = redis::pipe();
    for scope in ["key:a", "user:u"] {
        counts
            .cmd("ZCARD")
            .arg(cache.redis_key(&format!("conc:slot:{scope}")));
    }
    tokio::time::timeout(Duration::from_secs(3), async {
        while counts
            .query_async::<(u32, u32)>(&mut observer)
            .await
            .unwrap()
            != (0, 0)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a refused request releases its late grant");
}

#[tokio::test]
async fn local_scopes_are_all_or_nothing_and_reclaimed_on_drop() {
    let db = StoreDatabase::Postgres(
        build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
    );
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(db, cache, AuthStoreConfig::default());
    let pair = |key: &str| [format!("key:{key}"), "user:u".to_string()];

    let first = auth
        .try_local_scopes(&pair("a"), [1, 2], "first")
        .unwrap_or_else(|_| panic!("empty scopes"));
    assert_eq!(local_tokens(&auth, "key:a"), ["first"]);
    assert_eq!(local_tokens(&auth, "user:u"), ["first"]);
    // The index names the full scope. A full user scope gives the key back.
    assert_eq!(
        auth.try_local_scopes(&pair("a"), [1, 2], "second").err(),
        Some(0)
    );
    assert_eq!(
        auth.try_local_scopes(&pair("b"), [1, 1], "second").err(),
        Some(1)
    );
    assert!(local_tokens(&auth, "key:b").is_empty());
    assert_eq!(local_tokens(&auth, "user:u"), ["first"]);

    // A waiter takes the slot as soon as the holder is dropped.
    let scopes = pair("a");
    let (next, ()) = tokio::join!(
        auth.acquire_local_scopes(&scopes, [1, 1], "second"),
        async {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(first);
        },
    );
    let next = next.unwrap_or_else(|_| panic!("released scopes"));
    assert_eq!(local_tokens(&auth, "key:a"), ["second"]);
    assert_eq!(local_tokens(&auth, "user:u"), ["second"]);
    drop(next);
    assert!(local_tokens(&auth, "key:a").is_empty());
    assert!(local_tokens(&auth, "user:u").is_empty());
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_timeout_adopts_the_original_grant_without_a_second_permit() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("p1t_adopt_{}:", uuid::Uuid::new_v4().simple());
    let (auth, cache) = rpm_test_store(&url, prefix).await;
    let key = ApiKeyAuthRecord {
        id: "a".into(),
        owner_id: Some("u".into()),
        rpm: 10,
        max_concurrency: Some(1),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };
    let mut conn = cache.state_redis_connection().unwrap();
    let mut observer = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    // Load the script first. A NOSCRIPT reply after the timeout runs nothing.
    let warm = ApiKeyAuthRecord {
        id: "warm".into(),
        rpm: 10,
        max_concurrency: Some(1),
        ..Default::default()
    };
    let (_, primed) = auth
        .admit_ingress(&warm, current_time_ms(), "warm")
        .await
        .unwrap();
    assert!(primed.is_some());
    // The admission times out, then runs before the read that settles it.
    let mut block = redis::cmd("BLPOP");
    block
        .arg(cache.redis_key("empty"))
        .arg(cache.command_timeout().as_secs_f64() * 1.5);
    let started = Instant::now();
    let (_, admission) = tokio::join!(
        biased;
        block.query_async::<()>(&mut conn),
        auth.admit_ingress(&key, current_time_ms(), "adopted"),
    );
    assert!(started.elapsed() > cache.command_timeout());
    let (rpm, permit) = admission.unwrap();
    let permit = permit.expect("original grant must be adopted");
    let charge = rpm.reservation.unwrap();
    assert_eq!((rpm.current, charge.backend), (1, RpmChargeBackend::Redis));
    let mut state = redis::pipe();
    for scope in ["key:a", "user:u"] {
        state
            .cmd("ZRANGE")
            .arg(cache.redis_key(&format!("conc:slot:{scope}")))
            .arg(0)
            .arg(-1);
    }
    state
        .cmd("GET")
        .arg(cache.redis_key(&format!("rpm:key:a:{}", charge.bucket)));
    let held = vec![permit.slot_token.to_string()];
    let live: (Vec<String>, Vec<String>, Option<u32>) =
        state.query_async(&mut observer).await.unwrap();
    assert_eq!(live, (held.clone(), held, Some(1)));
    drop(permit);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let (a, b, _): (Vec<String>, Vec<String>, Option<u32>) =
                state.query_async(&mut observer).await.unwrap();
            if a.is_empty() && b.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("adopted grant is released once");
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn voided_admission_refuses_its_late_original_without_writes() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (_, cache) = rpm_test_store(&url, format!("p1t_void_{}:", uuid::Uuid::new_v4())).await;
    let mut c = cache.state_redis_connection().unwrap();
    let (now, _): (u64, u64) = redis::cmd("TIME").query_async(&mut c).await.unwrap();
    let bucket = now / 60;
    let slots = ["key", "user"].map(|k| cache.redis_key(k));
    let buckets = ["current", "next"].map(|k| cache.redis_key(k));
    let (active, hint) = (cache.redis_key("active"), cache.redis_key("hint"));
    type Reply = (i32, u32, u64, i32, u64);
    let admit = |token: &'static str| {
        let mut call = admission::ADMIT_SCRIPT.prepare_invoke();
        call.key(&buckets[0])
            .key(&slots[0])
            .key(&slots[1])
            .key(&active)
            .key(&hint)
            .key(&buckets[1])
            .arg(bucket)
            .arg(10)
            .arg(300)
            .arg(2)
            .arg(2)
            .arg(token)
            .arg("key")
            .arg("user");
        call
    };
    let gone = admission::resolve_admission(&mut c, &buckets, &slots, "late", 300, bucket)
        .await
        .unwrap();
    assert_eq!(gone.0, -3);
    let refused: Reply = admit("late").invoke_async(&mut c).await.unwrap();
    assert_eq!(refused.0, -1);
    let untouched: usize = redis::cmd("EXISTS")
        .arg(&buckets[..])
        .arg(&slots[..])
        .arg(&active)
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(untouched, 0);
    // Voiding one nonce affects nobody else, and a grant is never voided.
    let other: Reply = admit("other").invoke_async(&mut c).await.unwrap();
    assert_eq!((other.0, other.1), (1, 1));
    for _ in 0..2 {
        let kept = admission::resolve_admission(&mut c, &buckets, &slots, "other", 300, bucket)
            .await
            .unwrap();
        assert_eq!((kept.0, kept.1, kept.2), (1, 1, other.2));
    }
    let voids: (bool, bool) = redis::pipe()
        .cmd("EXISTS")
        .arg(format!("{}:void:late", slots[0]))
        .cmd("EXISTS")
        .arg(format!("{}:void:other", slots[0]))
        .query_async(&mut c)
        .await
        .unwrap();
    assert_eq!(voids, (true, false));
    // A partial or mismatched pair is no grant, but it still occupies a slot.
    // -3 must remove it before the caller may use another token.
    for (token, stamps) in [("partial", vec![now]), ("mismatched", vec![now, now - 1])] {
        for (slot, stamp) in slots.iter().zip(stamps) {
            let _: i32 = redis::cmd("ZADD")
                .arg(slot)
                .arg(stamp)
                .arg(token)
                .query_async(&mut c)
                .await
                .unwrap();
        }
        let gone = admission::resolve_admission(&mut c, &buckets, &slots, token, 300, bucket)
            .await
            .unwrap();
        assert_eq!(gone.0, -3);
        let refused: Reply = admit(token).invoke_async(&mut c).await.unwrap();
        assert_eq!(refused.0, -1);
        for slot in &slots {
            let left: Vec<String> = redis::cmd("ZRANGE")
                .arg(slot)
                .arg(0)
                .arg(-1)
                .query_async(&mut c)
                .await
                .unwrap();
            assert_eq!(left, ["other"]);
        }
    }
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_lease_renews_live_pairs_but_never_restores_expired_or_replaced_slots() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("lease_test_{}:", uuid::Uuid::new_v4().simple());
    let mut clients = Vec::new();
    for _ in 0..2 {
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            ..Default::default()
        }));
        cache.connect_state_redis(&url).await.unwrap();
        let db = StoreDatabase::Postgres(
            build_pg_pool("postgresql://postgres@127.0.0.1:1/test", 2).unwrap(),
        );
        clients.push(GatewayAuthStore::new(
            db,
            cache,
            AuthStoreConfig {
                slot_ttl_sec: 10,
                ..Default::default()
            },
        ));
    }
    let (a, b) = (&clients[0], &clients[1]);
    let record = |id: &str| ApiKeyAuthRecord {
        id: id.into(),
        owner_id: Some(id.into()),
        rpm: 100,
        max_concurrency: Some(1),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };
    let mut conn = a.cache.state_redis_connection().unwrap();
    let mut permits = Vec::new();
    for id in ["live", "stale", "gone"] {
        permits.push(
            a.admit_ingress(&record(id), current_time_ms(), id)
                .await
                .unwrap()
                .1
                .unwrap(),
        );
    }
    let stale_key = format!("{prefix}conc:slot:key:stale");
    let live_scope = format!("{prefix}conc:slot:key:live");
    let before_renewal: u64 = redis::cmd("PEXPIRETIME")
        .arg(&live_scope)
        .query_async(&mut conn)
        .await
        .unwrap();
    let stale_user = format!("{prefix}conc:slot:user:stale");
    let gone_user = format!("{prefix}conc:slot:user:gone");
    let score = |key: &str, idx: usize| {
        let mut cmd = redis::cmd("ZSCORE");
        cmd.arg(key).arg(permits[idx].slot_token.as_str());
        cmd
    };
    let before: i64 = score(&stale_key, 1).query_async(&mut conn).await.unwrap();
    let _: i32 = redis::cmd("ZADD")
        .arg(&stale_user)
        .arg("XX")
        .arg(before - 10)
        .arg(permits[1].slot_token.as_str())
        .query_async(&mut conn)
        .await
        .unwrap();
    let removed: i32 = redis::cmd("ZREM")
        .arg(&gone_user)
        .arg(permits[2].slot_token.as_str())
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let replacement = b
        .acquire_key_and_user_concurrency("other", 1, Some("gone"), 1)
        .await
        .unwrap();
    // An expired second scope must prevent even the first score being refreshed.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let after_renewal: u64 = redis::cmd("PEXPIRETIME")
        .arg(&live_scope)
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(before_renewal, after_renewal);
    assert_eq!(
        score(&stale_key, 1)
            .query_async::<i64>(&mut conn)
            .await
            .unwrap(),
        before
    );
    assert_eq!(
        score(&stale_user, 1)
            .query_async::<i64>(&mut conn)
            .await
            .unwrap(),
        before - 10
    );
    assert_eq!(
        score(&gone_user, 2)
            .query_async::<Option<i64>>(&mut conn)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        b.active_concurrency_counts("stale", Some("stale")).await,
        (0, 0)
    );
    assert_eq!(
        b.active_concurrency_counts("live", Some("live")).await,
        (1, 1)
    );
    assert!(
        b.admit_ingress(&record("live"), current_time_ms(), "busy")
            .await
            .unwrap()
            .1
            .is_none()
    );
    drop(permits);
    tokio::time::timeout(Duration::from_secs(3), async {
        while b.active_concurrency_counts("live", Some("live")).await != (0, 0) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        b.active_concurrency_counts("other", Some("gone")).await,
        (1, 1)
    );
    drop(replacement);
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let n: i32 = redis::cmd("SCARD")
                .arg(format!("{prefix}conc:active:scopes"))
                .query_async(&mut conn)
                .await
                .unwrap();
            if n == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_single_scope_uses_only_the_configured_limit() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (auth, cache) = rpm_test_store(&url, format!("solo_{}:", uuid::Uuid::new_v4())).await;
    let mut conn = cache.state_redis_connection().unwrap();
    for key_only in [true, false] {
        let key = ApiKeyAuthRecord {
            id: if key_only { "solo-key" } else { "solo-user" }.into(),
            owner_id: Some("u".into()),
            rpm: 3,
            max_concurrency: key_only.then_some(1),
            owner_max_concurrency: (!key_only).then_some(1),
            ..Default::default()
        };
        let (rpm, permit) = auth.admit_ingress(&key, 1, "one").await.unwrap();
        let permit = permit.expect("only the configured scope should have a lease");
        assert!(rpm.allowed && permit.quota_hint_clear());
        let (busy, denied) = auth.admit_ingress(&key, 1, "busy").await.unwrap();
        assert!(busy.allowed && denied.is_none());
        for (scope, expected) in [
            (format!("key:{}", key.id), i32::from(key_only)),
            ("user:u".to_owned(), i32::from(!key_only)),
        ] {
            let count: i32 = redis::cmd("ZCARD")
                .arg(cache.redis_key(&format!("conc:slot:{scope}")))
                .query_async(&mut conn)
                .await
                .unwrap();
            assert_eq!(count, expected);
        }
        auth.rollback_rpm_reservation(&key.id, busy.reservation_for_rollback().unwrap())
            .await;
        drop(permit);
        tokio::time::timeout(Duration::from_secs(2), async {
            while redis::cmd("SCARD")
                .arg(cache.redis_key("conc:active:scopes"))
                .query_async::<i32>(&mut conn)
                .await
                .unwrap()
                != 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_adjacent_minute_charges_and_refunds_only_the_server_bucket() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (auth, cache) = rpm_test_store(&url, format!("edge_{}:", uuid::Uuid::new_v4())).await;
    let key = ApiKeyAuthRecord {
        id: "edge".into(),
        owner_id: Some("u".into()),
        rpm: 1,
        max_concurrency: Some(2),
        owner_max_concurrency: Some(2),
        ..Default::default()
    };
    let mut conn = cache.state_redis_connection().unwrap();
    let (sec, _): (u64, u64) = redis::cmd("TIME").query_async(&mut conn).await.unwrap();
    let previous = sec / 60 - 1;
    let (rpm, permit) = auth
        .admit_ingress(&key, previous * 60000, "edge")
        .await
        .unwrap();
    assert!(permit.is_some());
    let charge = rpm.reservation_for_rollback().unwrap();
    assert!(charge.bucket > previous);
    assert_eq!(rpm.reset_at_ms, (charge.bucket + 1) * 60000);
    let count = |bucket| cache.redis_key(&format!("rpm:key:edge:{bucket}"));
    let charged = count(charge.bucket);
    assert_eq!(
        redis::cmd("GET")
            .arg(count(previous))
            .query_async::<Option<i32>>(&mut conn)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        redis::cmd("GET")
            .arg(&charged)
            .query_async::<i32>(&mut conn)
            .await
            .unwrap(),
        1
    );
    auth.rollback_rpm_reservation(&key.id, charge).await;
    assert_eq!(
        redis::cmd("GET")
            .arg(&charged)
            .query_async::<i32>(&mut conn)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_coalesces_expiry_writes_and_repairs_short_ttls() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (auth, cache) = rpm_test_store(&url, format!("ttl_{}:", uuid::Uuid::new_v4())).await;
    let key = ApiKeyAuthRecord {
        id: "ttl".into(),
        rpm: 10,
        max_concurrency: Some(3),
        ..Default::default()
    };
    let mut conn = cache.state_redis_connection().unwrap();
    let slot = cache.redis_key("conc:slot:key:ttl");
    let mut holds = Vec::new();
    let mut previous = 0;
    for i in 0..3 {
        if i == 2 {
            redis::cmd("EXPIRE")
                .arg(&slot)
                .arg(10)
                .query_async::<()>(&mut conn)
                .await
                .unwrap();
        }
        let (rpm, permit) = auth
            .admit_ingress(&key, current_time_ms(), "ttl")
            .await
            .unwrap();
        holds.push(permit.unwrap());
        let bucket = rpm.reservation_for_rollback().unwrap().bucket;
        let expiry: i64 = redis::cmd("PEXPIRETIME")
            .arg(&slot)
            .query_async(&mut conn)
            .await
            .unwrap();
        let ttl: i64 = redis::cmd("TTL")
            .arg(&slot)
            .query_async(&mut conn)
            .await
            .unwrap();
        let rpm_expiry: u64 = redis::cmd("EXPIRETIME")
            .arg(cache.redis_key(&format!("rpm:key:ttl:{bucket}")))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!(ttl >= auth.slot_ttl_sec as i64 + 60);
        assert!(rpm_expiry >= (bucket + 1) * 60 + 120);
        if i == 1 {
            assert_eq!(expiry, previous);
        }
        previous = expiry;
    }
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_cached_script_charges_exactly_once_after_a_cache_miss() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let (auth, cache) = rpm_test_store(&url, format!("ingress_{}:", uuid::Uuid::new_v4())).await;
    let key = ApiKeyAuthRecord {
        id: "cold".into(),
        rpm: 5,
        max_concurrency: Some(2),
        ..Default::default()
    };
    let (first, first_permit) = auth
        .admit_ingress(&key, current_time_ms(), "first")
        .await
        .unwrap();
    assert_eq!(first.current, 1);
    let mut conn = cache.state_redis_connection().unwrap();
    let exists: Vec<bool> = redis::cmd("SCRIPT")
        .arg("EXISTS")
        .arg(admission::ADMIT_SCRIPT.get_hash())
        .query_async(&mut conn)
        .await
        .unwrap();
    assert_eq!(exists, [true]);
    // Force a NOSCRIPT without flushing any other client's script cache.
    let mut missed = false;
    let reply = admission::admission_command(
        &mut conn,
        |cached| {
            let mut cmd = redis::cmd(if cached { "EVALSHA" } else { "EVAL" });
            cmd.arg(if cached {
                "0000000000000000000000000000000000000000"
            } else {
                "return {1,2,3,4,5}"
            })
            .arg(0);
            cmd
        },
        &mut missed,
    )
    .await
    .unwrap();
    assert!(missed);
    assert_eq!(reply, (1, 2, 3, 4, 5));
    let failed = admission::admission_command(
        &mut conn,
        |cached| {
            assert!(cached, "non-NOSCRIPT errors must never replay");
            let mut cmd = redis::cmd("EVAL");
            cmd.arg("return redis.error_reply('ERR rejection')").arg(0);
            cmd
        },
        &mut missed,
    )
    .await;
    assert!(failed.is_err());
    let (second, second_permit) = auth
        .admit_ingress(&key, current_time_ms(), "second")
        .await
        .unwrap();
    assert_eq!(
        second.current,
        if first.reset_at_ms == second.reset_at_ms {
            2
        } else {
            1
        }
    );
    assert!(first_permit.is_some() && second_permit.is_some());
}

#[tokio::test]
#[ignore = "requires the isolated CLI Replay state Redis"]
async fn ingress_pair_has_one_winner_no_half_slot_and_exact_rpm_rollback() {
    let url = std::env::var("VM2API_TEST_REDIS_STATE_URL").unwrap();
    assert!(url.starts_with("redis://127.0.0.1:"));
    let prefix = format!("p13_test_{}:", uuid::Uuid::new_v4().simple());
    let (a, cache) = rpm_test_store(&url, prefix.clone()).await;
    let (b, _) = rpm_test_store(&url, prefix).await;
    let key = ApiKeyAuthRecord {
        id: "a".into(),
        owner_id: Some("u".into()),
        rpm: 100,
        max_concurrency: Some(1),
        owner_max_concurrency: Some(1),
        ..Default::default()
    };
    let mut other = key.clone();
    other.id = "b".into();
    let (left, right) = tokio::join!(
        a.admit_ingress(&key, 1, "a"),
        b.admit_ingress(&other, 1, "b")
    );
    let (r, p) = left.unwrap();
    let (s, q) = right.unwrap();
    assert!(r.allowed && s.allowed);
    assert_ne!(p.is_some(), q.is_some());
    let (winner, loser) = if p.is_some() {
        (&key, &other)
    } else {
        (&other, &key)
    };
    let permit = p.or(q).unwrap();
    assert!(permit.quota_hint_clear());
    let mut conn = cache.state_redis_connection().unwrap();
    let active = cache.redis_key("conc:active:scopes");
    let mut members: Vec<String> = redis::cmd("SMEMBERS")
        .arg(&active)
        .query_async(&mut conn)
        .await
        .unwrap();
    members.sort();
    assert_eq!(members, [format!("key:{}", winner.id), "user:u".to_owned()]);
    let counts = || {
        let mut pipe = redis::pipe();
        for scope in [
            format!("key:{}", winner.id),
            format!("key:{}", loser.id),
            "user:u".to_owned(),
        ] {
            pipe.cmd("ZCARD")
                .arg(cache.redis_key(&format!("conc:slot:{scope}")));
        }
        pipe
    };
    assert_eq!(
        counts()
            .query_async::<(u32, u32, u32)>(&mut conn)
            .await
            .unwrap(),
        (1, 0, 1)
    );
    for (k, charge) in [(&key, r), (&other, s)] {
        let res = charge.reservation_for_rollback().unwrap();
        assert_eq!(res.backend, RpmChargeBackend::Redis);
        b.rollback_rpm_reservation(&k.id, res).await;
        let n: i32 = redis::cmd("GET")
            .arg(cache.redis_key(&format!("rpm:key:{}:{}", k.id, res.bucket)))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(n, 0);
    }
    // The transport may dispose of the body outside the original runtime.
    std::thread::spawn(move || drop(permit)).join().unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while counts()
            .query_async::<(u32, u32, u32)>(&mut conn)
            .await
            .unwrap()
            != (0, 0, 0)
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        redis::cmd("SCARD")
            .arg(&active)
            .query_async::<usize>(&mut conn)
            .await
            .unwrap(),
        0
    );
    let _: () = redis::cmd("SET")
        .arg(cache.redis_key("quota:requests:full:a"))
        .arg(1)
        .arg("PX")
        .arg(5000)
        .query_async(&mut conn)
        .await
        .unwrap();
    let mut limited = key.clone();
    limited.rpm = 1;
    let (first, slot) = a.admit_ingress(&limited, 1, "full").await.unwrap();
    let slot = slot.unwrap();
    assert!(!slot.quota_hint_clear());
    let (again, none) = b.admit_ingress(&limited, 1, "denied").await.unwrap();
    assert!(none.is_none());
    if first.reset_at_ms == again.reset_at_ms {
        assert!(!again.allowed);
        assert!(again.reservation.is_none());
    }
}

#[tokio::test]
async fn two_redis_clients_share_one_rpm_charge_even_with_skew() {
    let Ok(url) = std::env::var("VM2API_TEST_REDIS_STATE_URL") else {
        return;
    };
    let prefix = format!("test_rpm_race_{}:", uuid::Uuid::new_v4().simple());
    let (a, _) = rpm_test_store(&url, prefix.clone()).await;
    let (b, _) = rpm_test_store(&url, prefix).await;
    for id in ["race", "rollover"] {
        let (first, second) = tokio::join!(
            a.check_and_incr_rpm(id, 1, 1),
            b.check_and_incr_rpm(id, 1, current_time_ms()),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        // Distinct Redis minutes legitimately allow one charge each.
        if first.reset_at_ms != second.reset_at_ms {
            assert!(first.allowed && second.allowed);
            continue;
        }
        assert_ne!(first.allowed, second.allowed);
        assert_eq!((first.current, second.current), (1, 1));
        let (winner, loser) = if first.allowed {
            (first, second)
        } else {
            (second, first)
        };
        assert!(loser.reservation_for_rollback().is_none());
        let charge = winner.reservation_for_rollback().unwrap();
        assert_eq!(charge.backend, RpmChargeBackend::Redis);
        b.rollback_rpm_reservation(id, charge).await;
        assert_eq!(a.peek_rpm_count(id, 1).await, 0);
        return;
    }
    panic!("Redis minute changed during both races");
}

#[tokio::test]
async fn redis_rpm_uses_server_minute_for_skewed_charges_peeks_and_rollback() {
    let Ok(url) = std::env::var("VM2API_TEST_REDIS_STATE_URL") else {
        return;
    };
    let prefix = format!("test_rpm_window_{}:", uuid::Uuid::new_v4().simple());
    let (auth, cache) = rpm_test_store(&url, prefix).await;
    let mut conn = cache.state_redis_connection().unwrap();
    let id = "window";
    let key = |bucket| cache.redis_key(&format!("rpm:key:{id}:{bucket}"));
    let stale = key(0);
    // A speculative request for minute zero must neither read nor write its value.
    let _: () = redis::cmd("SET")
        .arg(&stale)
        .arg(7)
        .arg("EX")
        .arg(120)
        .query_async(&mut conn)
        .await
        .unwrap();
    for _ in 0..2 {
        let first = auth.check_and_incr_rpm(id, 1, 1).await.unwrap();
        let reservation = first
            .reservation_for_rollback()
            .expect("first server charge");
        assert_eq!(reservation.backend, RpmChargeBackend::Redis);
        assert!(reservation.bucket > 0);
        assert_eq!(first.current, 1);
        assert_eq!(first.reset_at_ms, (reservation.bucket + 1) * 60_000);
        let ttl: i64 = redis::cmd("TTL")
            .arg(key(reservation.bucket))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!((1..=120).contains(&ttl));
        let peek = auth.check_rpm_peek(id, 1, 1).await.unwrap();
        let count = auth.peek_rpm_count(id, 1).await;
        let next = auth
            .check_and_incr_rpm(id, 1, first.reset_at_ms + 60_000)
            .await
            .unwrap();
        auth.rollback_rpm_reservation(id, reservation).await;
        // If real Redis time crossed the boundary, undo both distinct charges
        // and verify the full sequence in the new minute.
        if first.reset_at_ms != next.reset_at_ms {
            auth.rollback_rpm_reservation(id, next.reservation_for_rollback().unwrap())
                .await;
            continue;
        }
        assert_eq!(count, 1);
        for rejected in [peek, next] {
            assert!(!rejected.allowed);
            assert_eq!(rejected.current, 1);
            assert_eq!(rejected.reset_at_ms, first.reset_at_ms);
            assert!((1..=60).contains(&rejected.retry_after_sec));
            assert!(rejected.reservation_for_rollback().is_none());
        }
        let counts: Vec<i64> = redis::cmd("MGET")
            .arg(&stale)
            .arg(key(first.reset_at_ms / 60_000 - 1))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert_eq!(counts, [7, 0]);
        let _: usize = redis::cmd("DEL")
            .arg(&stale)
            .arg(key(first.reset_at_ms / 60_000 - 1))
            .query_async(&mut conn)
            .await
            .unwrap();
        return;
    }
    panic!("Redis window rolled twice during the same test");
}

#[tokio::test]
async fn rpm_rollback_targets_charging_backend_when_redis_recovers() {
    let redis_url = std::env::var("VM2API_TEST_REDIS_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(redis_url) = redis_url else {
        return;
    };

    let prefix = format!("test_rpm_backend_rb_{}:", uuid::Uuid::new_v4().simple());
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig {
        key_prefix: prefix,
        ..GatewayCacheConfig::default()
    }));
    let db = StoreDatabase::Postgres(
        build_pg_pool("postgresql://postgres:postgres@127.0.0.1:1/vm2api", 2).unwrap(),
    );
    let auth = GatewayAuthStore::new(db, Arc::clone(&cache), AuthStoreConfig::default());
    let now_ms = current_time_ms();
    let key_id = "ak_rpm_recover";

    // 1. Redis unavailable -> charges local counter & returns Local reservation.
    let local_charge = auth.check_and_incr_rpm(key_id, 5, now_ms).await.unwrap();
    assert!(local_charge.allowed);
    let local_res = local_charge.reservation_for_rollback().unwrap();
    assert_eq!(local_res.backend, RpmChargeBackend::Local);
    assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);

    // 2. Redis recovers -> next charge hits Redis & returns Redis reservation.
    cache.connect_state_redis(&redis_url).await.unwrap();
    let redis_charge = auth.check_and_incr_rpm(key_id, 5, now_ms).await.unwrap();
    assert!(redis_charge.allowed);
    let redis_res = redis_charge.reservation_for_rollback().unwrap();
    assert_eq!(redis_res.backend, RpmChargeBackend::Redis);
    assert_eq!(redis_charge.current, 1);
    assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);

    // 3. Roll back the earlier Local reservation AFTER Redis recovered:
    //    must decrement ONLY local_rpm (to 0) and leave Redis count at 1!
    auth.rollback_rpm_reservation(key_id, local_res).await;
    assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 1);
    let local_key = format!("key:{key_id}:{}", local_res.bucket);
    assert_eq!(auth.local_rpm.get(&local_key).map(|e| e.0), Some(0));

    // 4. Roll back the Redis reservation -> decrements Redis count cleanly to 0.
    auth.rollback_rpm_reservation(key_id, redis_res).await;
    assert_eq!(auth.peek_rpm_count(key_id, now_ms).await, 0);
}
