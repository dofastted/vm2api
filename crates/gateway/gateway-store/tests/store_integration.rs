use compact_str::CompactString;
use gateway_store::*;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "gateway-store-{prefix}-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn test_env_url(keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

fn test_pg_url() -> Option<String> {
    test_env_url(&["TEST_PG_URL", "VM2API_TEST_PG_URL"])
}

fn test_redis_url() -> Option<String> {
    test_env_url(&["TEST_REDIS_URL", "VM2API_TEST_REDIS_URL"])
}

fn test_redis_state_url() -> Option<String> {
    test_env_url(&["TEST_REDIS_STATE_URL", "VM2API_TEST_REDIS_STATE_URL"])
}

struct TestPg {
    base_url: String,
    schema: String,
    url: String,
    pool: PgPool,
}

impl TestPg {
    async fn open(tag: &str) -> Option<Self> {
        let base_url = test_pg_url()?;
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let clean: String = tag
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(14)
            .collect();
        let schema = format!(
            "st_{clean}_{}_{}_{n}",
            std::process::id(),
            nanos % 1_000_000
        );
        let admin = build_pg_pool(&base_url, 2).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create isolated schema");
        drop(client);
        admin.close();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let pool = build_pg_pool(&url, 8).expect("build test pg pool");
        let pg = Self {
            base_url,
            schema,
            url,
            pool,
        };
        init_test_pg_schema(&pg.pool).await;
        Some(pg)
    }

    fn db(&self) -> StoreDatabase {
        StoreDatabase::Postgres(self.pool.clone())
    }

    async fn cleanup(self) {
        self.pool.close();
        if let Ok(admin) = build_pg_pool(&self.base_url, 2) {
            if let Ok(client) = admin.get().await {
                let _ = client
                    .batch_execute(&format!(
                        "DROP SCHEMA IF EXISTS \"{}\" CASCADE",
                        self.schema
                    ))
                    .await;
            }
            admin.close();
        }
    }
}

async fn init_test_pg_schema(pool: &PgPool) {
    let client = pool.get().await.expect("get pg client for schema init");
    client
        .batch_execute(
            r#"
            CREATE TABLE IF NOT EXISTS schema_migrations (
                version TEXT PRIMARY KEY,
                name TEXT,
                checksum TEXT,
                applied_at TEXT
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT
            );
            CREATE TABLE IF NOT EXISTS users (
                id TEXT PRIMARY KEY,
                email TEXT NOT NULL,
                username TEXT NOT NULL,
                password_hash TEXT NOT NULL DEFAULT '',
                role TEXT NOT NULL DEFAULT 'user',
                status TEXT NOT NULL DEFAULT 'active',
                concurrency INTEGER NOT NULL DEFAULT 0,
                deleted_at TEXT
            );
            CREATE TABLE IF NOT EXISTS groups (
                id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                rate_multiplier DOUBLE PRECISION NOT NULL DEFAULT 1.0,
                deleted_at TEXT
            );
            INSERT INTO groups (id, name, rate_multiplier) VALUES (1, 'coding', 1.0)
            ON CONFLICT (id) DO NOTHING;
            CREATE TABLE IF NOT EXISTS api_keys (
                id TEXT PRIMARY KEY,
                name TEXT,
                key TEXT UNIQUE NOT NULL,
                status TEXT DEFAULT 'active',
                max_concurrency INTEGER DEFAULT 2,
                quota_requests BIGINT DEFAULT 0,
                quota_requests_used BIGINT DEFAULT 0,
                rpm INTEGER DEFAULT 0,
                expires_at TEXT,
                created_at TEXT,
                updated_at TEXT,
                last_used_at TEXT,
                requests BIGINT DEFAULT 0,
                tokens_in BIGINT DEFAULT 0,
                tokens_out BIGINT DEFAULT 0,
                key_hash TEXT,
                cache_read_tokens BIGINT DEFAULT 0,
                cache_creation_tokens BIGINT DEFAULT 0,
                category TEXT NOT NULL DEFAULT 'oauth',
                user_id TEXT,
                group_id BIGINT DEFAULT 1,
                quota DOUBLE PRECISION NOT NULL DEFAULT 0,
                quota_used DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                rate_limit_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_5h DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_1d DOUBLE PRECISION NOT NULL DEFAULT 0,
                usage_7d DOUBLE PRECISION NOT NULL DEFAULT 0,
                window_5h_start TEXT,
                window_1d_start TEXT,
                window_7d_start TEXT,
                deleted_at TEXT,
                group_type TEXT NOT NULL DEFAULT 'all',
                allowed_vms TEXT NOT NULL DEFAULT '[]',
                vm_pool_id TEXT,
                allowed_models TEXT NOT NULL DEFAULT '[]',
                owner_id TEXT,
                permission_tier TEXT NOT NULL DEFAULT 'platform',
                default_pool_id TEXT,
                pool_binding_mode TEXT NOT NULL DEFAULT 'legacy_scope',
                allowed_endpoints TEXT NOT NULL DEFAULT '[]',
                allowed_gemini_envs TEXT NOT NULL DEFAULT '[]',
                api_endpoint_id TEXT,
                key_prefix TEXT,
                key_suffix TEXT
            );
            CREATE TABLE IF NOT EXISTS api_key_pool_bindings (
                api_key_id TEXT NOT NULL,
                pool_id TEXT NOT NULL,
                is_default INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (api_key_id, pool_id)
            );
            CREATE TABLE IF NOT EXISTS scheduler_pools (
                id TEXT PRIMARY KEY,
                jev_profile TEXT NOT NULL DEFAULT 'inherit_global'
            );
            CREATE TABLE IF NOT EXISTS api_endpoints (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL DEFAULT '',
                disabled INTEGER NOT NULL DEFAULT 0,
                prefix TEXT,
                base_url TEXT NOT NULL,
                headers_json TEXT,
                disable_cooling INTEGER NOT NULL DEFAULT 0,
                priority INTEGER NOT NULL DEFAULT 0,
                protocol TEXT NOT NULL DEFAULT 'anthropic',
                body_policy TEXT NOT NULL DEFAULT 'caller',
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS api_endpoint_keys (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                api_key TEXT NOT NULL,
                proxy_url TEXT,
                disabled INTEGER NOT NULL DEFAULT 0,
                cooldown_until TEXT,
                created_at TEXT
            );
            CREATE TABLE IF NOT EXISTS vm_daily_session_creations (
                platform TEXT NOT NULL,
                account_key TEXT NOT NULL,
                day_key TEXT NOT NULL,
                session_id TEXT NOT NULL,
                vm_id TEXT NOT NULL,
                created_at BIGINT NOT NULL,
                PRIMARY KEY (platform, account_key, day_key, session_id)
            );
            CREATE TABLE IF NOT EXISTS api_endpoint_models (
                id TEXT PRIMARY KEY,
                endpoint_id TEXT NOT NULL,
                sort INTEGER NOT NULL DEFAULT 0,
                upstream_name TEXT NOT NULL,
                alias TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS usage_logs (
                id TEXT PRIMARY KEY,
                request_id TEXT UNIQUE,
                created_at TEXT NOT NULL,
                log_mode TEXT,
                method TEXT,
                path TEXT,
                protocol TEXT,
                model TEXT,
                stream INTEGER,
                status INTEGER,
                duration_ms BIGINT,
                api_key_kind TEXT,
                api_key_id TEXT,
                vm_id TEXT,
                account_id TEXT,
                workspace TEXT,
                input_tokens BIGINT,
                output_tokens BIGINT,
                error_code TEXT,
                error_message TEXT,
                user_agent TEXT,
                ip_address TEXT,
                api_key_presented TEXT,
                has_tools INTEGER,
                via TEXT,
                cache_read_tokens BIGINT,
                cache_creation_tokens BIGINT,
                cache_creation_5m_tokens BIGINT,
                cache_creation_1h_tokens BIGINT,
                requested_model TEXT,
                upstream_model TEXT,
                model_mismatch INTEGER,
                first_token_ms BIGINT,
                first_byte_ms BIGINT,
                generation_ms BIGINT,
                stop_reason TEXT,
                attempt_count INTEGER,
                final_state TEXT,
                final_account_id TEXT,
                usage_account_id TEXT,
                input_cost DOUBLE PRECISION,
                output_cost DOUBLE PRECISION,
                cache_read_cost DOUBLE PRECISION,
                cache_creation_cost DOUBLE PRECISION,
                web_search_requests INTEGER,
                web_search_cost DOUBLE PRECISION,
                total_cost DOUBLE PRECISION,
                pricing_model TEXT,
                price_source TEXT,
                price_version TEXT,
                user_id TEXT,
                group_id BIGINT,
                actual_cost DOUBLE PRECISION,
                rate_multiplier DOUBLE PRECISION,
                service_tier TEXT,
                upstream_service_tier TEXT,
                speed TEXT,
                long_context INTEGER,
                session_id TEXT,
                outbound_session_id TEXT,
                scheduler_session_id TEXT,
                reasoning_effort TEXT,
                actual_reasoning_effort TEXT,
                inbound_device_id TEXT,
                upstream_status INTEGER,
                upstream_400_message TEXT,
                intercept TEXT,
                jev_state TEXT,
                vm_owner_user_id TEXT,
                image_model TEXT,
                image_usage TEXT,
                image_billing_snapshot JSONB,
                image_input_tokens BIGINT,
                image_output_tokens BIGINT,
                image_cost DOUBLE PRECISION,
                advisor_usage TEXT,
                advisor_cost DOUBLE PRECISION,
                upstream_type TEXT,
                error_details TEXT
            );
            CREATE TABLE IF NOT EXISTS request_attempts (
                id BIGSERIAL PRIMARY KEY,
                request_id TEXT NOT NULL,
                attempt_no INTEGER NOT NULL,
                vm_id TEXT,
                account_id TEXT,
                model TEXT,
                selection_reason TEXT,
                selection_notes_json TEXT,
                started_at TEXT NOT NULL,
                completed_at TEXT,
                upstream_status INTEGER,
                error_scope TEXT,
                action TEXT,
                cooldown_until BIGINT,
                downstream_committed INTEGER NOT NULL DEFAULT 0,
                terminal_state TEXT,
                usage_json TEXT,
                wait_ms BIGINT,
                ttft_ms BIGINT,
                latency_ms BIGINT,
                queue_wait_ms BIGINT,
                scheduling_ms BIGINT,
                error_code TEXT,
                upstream_type TEXT,
                error_details_json TEXT,
                hop_request_id TEXT,
                provider_run_id TEXT,
                provider_turn_id TEXT,
                provider_attempt_id BIGINT,
                provider_request_id TEXT,
                UNIQUE(request_id, attempt_no)
            );
            CREATE TABLE IF NOT EXISTS request_log_debug (
                request_id TEXT PRIMARY KEY,
                ts TEXT NOT NULL,
                record_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS refusal_guards (
                fingerprint TEXT PRIMARY KEY,
                model TEXT NOT NULL DEFAULT '',
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                error_message TEXT,
                preview TEXT,
                expires_at TEXT,
                signature TEXT,
                chunk_signatures TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_dynamic_rules (
                rule_id TEXT PRIMARY KEY,
                category TEXT NOT NULL,
                source_kind TEXT NOT NULL,
                status TEXT NOT NULL DEFAULT 'shadow',
                phrases_json TEXT NOT NULL,
                confidence DOUBLE PRECISION NOT NULL DEFAULT 0.0,
                distinct_principals INTEGER NOT NULL DEFAULT 1,
                principal_hashes_json TEXT NOT NULL DEFAULT '[]',
                source_request_id TEXT,
                upstream_error_preview TEXT,
                sample_preview TEXT,
                hit_count BIGINT NOT NULL DEFAULT 0,
                shadow_hit_count BIGINT NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                promoted_at TEXT,
                expires_at TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_risk_dynamic_rules_status_expires
                ON risk_dynamic_rules (status, expires_at);
            CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                device_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                fingerprint TEXT,
                reason TEXT,
                subject_kind TEXT NOT NULL DEFAULT 'device',
                identity_value TEXT,
                session_id TEXT,
                violations INTEGER NOT NULL DEFAULT 1,
                expires_at TEXT
            );
            CREATE TABLE IF NOT EXISTS risk_device_aliases (
                alias_key TEXT PRIMARY KEY,
                device_key TEXT NOT NULL REFERENCES refusal_device_blocks(device_id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS refusal_session_blocks (
                session_id TEXT PRIMARY KEY,
                first_seen_at TEXT NOT NULL,
                last_seen_at TEXT NOT NULL,
                hit_count BIGINT NOT NULL DEFAULT 0,
                source_request_id TEXT,
                account_id TEXT,
                model TEXT,
                preview TEXT,
                reason TEXT
            );
            CREATE TABLE IF NOT EXISTS scheduler_credential_health_states (
                node_type TEXT NOT NULL,
                node_id TEXT NOT NULL,
                axis TEXT NOT NULL,
                scope_kind TEXT NOT NULL DEFAULT 'account',
                scope_id TEXT NOT NULL DEFAULT '',
                channel TEXT NOT NULL,
                code TEXT NOT NULL,
                source TEXT NOT NULL,
                observed_at_ms BIGINT NOT NULL,
                until_ms BIGINT NOT NULL DEFAULT 0,
                confirm_deadline_ms BIGINT NOT NULL DEFAULT 0,
                history_json TEXT NOT NULL DEFAULT '[]',
                updated_at TEXT NOT NULL,
                codex_grant TEXT,
                PRIMARY KEY (node_type, node_id, axis, scope_kind, scope_id)
            );
            "#,
        )
        .await
        .expect("init pg schema");
}

#[tokio::test]
async fn pg_pool_concurrent_writes_and_reads_have_zero_errors() {
    let Some(pg) = TestPg::open("pgconc").await else {
        return;
    };

    let sink = GatewayLogSink::new(
        pg.db(),
        LogSinkConfig {
            batch_size: 32,
            max_pending: 5_000,
            flush_interval: Duration::from_millis(20),
            ..LogSinkConfig::default()
        },
    );

    // Spawn 16 concurrent writers + 4 concurrent readers hammering PG18 simultaneously.
    let mut handles = Vec::new();
    for worker in 0..16usize {
        let s = Arc::clone(&sink);
        handles.push(tokio::spawn(async move {
            for seq in 0..25usize {
                let req_id = format!("req-{worker}-{seq}");
                s.enqueue_usage(UsageLogRow {
                    id: req_id.clone(),
                    request_id: req_id.clone(),
                    created_at: "2026-12-06T00:00:00.000Z".to_string(),
                    model: Some("claude-sonnet-4-6".to_string()),
                    status: Some(200),
                    input_tokens: 100,
                    output_tokens: 50,
                    ..Default::default()
                });
                // Begin + Complete attempt rows in the same burst to test merge upsert!
                s.enqueue_attempt(RequestAttemptRow {
                    request_id: req_id.clone(),
                    attempt_no: 1,
                    vm_id: Some("vm-1".to_string()),
                    started_at: Some("2026-12-06T00:00:00.000Z".to_string()),
                    downstream_committed: Some(1),
                    terminal_state: Some("completed".to_string()),
                    ..Default::default()
                });
                // Out-of-order late "started" row MUST NOT regress downstream_committed or terminal_state.
                s.enqueue_attempt(RequestAttemptRow {
                    request_id: req_id.clone(),
                    attempt_no: 1,
                    downstream_committed: Some(0),
                    terminal_state: Some("started".to_string()),
                    ..Default::default()
                });
                s.enqueue_debug(RequestDebugRow::with_truncated_json(
                    req_id,
                    "2026-12-06T00:00:00.000Z".to_string(),
                    r#"{"ok":true}"#,
                ));
            }
        }));
    }

    for _ in 0..4usize {
        let pool = pg.pool.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..20 {
                let client = pool.get().await.expect("concurrent PG pool get");
                let count: i64 = client
                    .query_one("SELECT COUNT(*) FROM usage_logs", &[])
                    .await
                    .expect("concurrent PG read")
                    .get(0);
                assert!(count >= 0);
                drop(client);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }));
    }

    for h in handles {
        h.await.expect("task panicked");
    }

    let drain = sink
        .drain(Duration::from_secs(10))
        .await
        .expect("drain succeeded");
    assert!(!drain.timed_out);
    assert_eq!(drain.errors, 0);

    let client = pg.pool.get().await.unwrap();
    let usage_count: i64 = client
        .query_one("SELECT COUNT(*) FROM usage_logs", &[])
        .await
        .unwrap()
        .get(0);
    let attempt_count: i64 = client
        .query_one("SELECT COUNT(*) FROM request_attempts", &[])
        .await
        .unwrap()
        .get(0);
    let debug_count: i64 = client
        .query_one("SELECT COUNT(*) FROM request_log_debug", &[])
        .await
        .unwrap()
        .get(0);
    let regressed_attempts: i64 = client
        .query_one(
            "SELECT COUNT(*) FROM request_attempts WHERE downstream_committed <> 1 OR terminal_state <> 'completed'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    drop(client);

    assert_eq!(usage_count, 400);
    assert_eq!(attempt_count, 400);
    assert_eq!(debug_count, 400);
    assert_eq!(regressed_attempts, 0);
    pg.cleanup().await;
}

#[tokio::test]
async fn pg_lf_sha256_schema_migrations_verification() {
    let dir = TempDir::new("migrations");
    let mig_dir = dir.path.join("migrations");
    fs::create_dir_all(&mig_dir).unwrap();

    let sql_lf = "CREATE TABLE t1 (id TEXT PRIMARY KEY);\n";
    let sql_crlf = "CREATE TABLE t1 (id TEXT PRIMARY KEY);\r\n";
    fs::write(mig_dir.join("001_init.sql"), sql_lf).unwrap();
    fs::write(
        mig_dir.join("002_extra.sql"),
        "CREATE TABLE t2 (id TEXT);\n",
    )
    .unwrap();

    let lf_sum = migration_checksums(sql_lf).canonical;
    let crlf_sum = sha256_hex(sql_crlf.as_bytes());
    assert_ne!(lf_sum, crlf_sum);

    let Some(pg) = TestPg::open("mig").await else {
        return;
    };

    let client = pg.pool.get().await.unwrap();
    // Store Windows CRLF checksum for 001; verifier must accept it and normalize to LF-canonical.
    client
        .execute(
            "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES ('001', '001_init.sql', $1, '2026-01-01T00:00:00Z')",
            &[&crlf_sum],
        )
        .await
        .unwrap();

    let report = verify_pg_schema_migrations(&client, &mig_dir, true)
        .await
        .expect("CRLF variant should verify and normalize");
    assert_eq!(report.verified, 1);
    assert_eq!(report.normalized_checksums, 1);
    assert_eq!(report.pending_files, vec!["002_extra.sql"]);

    // Verify stored checksum is now canonical LF SHA-256.
    let stored: String = client
        .query_one(
            "SELECT checksum FROM schema_migrations WHERE version = '001'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, lf_sum);

    // Tampered migration must fail verification.
    fs::write(
        mig_dir.join("001_init.sql"),
        "CREATE TABLE tampered (x INT);\n",
    )
    .unwrap();
    let err = verify_pg_schema_migrations(&client, &mig_dir, false)
        .await
        .expect_err("tampered migration must fail");
    assert!(err.to_string().contains("checksum mismatch"));
    drop(client);
    pg.cleanup().await;
}

#[test]
fn l1_cache_prefix_invalidation_works_without_redis() {
    let cache = GatewayCache::new(GatewayCacheConfig::default());
    let listener_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&listener_hits);
    cache.register_listener(move |prefixes, _reason| {
        hits_clone.fetch_add(prefixes.len(), Ordering::SeqCst);
    });

    cache.set_l1("apikey:auth:h1", &"v1", Duration::from_secs(60));
    cache.set_l1("apikey:auth:h2", &"v2", Duration::from_secs(60));
    cache.set_l1("billing:bal:u1", &42.5f64, Duration::from_secs(60));
    cache.set_l1("sched:nodes", &"ok", Duration::from_secs(60));
    cache.set_l1("risk:guards:fp1", &"g1", Duration::from_secs(60));
    cache.set_neg_cached("badhash", Duration::from_secs(30));

    let removed = cache.invalidate_prefixes(&["apikey:".to_string()], Some("admin_update"));
    assert_eq!(removed, 3); // 2 positive + 1 neg
    assert!(cache.get_l1::<String>("apikey:auth:h1").is_none());
    assert!(cache.get_l1::<String>("apikey:auth:h2").is_none());
    assert!(!cache.is_neg_cached("badhash"));
    // Other prefixes remain untouched.
    assert_eq!(cache.get_l1::<f64>("billing:bal:u1"), Some(42.5));
    assert_eq!(cache.get_l1::<String>("sched:nodes").as_deref(), Some("ok"));
    assert_eq!(
        cache.get_l1::<String>("risk:guards:fp1").as_deref(),
        Some("g1")
    );
    assert_eq!(listener_hits.load(Ordering::SeqCst), 1);

    // Multi-prefix invalidation across all remaining domains.
    let all_prefixes: Vec<String> = ALL_CACHE_PREFIXES
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let removed_rest = cache.invalidate_prefixes(&all_prefixes, Some("full_reset"));
    assert_eq!(removed_rest, 3);
    assert_eq!(cache.l1_len(), 0);
}

#[tokio::test]
async fn api_key_auth_quota_cap_hit_flushes_immediately_and_invalidates_cache() {
    let Some(pg) = TestPg::open("authquota").await else {
        return;
    };

    let secret = "test-hmac-secret";
    let raw_key = "sk-vm-0123456789abcdef0123456789abcdef";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());

    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO users (id, email, username, role, status) VALUES ('u1', 'u1@test', 'u1', 'user', 'active')",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO groups (id, name, rate_multiplier) VALUES (2, 'vip', 1.5)",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, user_id, group_id, quota, quota_used, rate_limit_5h, allowed_vms, allowed_models)
                 VALUES ('key_1', 'test', 'hmac:' || $1, $1, 'active', 2, 'u1', 2, 10.0, 0.0, 5.0, '[\"vm-a\"]', '[\"claude-sonnet-4-6\"]')",
                &[&key_hash],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO scheduler_pools (id, jev_profile) VALUES ('pool_1', 'bypass_trusted')",
                &[],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('key_1', 'pool_1', 1)",
                &[],
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            hash_secret: Some(secret.to_string()),
            write_behind_enabled: true,
            ..Default::default()
        },
    );

    // 1. Authenticate valid key -> populates L1 cache.
    let rec = auth
        .authenticate_api_key(raw_key)
        .await
        .unwrap()
        .expect("valid key");
    assert_eq!(rec.id.as_str(), "key_1");
    assert_eq!(rec.rate_multiplier, 1.5);
    assert_eq!(rec.allowed_pool_ids.len(), 1);
    assert_eq!(rec.allowed_pool_ids[0].as_str(), "pool_1");
    assert_eq!(rec.allowed_vms[0].as_str(), "vm-a");
    assert_eq!(
        rec.tier_policy
            .as_ref()
            .and_then(|tp| tp.get("jev_profile"))
            .and_then(|v| v.as_str()),
        Some("bypass_trusted")
    );
    assert_eq!(
        rec.tier_policy
            .as_ref()
            .and_then(|tp| tp.get("pool_jev_profiles"))
            .and_then(|m| m.get("pool_1"))
            .and_then(|v| v.as_str()),
        Some("bypass_trusted")
    );
    assert!(
        cache
            .get_l1_raw(&format!("apikey:auth:v2:{key_hash}"))
            .is_some()
    );

    // 2. Invalid key populates bounded L1 negative cache.
    assert!(
        auth.authenticate_api_key("sk-vm-invalid")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(cache.neg_l1_len(), 1);

    // 3. Concurrency permit enforcement + RAII release.
    let p1 = auth.acquire_concurrency("key_1", 2).await.unwrap();
    let p2 = auth.acquire_concurrency("key_1", 2).await.unwrap();
    let err = auth.acquire_concurrency("key_1", 2).await.unwrap_err();
    assert!(matches!(
        err,
        StoreError::ConcurrencyLimitExceeded { max: 2, .. }
    ));
    drop(p1);
    let _p3 = auth.acquire_concurrency("key_1", 2).await.unwrap();
    drop(p2);

    // 4. Below-cap billing delta stays in write-behind dirty queue (not yet flushed to DB).
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_1"),
        requests: 1,
        tokens_in: 1000,
        tokens_out: 200,
        cache_read: 50,
        cache_write: 10,
        cost_usd: 2.0,
        now_ms: 1_700_000_000_000,
        force_sync_flush: false,
    })
    .await
    .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 1);
    // Auth read-your-writes overlay immediately reflects $2.00 spend.
    let mid = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert!((mid.quota_used - 2.0).abs() < 1e-6);

    // 5. Next delta hits the $5.00 5h window cap -> MUST flush synchronously + invalidate L1 cache!
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_1"),
        requests: 1,
        tokens_in: 2000,
        tokens_out: 400,
        cache_read: 0,
        cache_write: 0,
        cost_usd: 3.5,
        now_ms: 1_700_000_060_000,
        force_sync_flush: false,
    })
    .await
    .unwrap();
    // L1 entry was immediately invalidated on cap-hit!
    assert!(
        cache
            .get_l1_raw(&format!("apikey:auth:v2:{key_hash}"))
            .is_none()
    );
    assert_eq!(auth.pending_local_dirty_count(), 0);

    // DB immediately holds the combined $5.50 (2.0 + 3.5) spend without waiting for timer!
    let (db_quota_used, db_usage_5h, db_status): (f64, f64, String) = {
        let client = pg.pool.get().await.unwrap();
        let r = client
            .query_one(
                "SELECT quota_used, usage_5h, status FROM api_keys WHERE id = 'key_1'",
                &[],
            )
            .await
            .unwrap();
        (r.get(0), r.get(1), r.get(2))
    };
    assert!((db_quota_used - 5.5).abs() < 1e-6);
    assert!((db_usage_5h - 5.5).abs() < 1e-6);
    assert_eq!(db_status, "active");

    // Quota verdict detects 5h window exceeded immediately.
    let reloaded = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert!(matches!(
        check_api_key_quota(&reloaded, 1_700_000_120_000),
        QuotaCheckVerdict::WindowExceeded { window: "5h", .. }
    ));

    // 6. Crossing total USD quota ($10.0) flips DB status to `quota_exhausted` immediately.
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_1"),
        requests: 1,
        cost_usd: 5.0,
        now_ms: 1_700_000_180_000,
        force_sync_flush: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let final_rec = auth.authenticate_api_key(raw_key).await.unwrap().unwrap();
    assert_eq!(final_rec.status.as_str(), "quota_exhausted");
    assert!(matches!(
        check_api_key_quota(&final_rec, 1_700_000_180_000),
        QuotaCheckVerdict::UsdQuotaExhausted { .. }
    ));
    pg.cleanup().await;
}

#[tokio::test]
async fn api_key_expiry_and_request_quota_overlay_and_cap_hit_enforcement() {
    let Some(pg) = TestPg::open("authreq").await else {
        return;
    };

    let secret = "test-hmac-secret-expiry-req";
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            hash_secret: Some(secret.to_string()),
            write_behind_enabled: true,
            ..Default::default()
        },
    );

    let exp_raw = "kin-test-expired-key-123456";
    let exp_hash = auth.hash_api_key(exp_raw);
    let req_raw = "kin-test-request-quota-key-123456";
    let req_hash = auth.hash_api_key(req_raw);

    {
        let client = pg.pool.get().await.unwrap();
        let exp_k = format!("hmac:{exp_hash}");
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, expires_at, quota_requests, quota_requests_used)
                 VALUES ('key_exp', 'exp-key', $1, $2, 'active', '2023-11-14T22:13:20.000Z', 0, 0)",
                &[&exp_k, &exp_hash],
            )
            .await
            .unwrap();
        let req_k = format!("hmac:{req_hash}");
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, quota_requests, quota_requests_used, quota)
                 VALUES ('key_req', 'req-key', $1, $2, 'active', 2, 0, 0.0)",
                &[&req_k, &req_hash],
            )
            .await
            .unwrap();
    }

    // 2023-11-14T22:13:20.000Z == 1_700_000_000_000 ms
    let before_exp_ms = 1_699_999_999_999u64;
    let at_exp_ms = 1_700_000_000_000u64;

    // 1. Key is allowed 1ms before `expires_at` and rejected at/after `expires_at`.
    let exp_rec = auth.authenticate_api_key(exp_raw).await.unwrap().unwrap();
    assert_eq!(
        check_api_key_quota(&exp_rec, before_exp_ms),
        QuotaCheckVerdict::Allowed
    );
    assert_eq!(
        check_api_key_quota(&exp_rec, at_exp_ms),
        QuotaCheckVerdict::Expired {
            expires_at: "2023-11-14T22:13:20.000Z".to_string()
        }
    );

    // 2. Request-count quota (`quota_requests = 2`) with $0 USD quota:
    //    Request 1 stays in write-behind overlay and immediately increments `quota_requests_used` to 1.
    let req_rec0 = auth.authenticate_api_key(req_raw).await.unwrap().unwrap();
    assert_eq!(
        check_api_key_quota(&req_rec0, before_exp_ms),
        QuotaCheckVerdict::Allowed
    );

    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_req"),
        requests: 1,
        cost_usd: 0.0,
        now_ms: before_exp_ms,
        force_sync_flush: false,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 1);

    let req_rec1 = auth.authenticate_api_key(req_raw).await.unwrap().unwrap();
    assert_eq!(extract_request_quota(&req_rec1), (2, 1));
    assert_eq!(
        check_api_key_quota(&req_rec1, before_exp_ms),
        QuotaCheckVerdict::Allowed
    );

    // 3. Request 2 hits `quota_requests == 2`: MUST synchronously flush combined count to DB,
    //    invalidate L1 cache, and reject subsequent `check_api_key_quota` calls immediately.
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_req"),
        requests: 1,
        cost_usd: 0.0,
        now_ms: before_exp_ms + 500,
        force_sync_flush: false,
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(auth.pending_local_dirty_count(), 0);
    assert!(
        cache
            .get_l1_raw(&format!("apikey:auth:v2:{}", auth.hash_api_key(req_raw)))
            .is_none()
    );

    let db_req_used: i64 = {
        let client = pg.pool.get().await.unwrap();
        client
            .query_one(
                "SELECT quota_requests_used FROM api_keys WHERE id = 'key_req'",
                &[],
            )
            .await
            .unwrap()
            .get(0)
    };
    assert_eq!(db_req_used, 2);

    let req_rec2 = auth.authenticate_api_key(req_raw).await.unwrap().unwrap();
    assert_eq!(extract_request_quota(&req_rec2), (2, 2));
    assert_eq!(
        check_api_key_quota(&req_rec2, before_exp_ms + 1_000),
        QuotaCheckVerdict::RequestsQuotaExhausted { limit: 2, used: 2 }
    );
    pg.cleanup().await;
}

#[tokio::test]
#[ignore = "requires Node with project dependencies, PostgreSQL and Redis"]
async fn embedded_usage_shared_redis() {
    check_embedded_usage(None).await;
}

#[tokio::test]
#[ignore = "requires Node with project dependencies, PostgreSQL and separate Redis cache and state DBs"]
async fn embedded_usage_split_redis() {
    let state_url = test_redis_state_url().expect("test state Redis required");
    check_embedded_usage(Some(&state_url)).await;
}

async fn check_embedded_usage(state: Option<&str>) {
    let cache_url = test_redis_url().expect("test Redis required");
    let pg = TestPg::open("usageowner").await.expect("test PG required");
    let prefix = format!("{}:", pg.schema);
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(cache_url.clone()),
            redis_state_url: state.map(str::to_owned),
            ..Default::default()
        })
        .await,
    );
    assert!(cache.has_redis() && cache.has_state_redis());
    assert_eq!(cache.has_separate_state_redis(), state.is_some());
    let auth = GatewayAuthStore::new(
        pg.db(),
        cache,
        AuthStoreConfig {
            hash_secret: Some(pg.schema.clone()),
            master_api_key: Some(String::new()),
            ..Default::default()
        },
    );
    let raw = format!("sk-vm-{}", pg.schema);
    let client = pg.pool.get().await.unwrap();
    client
        .execute(
            "INSERT INTO api_keys (id, name, key, key_hash, status, quota)
             VALUES ('usage-owner', 'test', 'hmac:' || $1, $1, 'active', 3.0)",
            &[&auth.hash_api_key(&raw)],
        )
        .await
        .unwrap();
    let now = chrono::Utc::now().timestamp_millis() as u64;
    let delta = |cost_usd| BillingDelta {
        api_key_id: CompactString::const_new("usage-owner"),
        requests: 1,
        cost_usd,
        now_ms: now,
        ..Default::default()
    };
    let initial = auth.authenticate_api_key(&raw).await.unwrap().unwrap();
    assert_eq!(initial.quota_used, 0.0);
    auth.record_billing_delta(delta(1.25)).await.unwrap();

    // Give Node the first chance to drain the real queue, including shutdown.
    // If it ACKs this delta, Rust cannot retire the corresponding local overlay.
    let status = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../test/fixtures/embedded-usage-writer.mjs"
            ))
            .env("TEST_PG_URL", &pg.url)
            .env("TEST_REDIS_URL", &cache_url)
            .env("TEST_REDIS_STATE_URL", state.unwrap_or_default())
            .env("TEST_KEY_PREFIX", prefix)
            .env("KIN_GATEWAY_EMBEDDED", "1")
            .env("KIN_RUST_DATAPLANE_MODE", "all")
            .env("KIN_RUST_DATAPLANE_PLATFORMS", "all")
            .kill_on_drop(true)
            .status(),
    )
    .await
    .expect("Node usage drain timed out")
    .unwrap();
    assert!(status.success(), "Node usage drain failed: {status}");
    let first = auth.flush_pending_billing(10).await.unwrap();
    auth.record_billing_delta(delta(1.25)).await.unwrap();
    let second = auth.flush_pending_billing(10).await.unwrap();

    // Verify the persisted total separately: an orphaned overlay makes 2.50 look like 3.75.
    let totals = "SELECT requests, quota_used, status FROM api_keys WHERE id = 'usage-owner'";
    let row = client.query_one(totals, &[]).await.unwrap();
    let view = auth.authenticate_api_key(&raw).await.unwrap().unwrap();
    let pending = auth.pending_billing_count();

    // Spending the last 0.50 must still trigger the real limit.
    auth.record_billing_delta(delta(0.5)).await.unwrap();
    let final_row = client.query_one(totals, &[]).await.unwrap();
    let at_limit = auth.authenticate_api_key(&raw).await.unwrap().unwrap();
    let final_pending = auth.pending_billing_count();
    drop(client);
    drop(auth);
    pg.cleanup().await;

    assert_eq!(row.get::<_, i64>(0), 2);
    assert_eq!(row.get::<_, f64>(1), 2.5);
    assert_eq!(row.get::<_, &str>(2), "active");
    assert_eq!(view.quota_used, 2.5);
    assert_eq!(check_api_key_quota(&view, now), QuotaCheckVerdict::Allowed);
    assert_eq!(pending, 0);
    assert_eq!((first.flushed, second.flushed), (1, 1));

    assert_eq!(final_row.get::<_, i64>(0), 3);
    assert_eq!(final_row.get::<_, f64>(1), 3.0);
    assert_eq!(final_row.get::<_, &str>(2), "quota_exhausted");
    assert_eq!(final_pending, 0);
    assert_eq!(
        check_api_key_quota(&at_limit, now),
        QuotaCheckVerdict::UsdQuotaExhausted {
            limit: 3.0,
            used: 3.0
        }
    );
}

#[tokio::test]
async fn billing_delta_sort_by_key_id_and_batch_flush_reclaim_semantics() {
    // 1. Verify deterministic ascending key_id ordering (prevents PG 40P01 deadlocks).
    let mut entries = vec![
        AccumulatedBillingDelta {
            key_id: "key_z".to_string(),
            requests: 1,
            cost_usd: 1.0,
            ..Default::default()
        },
        AccumulatedBillingDelta {
            key_id: "key_a".to_string(),
            requests: 2,
            cost_usd: 2.0,
            ..Default::default()
        },
        AccumulatedBillingDelta {
            key_id: "key_m".to_string(),
            requests: 3,
            cost_usd: 3.0,
            ..Default::default()
        },
    ];
    sort_billing_entries_by_key_id(&mut entries);
    let ordered: Vec<&str> = entries.iter().map(|e| e.key_id.as_str()).collect();
    assert_eq!(ordered, vec!["key_a", "key_m", "key_z"]);

    // 2. Verify write-behind batch flush persists multiple keys and re-adds on failure.
    let Some(pg) = TestPg::open("billbatch").await else {
        return;
    };
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('key_b', 'b', 'k_b', 'hb', 'active');
                 INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('key_a', 'a', 'k_a', 'ha', 'active');",
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        pg.db(),
        cache,
        AuthStoreConfig {
            write_behind_enabled: true,
            ..Default::default()
        },
    );

    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_b"),
        requests: 2,
        tokens_in: 500,
        cost_usd: 0.75,
        now_ms: 1_700_000_000_000,
        ..Default::default()
    })
    .await
    .unwrap();
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_a"),
        requests: 1,
        tokens_in: 300,
        cost_usd: 0.25,
        now_ms: 1_700_000_000_000,
        ..Default::default()
    })
    .await
    .unwrap();

    let report = auth.flush_pending_billing(200).await.unwrap();
    assert_eq!(report.flushed, 2);
    assert_eq!(report.failed, 0);
    assert_eq!(auth.pending_local_dirty_count(), 0);

    // Simulate DB failure (drop api_keys table) -> failed flush MUST re-add deltas losslessly!
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("key_a"),
        requests: 4,
        cost_usd: 1.25,
        now_ms: 1_700_000_001_000,
        ..Default::default()
    })
    .await
    .unwrap();
    {
        let client = pg.pool.get().await.unwrap();
        client.batch_execute("DROP TABLE api_keys").await.unwrap();
    }

    assert!(auth.flush_pending_billing(200).await.is_err());
    // Delta was reclaimed back into local dirty queue so zero billing data was lost.
    assert_eq!(auth.pending_local_dirty_count(), 1);
    pg.cleanup().await;
}

#[tokio::test]
async fn log_sink_backpressure_drops_debug_before_usage_and_truncates_512k_utf8() {
    let pg = TestPg::open("logbp").await;
    let db = match pg.as_ref() {
        Some(p) => p.db(),
        None => StoreDatabase::Postgres(
            build_pg_pool("postgresql://vm2api:test@127.0.0.1:1/vm2api", 2).unwrap(),
        ),
    };

    // Disable background worker so we can deterministically fill queue to max_pending=4.
    let sink = GatewayLogSink::new(
        db,
        LogSinkConfig {
            batch_size: 16,
            max_pending: 4,
            auto_spawn_worker: false,
            ..LogSinkConfig::default()
        },
    );

    // Enqueue 2 debug rows + 2 usage rows (queue now at max_pending=4).
    for i in 0..2 {
        sink.enqueue_debug(RequestDebugRow {
            request_id: format!("dbg-{i}"),
            ts: "2026-12-06T00:00:00Z".to_string(),
            record_json: r#"{"debug":true}"#.to_string(),
        });
        sink.enqueue_usage(UsageLogRow {
            id: format!("u-{i}"),
            request_id: format!("u-{i}"),
            reasoning_effort: Some("ultra".to_owned()),
            actual_reasoning_effort: (i == 0).then(|| "xhigh".to_owned()),
            created_at: "2026-12-06T00:00:00Z".to_string(),
            ..Default::default()
        });
    }

    // Overflow with another debug row -> dropped immediately.
    sink.enqueue_debug(RequestDebugRow {
        request_id: "dbg-overflow".to_string(),
        ts: "2026-12-06T00:00:00Z".to_string(),
        record_json: r#"{"dropped":true}"#.to_string(),
    });
    assert_eq!(sink.stats().dropped_debug, 1);
    assert_eq!(sink.stats().dropped_usage, 0);

    // Overflow with 2 more usage rows -> evicts the 2 queued debug rows so ALL 4 usage rows survive!
    for i in 2..4 {
        sink.enqueue_usage(UsageLogRow {
            id: format!("u-{i}"),
            request_id: format!("u-{i}"),
            reasoning_effort: Some("ultra".to_owned()),
            actual_reasoning_effort: (i == 0).then(|| "xhigh".to_owned()),
            created_at: "2026-12-06T00:00:00Z".to_string(),
            ..Default::default()
        });
    }
    let st = sink.stats();
    assert_eq!(st.pending_usage, 4);
    assert_eq!(st.pending_debug, 0);
    assert_eq!(st.dropped_debug, 3);
    assert_eq!(st.dropped_usage, 0);

    // Verify 4 MiB UTF-8 truncation produces strictly valid JSON <= MAX_DEBUG_RECORD_BYTES.
    let huge = "你好世界".repeat(400_000); // > 4.8 MB UTF-8
    let truncated = truncate_debug_record_json(&huge, MAX_DEBUG_RECORD_BYTES);
    assert!(truncated.len() <= MAX_DEBUG_RECORD_BYTES);
    let parsed: serde_json::Value =
        serde_json::from_str(&truncated).expect("truncated debug payload must be valid JSON");
    assert_eq!(parsed["_truncated"], serde_json::Value::Bool(true));

    // Verify PG UNNEST SQL column counts match 78 / 29 / 3 exactly.
    assert_eq!(USAGE_LOG_COLUMNS.len(), 79);
    assert_eq!(REQUEST_ATTEMPT_COLUMNS.len(), 29);
    assert_eq!(REQUEST_DEBUG_COLUMNS.len(), 3);
    let usage_sql = build_unnest_insert_sql(
        "usage_logs",
        USAGE_LOG_COLUMNS,
        "ON CONFLICT (request_id) DO NOTHING",
    );
    assert!(usage_sql.contains("$78::text[]"));
    assert!(usage_sql.contains("$79::jsonb[]"));
    let att_sql = build_unnest_insert_sql("request_attempts", REQUEST_ATTEMPT_COLUMNS, "");
    assert!(att_sql.contains("$29::text[]"));

    // Verify drain flushes all 4 preserved usage rows cleanly when live PG18 is configured.
    if let Some(pg) = pg {
        let drain = sink.drain(Duration::from_secs(5)).await.unwrap();
        assert!(!drain.timed_out);
        assert_eq!(drain.usage_flushed, 4);
        assert_eq!(drain.debug_flushed, 0);
        let client = pg.pool.get().await.unwrap();
        let rows = client
            .query(
                "SELECT reasoning_effort, actual_reasoning_effort FROM usage_logs ORDER BY id",
                &[],
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), 4);
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some("ultra"));
            assert_eq!(
                row.get::<_, Option<String>>(1).as_deref(),
                (i == 0).then_some("xhigh")
            );
        }
        drop(client);
        pg.cleanup().await;
    }
}

#[tokio::test]
async fn runtime_view_file_cache_live_updates_on_write_with_zero_per_request_reads() {
    let dir = TempDir::new("runtime-view");
    let config_dir = dir.path.join("config");
    let vms_dir = dir.path.join("vms");
    let vm1_cred_dir = vms_dir.join("vm-1").join("cli-home");
    let vm1_worker_dir = vms_dir.join("vm-1").join("worker");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&vm1_cred_dir).unwrap();
    fs::create_dir_all(&vm1_worker_dir).unwrap();

    let routing_path = config_dir.join("routing.json");
    fs::write(&routing_path, r#"{"mode":"v1","max_attempts":2}"#).unwrap();
    fs::write(
        vms_dir.join("vm-1.json"),
        r#"{
            "id": "vm-1",
            "status": "running",
            "dataplane": "crag",
            "crag_kernel_version": "2.1.0",
            "schedulable": true,
            "claude": { "account_uuid": "acc-1", "account_tier": "max" },
            "fingerprint": { "machine_id": "mid-1234" }
        }"#,
    )
    .unwrap();
    // Reserved file must be ignored.
    fs::write(vms_dir.join("active.json"), r#"{"id":"active"}"#).unwrap();

    let cred_path = vm1_cred_dir.join("credentials.json");
    fs::write(&cred_path, r#"{"access_token":"tok-v1"}"#).unwrap();
    let worker_cfg = vm1_worker_dir.join("config.json");
    fs::write(&worker_cfg, r#"{"token":"worker-v1"}"#).unwrap();

    let view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.path.clone(),
            routing_file: routing_path.clone(),
            mtime_fallback_interval: Duration::from_millis(60),
            enable_watcher: true,
        },
        None,
        None,
    )
    .expect("create runtime view");

    assert_eq!(view.routing().raw["mode"], "v1");
    assert_eq!(view.list_vms().len(), 1);
    let vm = view.get_vm("vm-1").expect("vm-1 loaded");
    assert_eq!(vm.node_key.as_str(), "claude_vm:vm-1");
    assert_eq!(vm.account_id.as_deref(), Some("acc-1"));
    assert_eq!(vm.plan_tier.as_deref(), Some("max"));
    assert_eq!(vm.fingerprint_machine_id.as_deref(), Some("mid-1234"));

    // First read populates cache; subsequent reads serve identical Arc pointer without disk I/O.
    let tok1 = view.read_token_cached(&cred_path).unwrap();
    let tok2 = view.read_token_cached(&cred_path).unwrap();
    assert_eq!(&*tok1, r#"{"access_token":"tok-v1"}"#);
    assert!(Arc::ptr_eq(&tok1, &tok2));

    let w1 = view.read_token_cached(&worker_cfg).unwrap();
    assert_eq!(&*w1, r#"{"token":"worker-v1"}"#);

    // Mutate routing.json, vm-1.json, and credentials.json on disk and wait for live update.
    tokio::time::sleep(Duration::from_millis(30)).await;
    fs::write(&routing_path, r#"{"mode":"v2","max_attempts":5}"#).unwrap();
    fs::write(
        vms_dir.join("vm-1.json"),
        r#"{"id":"vm-1","status":"stopped","schedulable":false,"claude":{"account_uuid":"acc-1"}}"#,
    )
    .unwrap();
    fs::write(&cred_path, r#"{"access_token":"tok-v2-refreshed"}"#).unwrap();

    // Poll up to 1s for notify or mtime fallback to pick up changes automatically.
    let mut updated = false;
    for _ in 0..20 {
        if view.routing().raw["mode"] == "v2"
            && view
                .get_vm("vm-1")
                .map(|v| v.status == "stopped" && !v.schedulable)
                .unwrap_or(false)
            && &*view.read_token_cached(&cred_path).unwrap()
                == r#"{"access_token":"tok-v2-refreshed"}"#
        {
            updated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        updated,
        "RuntimeViewStore did not live-reload updated files"
    );
}

#[tokio::test]
async fn risk_snapshot_store_caches_policy_and_escalates_device_violations() {
    let Some(pg) = TestPg::open("risk").await else {
        return;
    };

    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO settings (key, value) VALUES ('refusal_guard_enabled', 'true');
                 INSERT INTO settings (key, value) VALUES ('refusal_upstream_400_block_enabled', 'false');
                 INSERT INTO settings (key, value) VALUES ('distill_rules', '[{\"id\":\"r1\"}]');
                 INSERT INTO settings (key, value) VALUES ('jev_intercept', '{\"enabled\":true}');
                 INSERT INTO refusal_guards (fingerprint, model, first_seen_at, last_seen_at) VALUES ('fp-abc', 'claude-sonnet-4-6', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let risk = RiskSnapshotStore::new(
        pg.db(),
        Arc::clone(&cache),
        RiskStoreConfig {
            refresh_interval: Duration::from_secs(60),
            ban_steps_min: vec![10, 10, 0],
            ..RiskStoreConfig::default()
        },
    );

    let snap = risk.refresh_all().await.unwrap();
    assert_eq!(
        snap.settings.get("refusal_guard_enabled"),
        Some(&serde_json::json!(true))
    );
    // The 400-block switch must travel with the other refusal policy keys, or the off setting is inert.
    assert_eq!(
        snap.settings.get("refusal_upstream_400_block_enabled"),
        Some(&serde_json::json!(false))
    );
    assert_eq!(snap.refusal_guards.len(), 1);
    assert_eq!(snap.distill_rules.len(), 1);
    assert_eq!(snap.jev_config["enabled"], serde_json::json!(true));
    // Hot-path lock-free read returns the same snapshot.
    assert_eq!(risk.refusal_policy_snapshot().refusal_guards.len(), 1);

    let principal = RiskPrincipal {
        owner_id: Some(CompactString::const_new("owner-1")),
        device_id: Some(CompactString::const_new("dev-xyz")),
        session_id: Some(CompactString::const_new("sess-1")),
        ..Default::default()
    };
    assert!(
        risk.find_device_or_session_ban(&principal)
            .await
            .unwrap()
            .is_none()
    );

    // Strike 1 -> 10 minute temporary ban.
    let ban1 = risk
        .record_violation(ViolationEvent {
            request_id: CompactString::const_new("req-1"),
            principal: principal.clone(),
            kind: CompactString::const_new("refusal_guard"),
            detail: Some("policy_violation".to_string()),
            occurred_at_ms: 1_700_000_000_000,
            ..Default::default()
        })
        .await
        .unwrap()
        .expect("strike 1 ban");
    assert_eq!(ban1.scope.as_str(), "device");
    assert_eq!(ban1.expires_at_ms, Some(1_700_000_000_000 + 10 * 60_000));

    // Strike 2 -> 10 minute ban, Strike 3 -> permanent ban (`expires_at_ms == None`).
    let _ban2 = risk
        .record_violation(ViolationEvent {
            request_id: CompactString::const_new("req-2"),
            principal: principal.clone(),
            kind: CompactString::const_new("refusal_guard"),
            occurred_at_ms: 1_700_000_001_000,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    let ban3 = risk
        .record_violation(ViolationEvent {
            request_id: CompactString::const_new("req-3"),
            principal: principal.clone(),
            kind: CompactString::const_new("refusal_guard"),
            occurred_at_ms: 1_700_000_002_000,
            ..Default::default()
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ban3.expires_at_ms, None);

    // Lookup finds the persisted permanent ban even after cache invalidation.
    cache.invalidate_prefixes(&["risk:".to_string()], Some("test"));
    let found = risk
        .find_device_or_session_ban(&principal)
        .await
        .unwrap()
        .expect("ban reloaded from DB");
    assert_eq!(found.expires_at_ms, None);
    assert_eq!(found.scope.as_str(), "device");
    risk.close();
    pg.cleanup().await;
}

#[test]
fn env_url_and_pool_resolution_aligns_with_node_pg_config() {
    use std::collections::HashMap;

    let make_lookup = |pairs: &[(&str, &str)]| {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    };

    // Direct URL takes precedence over discrete PG vars.
    let direct_pg = resolve_pg_database_url_from_lookup(make_lookup(&[
        ("VM2API_DATABASE_URL", "postgresql://u:p@db:5432/prod"),
        ("PGHOST", "ignored"),
    ]));
    assert_eq!(direct_pg.as_deref(), Some("postgresql://u:p@db:5432/prod"));

    // Discrete PG vars assemble percent-encoded DSN.
    let discrete_pg = resolve_pg_database_url_from_lookup(make_lookup(&[
        ("VM2API_PG_HOST", "127.0.0.1"),
        ("VM2API_PG_PORT", "55432"),
        ("VM2API_PG_USER", "vm2api"),
        ("VM2API_PG_PASSWORD", "p@ss/w:1"),
        ("DATABASE_DBNAME", "benchdb"),
        ("PGSSLMODE", "require"),
    ]));
    assert_eq!(
        discrete_pg.as_deref(),
        Some("postgresql://vm2api:p%40ss%2Fw%3A1@127.0.0.1:55432/benchdb?sslmode=require")
    );

    // Redis disabled flag returns None even when REDIS_URL is set.
    let disabled_redis = resolve_redis_url_from_lookup(make_lookup(&[
        ("VM2API_REDIS_DISABLED", "1"),
        ("REDIS_URL", "redis://127.0.0.1:6379"),
    ]));
    assert!(disabled_redis.is_none());

    // Discrete Redis vars with TLS + password + db index.
    let discrete_redis = resolve_redis_url_from_lookup(make_lookup(&[
        ("REDIS_HOST", "redis.internal"),
        ("REDIS_PORT", "6380"),
        ("REDIS_PASSWORD", "s3cr@t"),
        ("REDIS_DB", "2"),
        ("REDIS_ENABLE_TLS", "true"),
    ]));
    assert_eq!(
        discrete_redis.as_deref(),
        Some("rediss://:s3cr%40t@redis.internal:6380/2")
    );

    // Pool max clamping (default 24, min 4, max 200).
    assert_eq!(resolve_pg_pool_max_from_lookup(make_lookup(&[])), 24);
    assert_eq!(
        resolve_pg_pool_max_from_lookup(make_lookup(&[("VM2API_PG_POOL_MAX", "2")])),
        4
    );
    assert_eq!(
        resolve_pg_pool_max_from_lookup(make_lookup(&[("VM2API_PG_POOL_MAX", "512")])),
        200
    );
    assert_eq!(
        resolve_pg_pool_max_from_lookup(make_lookup(&[("VM2API_DB_MAX_OPEN_CONNS", "64")])),
        64
    );

    // Dedicated state Redis URL resolution (REDIS_STATE_URL / VM2API_REDIS_STATE_URL + disabled flags + external REDIS_URL fallback guard).
    assert!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("VM2API_REDIS_DISABLED", "1"),
            ("REDIS_STATE_URL", "redis://127.0.0.1:6380/0"),
        ]))
        .is_none()
    );
    assert!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("VM2API_REDIS_STATE_DISABLED", "1"),
            ("REDIS_STATE_URL", "redis://127.0.0.1:6380/0"),
        ]))
        .is_none()
    );
    assert!(resolve_redis_state_url_from_lookup(make_lookup(&[])).is_none());
    assert!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_URL", "redis://:secret@redis.example.com:6379/0"),
            ("REDIS_STATE_HOST", "127.0.0.1"),
            ("REDIS_STATE_PORT", "6380"),
        ]))
        .is_none(),
        "Compose loopback REDIS_STATE_HOST fallback must yield to external REDIS_URL"
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_URL", "redis://:secret@127.0.0.1:6379/0"),
            ("REDIS_STATE_HOST", "127.0.0.1"),
            ("REDIS_STATE_PORT", "6380"),
            ("REDIS_STATE_PASSWORD", "p@ss"),
        ]))
        .as_deref(),
        Some("redis://:p%40ss@127.0.0.1:6380/0")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_URL", "redis://:secret@redis.example.com:6379/0"),
            ("VM2API_REDIS_STATE_HOST", "127.0.0.1"),
            ("REDIS_STATE_PORT", "6380"),
        ]))
        .as_deref(),
        Some("redis://127.0.0.1:6380/0")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[(
            "REDIS_STATE_URL",
            "redis://127.0.0.1:6380/0"
        ),]))
        .as_deref(),
        Some("redis://127.0.0.1:6380/0")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("VM2API_REDIS_STATE_URL", "redis://state.internal:6381/1"),
            ("REDIS_STATE_URL", "redis://127.0.0.1:6380/0"),
        ]))
        .as_deref(),
        Some("redis://state.internal:6381/1")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_STATE_HOST", "state.internal"),
            ("REDIS_STATE_PORT", "6380"),
            ("REDIS_STATE_PASSWORD", "p@ss"),
            ("REDIS_STATE_DB", "1"),
            ("REDIS_STATE_ENABLE_TLS", "true"),
        ]))
        .as_deref(),
        Some("rediss://:p%40ss@state.internal:6380/1")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_STATE_HOST", "state.internal"),
            ("REDIS_ENABLE_TLS", "true"),
        ]))
        .as_deref(),
        Some("redis://state.internal:6379/0")
    );
    assert_eq!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("REDIS_STATE_HOST", "state.internal"),
            ("VM2API_REDIS_STATE_ENABLE_TLS", "true"),
            ("REDIS_STATE_ENABLE_TLS", "false"),
        ]))
        .as_deref(),
        Some("rediss://state.internal:6379/0")
    );
    // `REDIS_STATE_PASSWORD` (e.g. inherited from `${REDIS_PASSWORD}` in docker-compose) or
    // port/db/tls fields alone must NEVER trigger dual-Redis when URL & HOST are unset/empty.
    assert!(
        resolve_redis_state_url_from_lookup(make_lookup(&[(
            "REDIS_STATE_PASSWORD",
            "shared-secret"
        ),]))
        .is_none()
    );
    assert!(
        resolve_redis_state_url_from_lookup(make_lookup(&[
            ("VM2API_REDIS_STATE_URL", ""),
            ("REDIS_STATE_URL", "   "),
            ("VM2API_REDIS_STATE_HOST", ""),
            ("REDIS_STATE_HOST", "  "),
            ("REDIS_STATE_PORT", "6380"),
            ("REDIS_STATE_PASSWORD", "shared-secret"),
            ("REDIS_STATE_DB", "1"),
            ("REDIS_STATE_ENABLE_TLS", "true"),
        ]))
        .is_none()
    );

    // Panel session store mode (`VM2API_SESSION_STORE=file|redis`, default `redis`).
    assert_eq!(
        resolve_panel_session_store_mode_from_lookup(make_lookup(&[])),
        PanelSessionStoreMode::Redis
    );
    assert_eq!(
        resolve_panel_session_store_mode_from_lookup(make_lookup(&[(
            "VM2API_SESSION_STORE",
            "redis"
        )])),
        PanelSessionStoreMode::Redis
    );
    assert_eq!(
        resolve_panel_session_store_mode_from_lookup(make_lookup(&[(
            "VM2API_SESSION_STORE",
            "unknown"
        )])),
        PanelSessionStoreMode::Redis
    );
    assert_eq!(
        resolve_panel_session_store_mode_from_lookup(make_lookup(&[(
            "VM2API_SESSION_STORE",
            " FILE "
        )])),
        PanelSessionStoreMode::File
    );

    // Configured env-admin metadata (`getPanelAdmin` parity without retaining password).
    assert_eq!(
        resolve_panel_admin_from_lookup(make_lookup(&[])),
        PanelAdminConfig {
            username: "admin".to_string(),
            password_configured: false,
        }
    );
    assert_eq!(
        resolve_panel_admin_from_lookup(make_lookup(&[
            ("KIN_ADMIN_USER", "legacy_adm"),
            ("KIN_ADMIN_PASSWORD", "secret"),
        ])),
        PanelAdminConfig {
            username: "legacy_adm".to_string(),
            password_configured: true,
        }
    );
    assert_eq!(
        resolve_panel_admin_from_lookup(make_lookup(&[
            ("VM2API_ADMIN_USER", "primary_adm"),
            ("KIN_ADMIN_USER", "legacy_adm"),
            ("VM2API_ADMIN_PASSWORD", ""),
        ])),
        PanelAdminConfig {
            username: "primary_adm".to_string(),
            password_configured: false,
        }
    );

    // Driver resolution: PostgreSQL 18 is the sole default backend; sqlite fails closed clearly.
    assert_eq!(
        resolve_db_driver_from_lookup(make_lookup(&[])).unwrap(),
        DbBackend::Postgres
    );
    assert_eq!(
        resolve_db_driver_from_lookup(make_lookup(&[("VM2API_DB_DRIVER", "postgres")])).unwrap(),
        DbBackend::Postgres
    );
    assert_eq!(
        resolve_db_driver_from_lookup(make_lookup(&[("DB_DRIVER", "pg")])).unwrap(),
        DbBackend::Postgres
    );
    let sqlite_err =
        resolve_db_driver_from_lookup(make_lookup(&[("VM2API_DB_DRIVER", "sqlite")])).unwrap_err();
    assert!(
        sqlite_err.to_string().contains("v2.0.0") && sqlite_err.to_string().contains("SQLite"),
        "expected explicit SQLite removal error mentioning v2.0.0, got: {sqlite_err}"
    );
    let sqlite3_err =
        resolve_db_driver_from_lookup(make_lookup(&[("DB_DRIVER", "sqlite3")])).unwrap_err();
    assert!(sqlite3_err.to_string().contains("v2.0.0"));
    assert!(
        resolve_db_driver_from_lookup(make_lookup(&[("VM2API_DB_DRIVER", "mysql")])).is_err(),
        "unsupported driver must fail closed"
    );
    assert_eq!(DbBackend::default(), DbBackend::Postgres);
    assert_eq!(StoreConfig::default().db_driver, DbBackend::Postgres);
    assert!(
        serde_json::from_str::<DbBackend>("\"sqlite\"").is_err(),
        "serde must reject removed sqlite backend variant"
    );
    assert!(
        StoreDatabase::open(&StoreConfig::default()).is_err(),
        "StoreDatabase::open without database_url must fail with explicit config error"
    );
}

#[test]
fn pg_pool_options_configure_timeouts_keepalive_and_app_name() {
    let opts = PgPoolOptions::from_store_config(&StoreConfig {
        pg_pool_max: 48,
        pg_connect_timeout_ms: 8_000,
        ..StoreConfig::default()
    });
    assert_eq!(opts.max_size, 48);
    assert_eq!(opts.connect_timeout, Duration::from_secs(8));
    assert!(opts.keepalives);
    assert_eq!(opts.keepalives_idle, Duration::from_secs(30));
    assert_eq!(opts.application_name, "vm2api-gateway");

    let pool = build_pg_pool_with_options("postgresql://vm2api:pass@127.0.0.1:5432/vm2api", &opts)
        .expect("pool builder succeeds without connecting immediately");
    assert_eq!(pool.status().max_size, 48);
}

#[tokio::test]
async fn circuit_breaker_fail_open_remote_invalidation_and_health_stats() {
    let Some(pg) = TestPg::open("hardening").await else {
        return;
    };
    let tmp = TempDir::new("hardening-unit");

    let raw_key = "sk-ant-hardening-test-key";
    let secret = "test-hardening-secret";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, quota, quota_used)
                 VALUES ('k_hard', 'hard', 'sk-masked', $1, 'active', 2, 100.0, 0.0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }

    // Point to an unreachable Redis port so connect fails and leaves Redis configured + disconnected.
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            redis_url: Some("redis://127.0.0.1:1".to_string()),
            connect_timeout: Duration::from_millis(150),
            command_timeout: Duration::from_millis(150),
            circuit_failure_threshold: 2,
            circuit_cooldowns_ms: vec![1_000, 2_000],
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    assert!(cache.is_redis_configured());
    assert!(!cache.has_redis());

    // Trip circuit breaker and ensure hot-path auth + concurrency still fail-open cleanly.
    cache.record_l2_error();
    assert!(cache.is_redis_circuit_open());
    assert!(cache.redis_connection().is_none());

    let auth = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            hash_secret: Some(secret.to_string()),
            ..AuthStoreConfig::default()
        },
    );

    let rec = auth
        .authenticate_api_key(raw_key)
        .await
        .unwrap()
        .expect("auth succeeds fail-open");
    assert_eq!(rec.id.as_str(), "k_hard");
    assert_eq!(cache.l1_len(), 1);

    // Remote Node invalidation immediately evicts Rust L1 cache and auth snapshot.
    let remote_payload = serde_json::json!({
        "origin": "node-control-1",
        "prefixes": ["apikey:"],
        "keys": [format!("apikey:auth:v2:{key_hash}")],
        "epochs": {"apikey:": 5},
    })
    .to_string();
    assert!(cache.apply_remote_invalidation(&remote_payload) >= 1);
    assert_eq!(cache.l1_len(), 0);

    // Concurrency slots fall back cleanly to local DashMap when Redis circuit is open.
    let p1 = auth.acquire_concurrency("k_hard", 1).await.unwrap();
    assert!(auth.acquire_concurrency("k_hard", 1).await.is_err());
    drop(p1);
    let _p2 = auth.acquire_concurrency("k_hard", 1).await.unwrap();

    // Billing flusher with shutdown + drain_billing_with_timeout persists cleanly.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let flusher =
        auth.spawn_billing_flusher_with_shutdown(Duration::from_millis(500), 64, shutdown_rx);
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("k_hard"),
        requests: 2,
        tokens_in: 100,
        tokens_out: 50,
        cost_usd: 0.25,
        now_ms: 1_700_000_000_000,
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(auth.pending_billing_count() >= 1);

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), flusher).await;
    let drained = auth
        .drain_billing_with_timeout(Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(drained, 1);
    assert_eq!(auth.pending_billing_count(), 0);

    // GatewayStore::open + health_stats end-to-end check.
    let store = GatewayStore::open(&StoreConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.clone(),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        pg_pool_max: 4,
        routing_file: tmp.path.join("routing.json"),
        ..StoreConfig::default()
    })
    .await
    .unwrap();
    store.logs.mark_inflight(
        "req-live-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-live-1"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            started_at_ms: 1_700_000_000_000,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    let stats = store.health_stats();
    assert_eq!(stats.db_driver, DbBackend::Postgres);
    assert_eq!(stats.log_inflight, 1);
    assert!(!stats.redis_configured);
    assert!(!stats.redis_state_configured);
    assert!(!stats.redis_state_separate);
    store.logs.clear_inflight("req-live-1");
    assert_eq!(store.health_stats().log_inflight, 0);
    let drain = store.logs.drain(Duration::from_secs(3)).await.unwrap();
    assert!(!drain.timed_out);
    store.close_background_watchers();
    drop(store);
    pg.cleanup().await;
}

/// Optional live PG18 + Redis 8 end-to-end hardening test.
/// Activated when both `TEST_PG_URL` and `TEST_REDIS_URL` are exported in the environment.
#[tokio::test]
async fn live_pg18_and_redis8_hardening_integration() {
    let (Some(pg_url), Some(redis_url)) = (test_pg_url(), test_redis_url()) else {
        return;
    };
    let live_pg = TestPg::open("livehard").await.unwrap();

    let prefix = format!("vm2api_it_{}:", std::process::id());
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(redis_url.clone()),
            command_timeout: Duration::from_secs(2),
            connect_timeout: Duration::from_secs(3),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    assert!(cache.has_redis(), "must connect to live Redis 8");

    let pool = build_pg_pool_with_options(&pg_url, &PgPoolOptions::default()).unwrap();
    let db = StoreDatabase::Postgres(pool.clone());

    // 1. PG LISTEN vm2api_cache_invalidate invalidates Rust L1 in <200ms.
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let pg_listener =
        spawn_pg_notify_listener(pg_url.clone(), Arc::clone(&cache), shutdown_rx.clone());
    let redis_sub = spawn_redis_invalidation_subscriber(
        redis_url.clone(),
        Arc::clone(&cache),
        shutdown_rx.clone(),
    );
    let supervisor = spawn_redis_reconnect_supervisor(Arc::clone(&cache), shutdown_rx);

    tokio::time::sleep(Duration::from_millis(250)).await;
    cache.set_l1_raw(
        "apikey:auth:pgnotify",
        "{\"cached\":true}".to_string(),
        Duration::from_secs(60),
    );
    assert!(cache.get_l1_raw("apikey:auth:pgnotify").is_some());

    let client = pool.get().await.unwrap();
    let notify_payload = serde_json::json!({
        "origin": "node-peer-live",
        "prefixes": ["apikey:"],
        "keys": ["apikey:auth:pgnotify"],
        "epochs": {"apikey:": 2},
    })
    .to_string();
    client
        .execute(
            "SELECT pg_notify($1, $2)",
            &[&PG_NOTIFY_CHANNEL, &notify_payload],
        )
        .await
        .unwrap();

    let mut cleared = false;
    for _ in 0..40 {
        if cache.get_l1_raw("apikey:auth:pgnotify").is_none() {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(cleared, "PG LISTEN must invalidate Rust L1 within 1s");

    // 2. Redis Pub/Sub `{prefix}invalidation` invalidates Rust L1 in <200ms.
    cache.set_l1_raw(
        "risk:policy:test",
        "{\"ok\":true}".to_string(),
        Duration::from_secs(60),
    );
    let mut rconn = cache.redis_connection().unwrap();
    let pub_payload = serde_json::json!({
        "origin": "node-peer-redis",
        "prefixes": ["risk:"],
        "keys": ["risk:policy:test"],
        "epochs": {"risk:": 3},
    })
    .to_string();
    let _: i64 = redis::cmd("PUBLISH")
        .arg(cache.invalidation_channel())
        .arg(&pub_payload)
        .query_async(&mut rconn)
        .await
        .unwrap();
    let mut pub_cleared = false;
    for _ in 0..40 {
        if cache.get_l1_raw("risk:policy:test").is_none() {
            pub_cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        pub_cleared,
        "Redis Pub/Sub must invalidate Rust L1 within 1s"
    );

    // 3. `live:inflight` ZSET + `live:req:*` + `live:sess:conc:*` + `live:recent` lifecycle & zero residual.
    let sink = GatewayLogSink::new_with_cache(
        db.clone(),
        Some(Arc::clone(&cache)),
        LogSinkConfig {
            auto_spawn_worker: false,
            ..LogSinkConfig::default()
        },
    );
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    sink.mark_inflight(
        "req-live-redis-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-live-redis-1"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-phase4-1")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("routing"),
            ..Default::default()
        },
    );
    sink.flush_live_inflight().await;
    let zcard_active: i64 = redis::cmd("ZCARD")
        .arg(cache.redis_key("live:inflight"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(zcard_active, 1);
    let req_exists: i64 = redis::cmd("EXISTS")
        .arg(cache.redis_key("live:req:req-live-redis-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(req_exists, 1);
    let sess_conc_key = cache.redis_key("live:sess:conc:sess-phase4-1");
    let sess_conc: i64 = redis::cmd("GET")
        .arg(&sess_conc_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(sess_conc, 1, "mark_inflight must INCR live:sess:conc:*");
    let sess_ttl: i64 = redis::cmd("TTL")
        .arg(&sess_conc_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert!(
        (1..=3_600).contains(&sess_ttl),
        "live:sess:conc:* TTL must be bounded to 3600s (LIVE_SESS_CONC_TTL_SEC), got {sess_ttl}"
    );

    // Repeated phase update for the same request_id must NOT double-INCR session concurrency.
    sink.mark_inflight(
        "req-live-redis-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-live-redis-1"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-phase4-1")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    sink.flush_live_inflight().await;
    let sess_conc_after_phase: i64 = redis::cmd("GET")
        .arg(&sess_conc_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        sess_conc_after_phase, 1,
        "repeated mark_inflight phase update must not double-INCR session concurrency"
    );

    sink.clear_inflight("req-live-redis-1");
    let drain_stats = sink.drain(Duration::from_secs(3)).await.unwrap();
    assert!(!drain_stats.timed_out);
    let zcard_after: i64 = redis::cmd("ZCARD")
        .arg(cache.redis_key("live:inflight"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        zcard_after, 0,
        "live:inflight must have 0 residual after drain"
    );
    let req_exists_after: i64 = redis::cmd("EXISTS")
        .arg(cache.redis_key("live:req:req-live-redis-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(req_exists_after, 0);
    let sess_exists_after: i64 = redis::cmd("EXISTS")
        .arg(&sess_conc_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        sess_exists_after, 0,
        "zeroed live:sess:conc:* must be deleted on clear_inflight"
    );

    // 3b. `live:recent` + `live:recent:req:*` bridge (normal order + same-batch RecentOnly coalescing).
    let recent_sink = GatewayLogSink::new_with_cache(
        live_pg.db(),
        Some(Arc::clone(&cache)),
        LogSinkConfig {
            auto_spawn_worker: false,
            ..LogSinkConfig::default()
        },
    );
    let now_iso_str = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    recent_sink.mark_inflight(
        "req-recent-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-recent-1"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-recent-1")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    recent_sink.flush_live_inflight().await;
    recent_sink.enqueue_usage(UsageLogRow {
        id: "req-recent-1".to_string(),
        request_id: "req-recent-1".to_string(),
        created_at: now_iso_str.clone(),
        user_id: Some("user-recent-1".to_string()),
        ip_address: Some("198.51.100.7".to_string()),
        model: Some("claude-sonnet-4-6".to_string()),
        status: Some(200),
        duration_ms: Some(321),
        first_token_ms: Some(42),
        session_id: Some("sess-recent-1".to_string()),
        input_tokens: 120,
        output_tokens: 45,
        jev_state: Some("x".repeat(5_000)),
        advisor_usage: Some("{\"secret\":1}".to_string()),
        image_usage: Some("{\"img\":1}".to_string()),
        ..Default::default()
    });
    recent_sink.clear_inflight("req-recent-1");
    // Same-batch start + enqueue_usage + clear_inflight collapses into RecentOnly without inflight/session churn.
    recent_sink.mark_inflight(
        "req-recent-fast",
        &InflightMeta {
            request_id: CompactString::const_new("req-recent-fast"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-fast-1")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("routing"),
            ..Default::default()
        },
    );
    recent_sink.enqueue_usage(UsageLogRow {
        id: "req-recent-fast".to_string(),
        request_id: "req-recent-fast".to_string(),
        created_at: now_iso_str,
        model: Some("claude-sonnet-4-6".to_string()),
        status: Some(200),
        duration_ms: Some(12),
        session_id: Some("sess-fast-1".to_string()),
        ..Default::default()
    });
    recent_sink.clear_inflight("req-recent-fast");
    recent_sink.flush_live_inflight().await;

    let recent_score: Option<f64> = redis::cmd("ZSCORE")
        .arg(cache.redis_key("live:recent"))
        .arg("req-recent-1")
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert!(
        recent_score.is_some(),
        "live:recent must record req-recent-1"
    );
    let recent_raw: String = redis::cmd("GET")
        .arg(cache.redis_key("live:recent:req:req-recent-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    let recent_pttl: i64 = redis::cmd("PTTL")
        .arg(cache.redis_key("live:recent:req:req-recent-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert!(
        (1..=15_000).contains(&recent_pttl),
        "live:recent:req:* PTTL must be <= 15000ms, got {recent_pttl}"
    );
    let recent_val: serde_json::Value = serde_json::from_str(&recent_raw).unwrap();
    assert_eq!(recent_val["in_flight"], serde_json::json!(false));
    assert_eq!(recent_val["status"], serde_json::json!(200));
    assert_eq!(recent_val["user_id"], serde_json::json!("user-recent-1"));
    assert_eq!(
        recent_val["owner_user_id"],
        serde_json::json!("user-recent-1")
    );
    assert_eq!(
        recent_val["session_key"],
        serde_json::json!("sess-recent-1")
    );
    assert_eq!(recent_val["ttft_ms"], serde_json::json!(42));
    assert_eq!(recent_val["ip_address"], serde_json::json!("198.51.100.7"));
    assert_eq!(recent_val["ip"], serde_json::json!("198.51.100.7"));
    assert_eq!(recent_val["client_ip"], serde_json::json!("198.51.100.7"));
    assert!(recent_val.get("advisor_usage").is_none());
    assert!(recent_val.get("image_usage").is_none());
    assert!(
        recent_val["jev_state"]
            .as_str()
            .is_some_and(|s| s.len() < 4_200 && s.contains("truncated")),
        "oversized jev_state must be truncated in live:recent payload"
    );
    let recent_sess_exists: i64 = redis::cmd("EXISTS")
        .arg(cache.redis_key("live:sess:conc:sess-recent-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(recent_sess_exists, 0);
    let fast_score: Option<f64> = redis::cmd("ZSCORE")
        .arg(cache.redis_key("live:recent"))
        .arg("req-recent-fast")
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert!(
        fast_score.is_some(),
        "same-batch RecentOnly must write live:recent"
    );
    let fast_sess_exists: i64 = redis::cmd("EXISTS")
        .arg(cache.redis_key("live:sess:conc:sess-fast-1"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(fast_sess_exists, 0);

    // Non-persisted terminal error path via `LogSink::record_live_recent` writes Redis live:recent
    // through the single authoritative writer without enqueueing a DB `usage_logs` row.
    recent_sink.record_live_recent(
        &UsageLogRow {
            id: "req-recent-err".to_string(),
            request_id: "req-recent-err".to_string(),
            user_id: Some("user-err-1".to_string()),
            ip_address: Some("203.0.113.77".to_string()),
            inbound_device_id: Some("dev-err-1".to_string()),
            status: Some(400),
            final_state: Some("refusal".to_string()),
            error_code: Some("refusal_guard".to_string()),
            ..Default::default()
        },
        now_ms,
    );
    // Idempotent/un-marked clear_inflight right after record_live_recent must preserve RecentOnly.
    recent_sink.clear_inflight("req-recent-err");
    recent_sink.flush_live_inflight().await;
    let err_recent_raw: String = redis::cmd("GET")
        .arg(cache.redis_key("live:recent:req:req-recent-err"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    let err_recent_val: serde_json::Value = serde_json::from_str(&err_recent_raw).unwrap();
    assert_eq!(err_recent_val["in_flight"], serde_json::json!(false));
    assert_eq!(err_recent_val["status"], serde_json::json!(400));
    assert_eq!(
        err_recent_val["owner_user_id"],
        serde_json::json!("user-err-1")
    );
    assert_eq!(
        err_recent_val["ip_address"],
        serde_json::json!("203.0.113.77")
    );
    assert_eq!(err_recent_val["ip"], serde_json::json!("203.0.113.77"));
    assert_eq!(
        err_recent_val["client_ip"],
        serde_json::json!("203.0.113.77")
    );
    assert_eq!(
        err_recent_val["inbound_device_id"],
        serde_json::json!("dev-err-1")
    );
    assert_eq!(err_recent_val["final_state"], serde_json::json!("refusal"));

    // Duplicate clear_inflight after clear -> enqueue_usage on a flushed session keeps live:recent
    // AND clears live:sess:conc:* with zero residual.
    recent_sink.mark_inflight(
        "req-recent-dup-clear",
        &InflightMeta {
            request_id: CompactString::const_new("req-recent-dup-clear"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-dup-clear")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    recent_sink.flush_live_inflight().await;
    recent_sink.clear_inflight("req-recent-dup-clear");
    recent_sink.enqueue_usage(UsageLogRow {
        id: "req-recent-dup-clear".to_string(),
        request_id: "req-recent-dup-clear".to_string(),
        user_id: Some("user-dup-1".to_string()),
        session_id: Some("sess-dup-clear".to_string()),
        status: Some(200),
        final_state: Some("completed".to_string()),
        ..Default::default()
    });
    recent_sink.clear_inflight("req-recent-dup-clear");
    recent_sink.flush_live_inflight().await;
    let dup_recent_raw: Option<String> = redis::cmd("GET")
        .arg(cache.redis_key("live:recent:req:req-recent-dup-clear"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert!(
        dup_recent_raw.is_some(),
        "duplicate clear_inflight must not erase queued live:recent entry in Redis"
    );
    let dup_sess_exists: i64 = redis::cmd("EXISTS")
        .arg(cache.redis_key("live:sess:conc:sess-dup-clear"))
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(dup_sess_exists, 0);

    // 3c. Session concurrency INCR/DECR balance when `session_id` transitions None -> Some
    //     on an already-flushed request (both unflushed and flushed second phase).
    let shared_sess_key = cache.redis_key("live:sess:conc:sess-shared-bal");
    recent_sink.mark_inflight(
        "req-bal-holder",
        &InflightMeta {
            request_id: CompactString::const_new("req-bal-holder"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-shared-bal")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    recent_sink.mark_inflight(
        "req-bal-unflushed",
        &InflightMeta {
            request_id: CompactString::const_new("req-bal-unflushed"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: None,
            started_at_ms: now_ms,
            phase: CompactString::const_new("routing"),
            ..Default::default()
        },
    );
    recent_sink.mark_inflight(
        "req-bal-flushed",
        &InflightMeta {
            request_id: CompactString::const_new("req-bal-flushed"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: None,
            started_at_ms: now_ms,
            phase: CompactString::const_new("routing"),
            ..Default::default()
        },
    );
    recent_sink.flush_live_inflight().await;
    // Update req-bal-unflushed with session_id WITHOUT flushing before clear_inflight: must NOT DECR holder's count!
    recent_sink.mark_inflight(
        "req-bal-unflushed",
        &InflightMeta {
            request_id: CompactString::const_new("req-bal-unflushed"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-shared-bal")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    recent_sink.clear_inflight("req-bal-unflushed");
    recent_sink.flush_live_inflight().await;
    let bal_after_unflushed: i64 = redis::cmd("GET")
        .arg(&shared_sess_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        bal_after_unflushed, 1,
        "clearing request whose session_id was never INCR'd must not decrement sibling request"
    );

    // Update req-bal-flushed with session_id AND flush: must INCR to 2, then DECR cleanly back to 1 on clear.
    recent_sink.mark_inflight(
        "req-bal-flushed",
        &InflightMeta {
            request_id: CompactString::const_new("req-bal-flushed"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-shared-bal")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    recent_sink.flush_live_inflight().await;
    let bal_after_late_inc: i64 = redis::cmd("GET")
        .arg(&shared_sess_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(bal_after_late_inc, 2);
    recent_sink.clear_inflight("req-bal-flushed");
    recent_sink.flush_live_inflight().await;
    let bal_after_late_dec: i64 = redis::cmd("GET")
        .arg(&shared_sess_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(bal_after_late_dec, 1);
    recent_sink.clear_inflight("req-bal-holder");
    recent_sink.flush_live_inflight().await;
    let bal_final_exists: i64 = redis::cmd("EXISTS")
        .arg(&shared_sess_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(bal_final_exists, 0);
    recent_sink.drain(Duration::from_secs(3)).await.unwrap();
    let err_db_count: i64 = {
        let c = live_pg.pool.get().await.unwrap();
        c.query_one(
            "SELECT COUNT(*) FROM usage_logs WHERE request_id = 'req-recent-err'",
            &[],
        )
        .await
        .unwrap()
        .get(0)
    };
    assert_eq!(
        err_db_count, 0,
        "record_live_recent must bridge Redis without inserting into usage_logs"
    );

    // 4. Lua SCRIPT FLUSH + NOSCRIPT auto-reload on concurrency slots.
    let _: String = redis::cmd("SCRIPT")
        .arg("FLUSH")
        .query_async(&mut rconn)
        .await
        .unwrap();
    let auth = GatewayAuthStore::new(db, Arc::clone(&cache), AuthStoreConfig::default());
    let permit = auth.acquire_concurrency("k_noscript", 1).await.unwrap();
    assert!(auth.acquire_concurrency("k_noscript", 1).await.is_err());
    drop(permit);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let _permit2 = auth.acquire_concurrency("k_noscript", 1).await.unwrap();

    // 5. `billing:keyusage:*` must strip legacy 86400s TTL via PERSIST (TTL == -1 under volatile-lru).
    {
        let c = live_pg.pool.get().await.unwrap();
        c.execute(
            "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('k_persist', 'p', 'kp', 'hp', 'active')",
            &[],
        )
        .await
        .unwrap();
    }
    let delta_key = cache.redis_key("billing:keyusage:delta:k_persist");
    let dirty_key = cache.redis_key("billing:keyusage:dirty");
    let _: i64 = redis::cmd("HSET")
        .arg(&delta_key)
        .arg("requests")
        .arg("1")
        .query_async(&mut rconn)
        .await
        .unwrap();
    let _: i64 = redis::cmd("EXPIRE")
        .arg(&delta_key)
        .arg(86_400)
        .query_async(&mut rconn)
        .await
        .unwrap();
    let _: i64 = redis::cmd("SADD")
        .arg(&dirty_key)
        .arg("k_persist")
        .query_async(&mut rconn)
        .await
        .unwrap();
    let _: i64 = redis::cmd("EXPIRE")
        .arg(&dirty_key)
        .arg(86_400)
        .query_async(&mut rconn)
        .await
        .unwrap();
    let persist_auth = GatewayAuthStore::new(
        live_pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            write_behind_enabled: true,
            ..Default::default()
        },
    );
    persist_auth
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("k_persist"),
            requests: 2,
            cost_usd: 0.5,
            now_ms,
            ..Default::default()
        })
        .await
        .unwrap();
    let delta_ttl: i64 = redis::cmd("TTL")
        .arg(&delta_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    let dirty_ttl: i64 = redis::cmd("TTL")
        .arg(&dirty_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        delta_ttl, -1,
        "billing:keyusage:delta:* must have no TTL (PERSIST) under volatile-lru"
    );
    assert_eq!(
        dirty_ttl, -1,
        "billing:keyusage:dirty must have no TTL (PERSIST) under volatile-lru"
    );
    let flush_rep = persist_auth.flush_pending_billing(50).await.unwrap();
    assert_eq!(flush_rep.flushed, 1);
    assert_eq!(flush_rep.failed, 0);

    let _ = shutdown_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), pg_listener).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), redis_sub).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), supervisor).await;
    live_pg.cleanup().await;
}

/// Live dual-Redis isolation (`REDIS_STATE_URL` vs `REDIS_URL`) + single-Redis fallback parity test.
/// Activated when `TEST_PG_URL`, `TEST_REDIS_URL`, and `TEST_REDIS_STATE_URL` are exported.
#[tokio::test]
async fn live_dual_redis_isolation_and_single_redis_fallback_integration() {
    let (Some(pg), Some(cache_url), Some(state_url)) = (
        TestPg::open("dualredis").await,
        test_redis_url(),
        test_redis_state_url(),
    ) else {
        return;
    };

    let secret = "dual-redis-hmac-secret";
    let raw_key = "sk-vm-dual-redis-key-001";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, quota, quota_used)
                 VALUES ('k_dual', 'dual', 'sk-dual-redacted', $1, 'active', 2, 100.0, 0.0)",
                &[&key_hash],
            )
            .await
            .unwrap();
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let now_iso = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    // Part A: Single-Redis fallback parity when `redis_state_url` is unset, empty, or identical.
    for (label, state_opt) in [
        ("unset", None),
        ("empty", Some("  ".to_string())),
        ("same", Some(cache_url.clone())),
    ] {
        let fb_prefix = format!("vm2api_fb_{label}_{}:", std::process::id());
        let fb_cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: fb_prefix,
                redis_url: Some(cache_url.clone()),
                redis_state_url: state_opt,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        assert!(
            !fb_cache.has_separate_state_redis(),
            "mode={label} must reuse primary cache Redis with zero extra connections"
        );
        assert!(fb_cache.has_redis());
        assert!(fb_cache.has_state_redis());

        let fb_auth = GatewayAuthStore::new(
            pg.db(),
            Arc::clone(&fb_cache),
            AuthStoreConfig {
                hash_secret: Some(secret.to_string()),
                write_behind_enabled: true,
                ..Default::default()
            },
        );
        let permit = fb_auth.acquire_concurrency("k_dual", 2).await.unwrap();
        let mut c = fb_cache.redis_connection().unwrap();
        let slot_on_primary: i64 = redis::cmd("EXISTS")
            .arg(fb_cache.redis_key("conc:slot:key:k_dual"))
            .query_async(&mut c)
            .await
            .unwrap();
        assert_eq!(
            slot_on_primary, 1,
            "mode={label}: conc:slot:* must land on primary Redis"
        );
        drop(permit);
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    // Part B: Dual-Redis isolation with distinct `redis-cache` and `redis-state`.
    let prefix = format!("vm2api_dual_{}_{}:", std::process::id(), now_ms % 100_000);
    let tmp = TempDir::new("dual-redis-store");
    let store = GatewayStore::open(&StoreConfig {
        project_root: tmp.path.clone(),
        data_dir: tmp.path.clone(),
        db_driver: DbBackend::Postgres,
        database_url: Some(pg.url.clone()),
        redis_url: Some(cache_url.clone()),
        redis_state_url: Some(state_url.clone()),
        redis_key_prefix: prefix.clone(),
        pg_pool_max: 4,
        routing_file: tmp.path.join("routing.json"),
        ..StoreConfig::default()
    })
    .await
    .unwrap();
    let hs = store.health_stats();
    assert!(hs.redis_configured && hs.redis_connected);
    assert!(hs.redis_state_configured && hs.redis_state_connected && hs.redis_state_separate);

    let cache = Arc::clone(&store.cache);
    let mut cache_conn = cache.redis_connection().unwrap();
    let mut state_conn = cache.state_redis_connection().unwrap();

    // Helper: check key existence in `(cache_exists, state_exists)`.
    async fn exists_pair(
        cc: &mut redis::aio::ConnectionManager,
        sc: &mut redis::aio::ConnectionManager,
        key: &str,
    ) -> (i64, i64) {
        let in_cache: i64 = redis::cmd("EXISTS").arg(key).query_async(cc).await.unwrap();
        let in_state: i64 = redis::cmd("EXISTS").arg(key).query_async(sc).await.unwrap();
        (in_cache, in_state)
    }

    let auth = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            hash_secret: Some(secret.to_string()),
            write_behind_enabled: true,
            ..Default::default()
        },
    );

    // 1. `epoch:*` and `apikey:auth:*` -> ONLY `redis-cache`.
    cache
        .invalidate_prefixes_async(&["apikey:".to_string()], Some("dual_test"))
        .await;
    let epoch_key = cache.epoch_redis_key("apikey:");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &epoch_key).await,
        (1, 0),
        "epoch:* must live strictly in redis-cache"
    );

    let rec = auth
        .authenticate_api_key(raw_key)
        .await
        .unwrap()
        .expect("authenticate k_dual");
    assert_eq!(rec.id.as_str(), "k_dual");
    let auth_rkey = cache
        .resolve_redis_key(
            &format!("apikey:auth:v2:{key_hash}"),
            &["apikey:", "apikey:auth:"],
        )
        .await;
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &auth_rkey).await,
        (1, 0),
        "apikey:auth:* must live strictly in redis-cache"
    );

    // 2. `billing:keyusage:*` (`dirty`, `delta:*`) -> ONLY `redis-state` (TTL == -1).
    auth.record_billing_delta(BillingDelta {
        api_key_id: CompactString::const_new("k_dual"),
        requests: 3,
        tokens_in: 300,
        tokens_out: 120,
        cost_usd: 0.75,
        now_ms,
        ..Default::default()
    })
    .await
    .unwrap();
    let dirty_key = cache.redis_key("billing:keyusage:dirty");
    let delta_key = cache.redis_key("billing:keyusage:delta:k_dual");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &dirty_key).await,
        (0, 1),
        "billing:keyusage:dirty must live strictly in redis-state"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &delta_key).await,
        (0, 1),
        "billing:keyusage:delta:* must live strictly in redis-state"
    );
    let state_delta_ttl: i64 = redis::cmd("TTL")
        .arg(&delta_key)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    assert_eq!(
        state_delta_ttl, -1,
        "billing delta on redis-state must stay PERSISTed"
    );

    // Reclaim/flush round-trip reads from `redis-state` and persists to PG18.
    let rep = auth.flush_pending_billing(50).await.unwrap();
    assert_eq!(rep.flushed, 1);
    assert_eq!(rep.failed, 0);
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &delta_key).await,
        (0, 0)
    );
    let flushed_cost: f64 = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one("SELECT quota_used FROM api_keys WHERE id = 'k_dual'", &[])
        .await
        .unwrap()
        .get(0);
    assert!((flushed_cost - 0.75).abs() < 1e-6);

    // 3. `conc:slot:*` and `conc:active:scopes` -> ONLY `redis-state`.
    let permit = auth.acquire_concurrency("k_dual", 2).await.unwrap();
    let slot_key = cache.redis_key("conc:slot:key:k_dual");
    let active_scopes_key = cache.redis_key("conc:active:scopes");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &slot_key).await,
        (0, 1),
        "conc:slot:* must live strictly in redis-state"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &active_scopes_key).await,
        (0, 1),
        "conc:active:scopes must live strictly in redis-state"
    );
    drop(permit);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &slot_key).await,
        (0, 0),
        "conc:slot:* must be released from redis-state on drop"
    );

    // 4. `live:inflight` / `live:req:*` / `live:recent` / `live:recent:req:*` -> ONLY `redis-cache`;
    //    `live:sess:conc:*` -> ONLY `redis-state`.
    let sink = GatewayLogSink::new_with_cache(
        pg.db(),
        Some(Arc::clone(&cache)),
        LogSinkConfig {
            auto_spawn_worker: false,
            ..LogSinkConfig::default()
        },
    );
    sink.mark_inflight(
        "req-dual-live-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-dual-live-1"),
            protocol: CompactString::const_new("anthropic"),
            model: CompactString::const_new("claude-sonnet-4-6"),
            session_id: Some(CompactString::const_new("sess-dual-1")),
            started_at_ms: now_ms,
            phase: CompactString::const_new("streaming"),
            ..Default::default()
        },
    );
    sink.flush_live_inflight().await;

    let inflight_key = cache.redis_key("live:inflight");
    let live_req_key = cache.redis_key("live:req:req-dual-live-1");
    let sess_conc_key = cache.redis_key("live:sess:conc:sess-dual-1");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &inflight_key).await,
        (1, 0),
        "live:inflight must live strictly in redis-cache"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &live_req_key).await,
        (1, 0),
        "live:req:* must live strictly in redis-cache"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &sess_conc_key).await,
        (0, 1),
        "live:sess:conc:* must live strictly in redis-state"
    );
    let sess_val: i64 = redis::cmd("GET")
        .arg(&sess_conc_key)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    assert_eq!(sess_val, 1);

    // Complete request -> removes inflight from cache, writes live:recent ONLY to cache,
    // decrements/deletes live:sess:conc:* ONLY from state.
    sink.enqueue_usage(UsageLogRow {
        id: "req-dual-live-1".to_string(),
        request_id: "req-dual-live-1".to_string(),
        created_at: now_iso,
        model: Some("claude-sonnet-4-6".to_string()),
        status: Some(200),
        session_id: Some("sess-dual-1".to_string()),
        ..Default::default()
    });
    sink.clear_inflight("req-dual-live-1");
    sink.flush_live_inflight().await;

    let recent_key = cache.redis_key("live:recent");
    let recent_req_key = cache.redis_key("live:recent:req:req-dual-live-1");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &live_req_key).await,
        (0, 0)
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &sess_conc_key).await,
        (0, 0),
        "live:sess:conc:* must be deleted from redis-state after clear_inflight"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &recent_key).await,
        (1, 0),
        "live:recent must live strictly in redis-cache"
    );
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &recent_req_key).await,
        (1, 0),
        "live:recent:req:* must live strictly in redis-cache"
    );

    // 5. Partial outage isolation: open `state` circuit while `cache` stays healthy ->
    //    `live:inflight` finishes on cache immediately, and `live:sess:conc:*` drains on state recovery!
    sink.mark_inflight(
        "req-dual-partial-1",
        &InflightMeta {
            request_id: CompactString::const_new("req-dual-partial-1"),
            session_id: Some(CompactString::const_new("sess-dual-partial")),
            started_at_ms: now_ms,
            ..Default::default()
        },
    );
    sink.flush_live_inflight().await;
    let partial_sess_key = cache.redis_key("live:sess:conc:sess-dual-partial");
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &partial_sess_key).await,
        (0, 1)
    );
    // Trip only state circuit breaker (default threshold = 3).
    for _ in 0..3 {
        cache.record_state_l2_error();
    }
    assert!(cache.is_state_redis_circuit_open());
    assert!(!cache.is_redis_circuit_open());
    sink.clear_inflight("req-dual-partial-1");
    sink.flush_live_inflight().await;
    assert_eq!(
        exists_pair(
            &mut cache_conn,
            &mut state_conn,
            &cache.redis_key("live:req:req-dual-partial-1")
        )
        .await,
        (0, 0),
        "cache Redis must stay operational while state circuit is open"
    );
    // Recover state circuit -> next flush cleans up the deferred session counter!
    cache.record_state_l2_success();
    sink.flush_live_inflight().await;
    assert_eq!(
        exists_pair(&mut cache_conn, &mut state_conn, &partial_sess_key).await,
        (0, 0),
        "recovered state Redis must drain deferred live:sess:conc:* decrement"
    );

    // 6. Pub/Sub `invalidation` runs on `redis-cache` (NOT `redis-state`).
    let (sub_tx, sub_rx) = tokio::sync::watch::channel(false);
    let sub_handle =
        spawn_redis_invalidation_subscriber(cache_url.clone(), Arc::clone(&cache), sub_rx);
    tokio::time::sleep(Duration::from_millis(200)).await;
    cache.set_l1_raw(
        "apikey:auth:pubsub_dual",
        "{\"v\":1}".to_string(),
        Duration::from_secs(60),
    );
    let pub_msg = serde_json::json!({
        "origin": "node-dual-peer",
        "prefixes": ["apikey:"],
        "keys": ["apikey:auth:pubsub_dual"],
    })
    .to_string();
    // Publishing to `redis-state` must NOT trigger cache subscriber.
    let _: i64 = redis::cmd("PUBLISH")
        .arg(cache.invalidation_channel())
        .arg(&pub_msg)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        cache.get_l1_raw("apikey:auth:pubsub_dual").is_some(),
        "invalidation published to redis-state must not affect redis-cache subscriber"
    );
    // Publishing to `redis-cache` MUST clear L1.
    let _: i64 = redis::cmd("PUBLISH")
        .arg(cache.invalidation_channel())
        .arg(&pub_msg)
        .query_async(&mut cache_conn)
        .await
        .unwrap();
    let mut cleared = false;
    for _ in 0..40 {
        if cache.get_l1_raw("apikey:auth:pubsub_dual").is_none() {
            cleared = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        cleared,
        "invalidation published to redis-cache must clear L1"
    );

    let _ = sub_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), sub_handle).await;
    sink.drain(Duration::from_secs(3)).await.unwrap();
    store.logs.drain(Duration::from_secs(3)).await.unwrap();
    store.close_background_watchers();
    drop(store);
    pg.cleanup().await;
}

#[tokio::test]
async fn live_panel_session_dual_redis_pg_fallback_and_f01_fail_closed_integration() {
    let (Some(pg), Some(cache_url), Some(state_url)) = (
        TestPg::open("panel_sess").await,
        test_redis_url(),
        test_redis_state_url(),
    ) else {
        return;
    };

    let tmp = TempDir::new("panel-sess");
    let sessions_file = tmp.path.join("panel-sessions.json");
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let exp_future = now_ms + 3_600_000;
    let prefix = format!("vm2api_ps_{}_{}:", std::process::id(), now_ms % 100_000);

    // Seed active DB users (initially omit `panel_sessions` table to verify 42P01 rolling tolerance).
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO users (id, email, username, role, status) VALUES
                    ('u_adm', 'adm@test', 'alice', 'admin', 'active'),
                    ('u_sup', 'sup@test', 'stella', 'super', 'active'),
                    ('u_usr', 'usr@test', 'bob', 'user', 'active'),
                    ('u_dis', 'dis@test', 'disabled_user', 'user', 'disabled'),
                    ('u_del', 'del@test', 'deleted_user', 'user', 'active'),
                    ('u_rec', 'rec@test', 'recreated_user', 'user', 'active');
                 UPDATE users SET deleted_at = '2026-01-01T00:00:00Z' WHERE id = 'u_del';",
            )
            .await
            .unwrap();
    }

    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix.clone(),
            redis_url: Some(cache_url.clone()),
            redis_state_url: Some(state_url.clone()),
            circuit_failure_threshold: 1,
            circuit_cooldowns_ms: vec![30_000],
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    assert!(cache.has_separate_state_redis());
    let mut cache_conn = cache.raw_redis_connection().expect("cache conn");
    let mut state_conn = cache.raw_state_redis_connection().expect("state conn");

    let env_admin = PanelAdminConfig {
        username: "env_admin".to_string(),
        password_configured: true,
    };
    let auth_redis = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            master_api_key: Some(String::new()),
            panel_sessions_file: Some(sessions_file.clone()),
            panel_session_store_mode: Some(PanelSessionStoreMode::Redis),
            panel_admin: Some(env_admin.clone()),
            ..AuthStoreConfig::default()
        },
    );
    let auth_file = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            master_api_key: Some(String::new()),
            panel_sessions_file: Some(sessions_file.clone()),
            panel_session_store_mode: Some(PanelSessionStoreMode::File),
            panel_admin: Some(env_admin),
            ..AuthStoreConfig::default()
        },
    );

    let tok_redis_admin = "kin-panel-redis-alice-001";
    let tok_redis_user = "kin-panel-redis-bob-002";
    let tok_cache_only = "kin-panel-cache-poison-003";
    let tok_pg_only = "kin-panel-pg-stella-004";
    let tok_pg_expired = "kin-panel-pg-expired-005";
    let tok_legacy_hash = "kin-panel-legacy-hash-006";
    let tok_legacy_plain = "kin-panel-legacy-plain-007";
    let tok_deleted = "kin-panel-deleted-008";
    let tok_disabled = "kin-panel-disabled-009";
    let tok_recreated_uid = "kin-panel-recreated-uid-010";
    let tok_recreated_buyer = "kin-panel-recreated-buyer-011";
    let tok_env_ok = "kin-panel-env-admin-ok-012";
    let tok_env_bound = "kin-panel-env-admin-bound-013";

    let mut state_keys_to_clean = Vec::new();
    let mut cache_keys_to_clean = Vec::new();
    let state_sess_key =
        |tok: &str| format!("{prefix}session:panel:{}", sha256_hex(tok.as_bytes()));

    // 1. Legacy dual-read works even before migration 028 (`panel_sessions` missing -> 42P01).
    fs::write(
        &sessions_file,
        serde_json::to_string(&serde_json::json!({
            sha256_hex(tok_legacy_hash.as_bytes()): { "user": "alice", "role": "admin", "user_id": "u_adm", "exp": exp_future },
            tok_legacy_plain: { "user": "bob", "role": "user", "user_id": "u_usr", "exp": exp_future },
            sha256_hex(tok_pg_expired.as_bytes()): { "user": "alice", "role": "admin", "user_id": "u_adm", "exp": exp_future },
        }))
        .unwrap(),
    )
    .unwrap();
    let leg_adm = auth_redis
        .authenticate_api_key(tok_legacy_hash)
        .await
        .unwrap()
        .expect("hashed legacy panel token must authenticate across 42P01");
    assert_eq!(leg_adm.id.as_str(), "__panel:alice__");
    assert_eq!(leg_adm.role.as_str(), "master");
    let leg_usr = auth_redis
        .authenticate_api_key(tok_legacy_plain)
        .await
        .unwrap()
        .expect("plaintext legacy kin-panel-* key must authenticate");
    assert_eq!(leg_usr.id.as_str(), "__panel:bob__");
    assert_eq!(leg_usr.role.as_str(), "panel_user");

    // Apply migration 028 DDL (`panel_sessions`).
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE IF NOT EXISTS panel_sessions (
                    token_hash TEXT PRIMARY KEY,
                    username TEXT NOT NULL,
                    role TEXT NOT NULL,
                    user_id TEXT,
                    buyer_json TEXT,
                    expires_at TIMESTAMPTZ NOT NULL,
                    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
                );",
            )
            .await
            .unwrap();
    }

    // 2. `redis` mode reads strictly from `redis-state` (Node `security.mjs` JSON format).
    let k_adm = state_sess_key(tok_redis_admin);
    let k_usr = state_sess_key(tok_redis_user);
    let k_poison = state_sess_key(tok_cache_only);
    state_keys_to_clean.push(k_adm.clone());
    state_keys_to_clean.push(k_usr.clone());
    cache_keys_to_clean.push(k_poison.clone());
    let _: () = redis::cmd("SET")
        .arg(&k_adm)
        .arg(serde_json::json!({ "user": "alice", "role": "admin", "user_id": "u_adm", "exp": exp_future }).to_string())
        .arg("PX")
        .arg(600_000)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    let _: () = redis::cmd("SET")
        .arg(&k_usr)
        .arg(serde_json::json!({ "user": "Bob", "role": "user", "user_id": "u_usr", "exp": exp_future }).to_string())
        .arg("PX")
        .arg(600_000)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    // Plant a token ONLY in `redis-cache` -> MUST NOT authenticate in dual-Redis mode!
    let _: () = redis::cmd("SET")
        .arg(&k_poison)
        .arg(serde_json::json!({ "user": "alice", "role": "admin", "user_id": "u_adm", "exp": exp_future }).to_string())
        .arg("PX")
        .arg(600_000)
        .query_async(&mut cache_conn)
        .await
        .unwrap();

    let r_adm = auth_redis
        .authenticate_api_key(tok_redis_admin)
        .await
        .unwrap()
        .expect("redis-state admin session must authenticate");
    assert_eq!(r_adm.role.as_str(), "master");
    assert_eq!(r_adm.id.as_str(), "__panel:alice__");
    // Case-insensitive username lookup (`Bob` -> `bob` in `users`).
    let r_usr = auth_redis
        .authenticate_api_key(tok_redis_user)
        .await
        .unwrap()
        .expect("case-insensitive username match must authenticate");
    assert_eq!(r_usr.role.as_str(), "panel_user");
    assert!(
        auth_redis
            .authenticate_api_key(tok_cache_only)
            .await
            .unwrap()
            .is_none(),
        "token stored only in redis-cache must be rejected when redis-state is separate"
    );

    // 3. `VM2API_SESSION_STORE=file` rollback ignores `redis-state` and PG `panel_sessions`.
    assert!(
        auth_file
            .authenticate_api_key(tok_redis_admin)
            .await
            .unwrap()
            .is_none(),
        "file rollback mode must ignore redis-state sessions"
    );
    assert!(
        auth_file
            .authenticate_api_key(tok_legacy_hash)
            .await
            .unwrap()
            .is_some(),
        "file rollback mode must authenticate legacy file session"
    );

    // 4. Instant revocation on `DEL` (no stale L1 session cache).
    let _: i64 = redis::cmd("DEL")
        .arg(&k_adm)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    assert!(
        auth_redis
            .authenticate_api_key(tok_redis_admin)
            .await
            .unwrap()
            .is_none(),
        "revoked redis-state session must be rejected immediately"
    );

    // 5. Redis-state circuit-open / down -> PG `panel_sessions` durable fallback (plus expired guard).
    {
        let client = pg.pool.get().await.unwrap();
        let h_pg = sha256_hex(tok_pg_only.as_bytes());
        let h_exp = sha256_hex(tok_pg_expired.as_bytes());
        client
            .execute(
                "INSERT INTO panel_sessions (token_hash, username, role, user_id, buyer_json, expires_at)
                 VALUES ($1, 'stella', 'super', 'u_sup', NULL, NOW() + interval '1 hour')",
                &[&h_pg],
            )
            .await
            .unwrap();
        client
            .execute(
                "INSERT INTO panel_sessions (token_hash, username, role, user_id, buyer_json, expires_at)
                 VALUES ($1, 'alice', 'admin', 'u_adm', NULL, NOW() - interval '1 minute')",
                &[&h_exp],
            )
            .await
            .unwrap();
    }
    cache.record_state_l2_error();
    assert!(cache.is_state_redis_circuit_open());
    let pg_rec = auth_redis
        .authenticate_api_key(tok_pg_only)
        .await
        .unwrap()
        .expect("PG panel_sessions fallback must authenticate while redis-state circuit is open");
    assert_eq!(pg_rec.id.as_str(), "__panel:stella__");
    assert_eq!(pg_rec.role.as_str(), "master");
    // Even while `redis-state` is open, `file` mode must ignore PG `panel_sessions`.
    assert!(
        auth_file
            .authenticate_api_key(tok_pg_only)
            .await
            .unwrap()
            .is_none()
    );
    // Expired PG row must be rejected immediately without resurrecting from legacy file!
    assert!(
        auth_redis
            .authenticate_api_key(tok_pg_expired)
            .await
            .unwrap()
            .is_none(),
        "expired PG panel_sessions row must not fall through to legacy panel-sessions.json"
    );
    cache.record_state_l2_success();

    // 6. Legacy file revocation (atomic rewrite removing hash) takes effect immediately.
    fs::write(&sessions_file, "{}").unwrap();
    assert!(
        auth_redis
            .authenticate_api_key(tok_legacy_hash)
            .await
            .unwrap()
            .is_none(),
        "removed legacy file entry must not resurrect from cached snapshot"
    );

    // 7. F01 fail-closed checks: deleted user, disabled user, recreated user (`user_id` & `buyer.id`),
    //    role demotion (`admin` -> `user`), live env-admin allowed vs bound env-admin rejected,
    //    and disabled DB user shadowing env-admin rejected.
    let f01_entries = [
        (
            tok_deleted,
            serde_json::json!({ "user": "deleted_user", "role": "user", "user_id": "u_del", "exp": exp_future }),
        ),
        (
            tok_disabled,
            serde_json::json!({ "user": "disabled_user", "role": "user", "user_id": "u_dis", "exp": exp_future }),
        ),
        (
            tok_recreated_uid,
            serde_json::json!({ "user": "recreated_user", "role": "user", "user_id": "u_rec_old", "exp": exp_future }),
        ),
        (
            tok_recreated_buyer,
            serde_json::json!({ "user": "recreated_user", "role": "user", "buyer": { "id": "u_rec_old" }, "exp": exp_future }),
        ),
        (
            tok_env_ok,
            serde_json::json!({ "user": "env_admin", "role": "admin", "exp": exp_future }),
        ),
        (
            tok_env_bound,
            serde_json::json!({ "user": "env_admin", "role": "admin", "user_id": "u_deleted_adm", "exp": exp_future }),
        ),
    ];
    for (tok, body) in &f01_entries {
        let k = state_sess_key(tok);
        state_keys_to_clean.push(k.clone());
        let _: () = redis::cmd("SET")
            .arg(&k)
            .arg(body.to_string())
            .arg("PX")
            .arg(600_000)
            .query_async(&mut state_conn)
            .await
            .unwrap();
    }
    for tok in [
        tok_deleted,
        tok_disabled,
        tok_recreated_uid,
        tok_recreated_buyer,
        tok_env_bound,
    ] {
        assert!(
            auth_redis
                .authenticate_api_key(tok)
                .await
                .unwrap()
                .is_none(),
            "F01 must reject token {tok} fail-closed"
        );
    }
    let env_ok = auth_redis
        .authenticate_api_key(tok_env_ok)
        .await
        .unwrap()
        .expect("live configured env-admin session without bound id must authenticate");
    assert_eq!(env_ok.role.as_str(), "master");

    // Disabled DB row with same username as env-admin must shadow and reject env-admin fallback.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute(
                "INSERT INTO users (id, email, username, role, status) VALUES ('u_env_dis', 'env@test', 'env_admin', 'admin', 'disabled')",
                &[],
            )
            .await
            .unwrap();
    }
    assert!(
        auth_redis
            .authenticate_api_key(tok_env_ok)
            .await
            .unwrap()
            .is_none(),
        "disabled DB user must block env-admin fallback"
    );

    // Authoritative DB role demotion (`alice`: `admin` -> `user`) takes effect immediately.
    let _: () = redis::cmd("SET")
        .arg(&k_adm)
        .arg(serde_json::json!({ "user": "alice", "role": "admin", "user_id": "u_adm", "exp": exp_future }).to_string())
        .arg("PX")
        .arg(600_000)
        .query_async(&mut state_conn)
        .await
        .unwrap();
    {
        let client = pg.pool.get().await.unwrap();
        client
            .execute("UPDATE users SET role = 'user' WHERE id = 'u_adm'", &[])
            .await
            .unwrap();
    }
    let demoted_rec = auth_redis
        .authenticate_api_key(tok_redis_admin)
        .await
        .unwrap()
        .expect("active demoted user must still authenticate with lowered role");
    assert_eq!(demoted_rec.role.as_str(), "panel_user");

    // Clean Redis test keys + isolated PG schema.
    if !state_keys_to_clean.is_empty() {
        let _: i64 = redis::cmd("DEL")
            .arg(&state_keys_to_clean)
            .query_async(&mut state_conn)
            .await
            .unwrap();
    }
    if !cache_keys_to_clean.is_empty() {
        let _: i64 = redis::cmd("DEL")
            .arg(&cache_keys_to_clean)
            .query_async(&mut cache_conn)
            .await
            .unwrap();
    }
    pg.cleanup().await;
}

#[tokio::test]
async fn api_endpoint_multi_subkey_model_aliases_and_key_cooldown() {
    let Some(pg) = TestPg::open("ep_subkey").await else {
        return;
    };
    let dir = TempDir::new("ep-multi-subkey");
    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute(
            r#"
            INSERT INTO api_endpoints (id, name, disabled, base_url, headers_json, priority, protocol, body_policy, prefix, disable_cooling)
            VALUES ('ep1', 'Multi Key EP', 0, 'https://api.example.com', '{"x-custom":"1"}', 10, 'anthropic', 'caller', 'p1', 0);

            INSERT INTO api_endpoint_keys (id, endpoint_id, api_key, proxy_url, disabled, cooldown_until, created_at)
            VALUES
                ('k_disabled', 'ep1', 'sk-disabled', NULL, 1, NULL, '2026-12-01T00:00:00Z'),
                ('k_cooled', 'ep1', 'sk-first-cooled', 'http://127.0.0.1:8081', 0, '2099-01-01T00:00:00Z', '2026-12-02T00:00:00Z'),
                ('k_ready', 'ep1', 'sk-second-ready', 'http://127.0.0.1:8082', 0, NULL, '2026-12-03T00:00:00Z');

            INSERT INTO api_endpoint_models (id, endpoint_id, sort, upstream_name, alias)
            VALUES
                ('m1', 'ep1', 1, 'claude-sonnet-4-6-primary', 'claude-sonnet-4-6'),
                ('m2', 'ep1', 2, 'claude-sonnet-4-6-backup', 'claude-sonnet-4-6');
            "#,
        )
        .await
        .unwrap();

    let view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.path.clone(),
            routing_file: dir.path.join("routing.json"),
            mtime_fallback_interval: Duration::from_secs(60),
            enable_watcher: false,
        },
        Some(pg.db()),
        None,
    )
    .unwrap();

    let count = view.refresh_api_endpoints_from_db().await.unwrap();
    assert_eq!(count, 1);

    let ep = view.get_api_endpoint("ep1").expect("ep1 loaded");
    assert_eq!(ep.prefix.as_deref(), Some("p1"));
    assert!(!ep.disable_cooling);
    assert_eq!(
        ep.api_key_entries.len(),
        2,
        "must load ALL enabled sub-keys without single-key truncation"
    );
    assert_eq!(ep.api_key_entries[0].id.as_str(), "k_cooled");
    assert!(ep.api_key_entries[0].cooldown_until_ms.is_some());
    assert_eq!(ep.api_key_entries[1].id.as_str(), "k_ready");
    assert_eq!(ep.api_key_entries[1].cooldown_until_ms, None);
    // Legacy single-key fallback skips cooled key k_cooled and picks ready k_ready.
    assert_eq!(ep.api_key, "sk-second-ready");
    assert_eq!(ep.proxy_url.as_deref(), Some("http://127.0.0.1:8082"));
    // model_aliases keeps all upstream targets in sort order while model_map keeps first compat entry.
    assert_eq!(
        ep.model_aliases.get("claude-sonnet-4-6"),
        Some(&vec![
            "claude-sonnet-4-6-primary".to_owned(),
            "claude-sonnet-4-6-backup".to_owned()
        ])
    );
    assert_eq!(
        ep.model_map.get("claude-sonnet-4-6").map(String::as_str),
        Some("claude-sonnet-4-6-primary")
    );

    // Persisting cooldown on k_ready updates both DB and in-memory RuntimeViewStore immediately.
    let future_ms = 4_102_444_800_000u64; // 2100-01-01T00:00:00Z
    assert!(
        view.set_api_endpoint_key_cooldown("k_ready", Some(future_ms))
            .await
            .unwrap()
    );
    let ep_after = view.get_api_endpoint("ep1").unwrap();
    assert_eq!(
        ep_after.api_key_entries[1].cooldown_until_ms,
        Some(future_ms)
    );
    let db_cd: Option<String> = client
        .query_one(
            "SELECT cooldown_until FROM api_endpoint_keys WHERE id = 'k_ready'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(db_cd.is_some(), "cooldown_until must be persisted to DB");
    drop(client);
    drop(view);
    pg.cleanup().await;
}

#[tokio::test]
async fn vm_runtime_model_denials_states_and_gemini_env_fields() {
    let dir = TempDir::new("vm-denials-gemini");
    let vms_dir = dir.path.join("vms");
    fs::create_dir_all(&vms_dir).unwrap();
    fs::write(
        vms_dir.join("vm-claude.json"),
        r#"{
            "id": "vm-claude",
            "status": "active",
            "schedulable": true,
            "allowed_models": ["claude-sonnet-4-6"],
            "claude": { "account_uuid": "acc-c1", "account_tier": "max" }
        }"#,
    )
    .unwrap();
    fs::write(
        vms_dir.join("gem-1.json"),
        r#"{
            "id": "gem-1",
            "node_type": "gemini_env",
            "platform": "gemini",
            "status": "active",
            "schedulable": true,
            "quota_group": "gemini-argon-wtu",
            "model_group": "gemini-2.5-pro",
            "bypass_model_group_quota": true,
            "gemini": { "account_id": "gem-acc-1" }
        }"#,
    )
    .unwrap();

    let offline_view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.path.clone(),
            routing_file: dir.path.join("routing.json"),
            mtime_fallback_interval: Duration::from_secs(60),
            enable_watcher: false,
        },
        None,
        None,
    )
    .unwrap();
    let envs = offline_view.list_gemini_envs();
    assert_eq!(envs.len(), 1);
    assert_eq!(envs[0].node_key.as_str(), "gemini_env:gem-1");
    assert_eq!(envs[0].quota_group.as_deref(), Some("gemini-argon-wtu"));
    assert_eq!(envs[0].model_group.as_deref(), Some("gemini-2.5-pro"));
    assert!(envs[0].bypass_model_group_quota);

    let Some(pg) = TestPg::open("vm_denials").await else {
        return;
    };
    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute(
            r#"
            CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                vm_id TEXT,
                platform TEXT NOT NULL DEFAULT 'claude',
                status TEXT NOT NULL DEFAULT 'active',
                schedulable INTEGER NOT NULL DEFAULT 1,
                extra TEXT NOT NULL DEFAULT '{}',
                deleted_at TEXT
            );
            CREATE TABLE account_runtime (
                account_id TEXT PRIMARY KEY,
                vm_id TEXT NOT NULL,
                model_states_json TEXT
            );
            INSERT INTO accounts (id, vm_id, platform, status, schedulable, extra)
            VALUES (
                'acc-c1',
                'vm-claude',
                'claude',
                'active',
                1,
                '{"unified":{"model_denied_until":{"claude-opus-4-6":4102444800000,"claude-haiku-4-5":1000}}}'
            );
            INSERT INTO account_runtime (account_id, vm_id, model_states_json)
            VALUES (
                'acc-c1',
                'vm-claude',
                '{"claude-sonnet-4-6":{"status":"cooling","cooldown_until":4102444800000,"reason":"model_429"}}'
            );
            "#,
        )
        .await
        .unwrap();

    let view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.path.clone(),
            routing_file: dir.path.join("routing.json"),
            mtime_fallback_interval: Duration::from_secs(60),
            enable_watcher: false,
        },
        Some(pg.db()),
        None,
    )
    .unwrap();

    let overlaid = view.refresh_vm_runtime_states_from_db().await.unwrap();
    assert_eq!(overlaid, 1);

    let vm = view.get_vm("vm-claude").expect("vm-claude present");
    assert_eq!(
        vm.model_denied_until.get("claude-opus-4-6").copied(),
        Some(4_102_444_800_000)
    );
    let sonnet_state = vm.model_states.get("claude-sonnet-4-6").unwrap();
    assert_eq!(sonnet_state.status.as_str(), "cooling");
    assert_eq!(sonnet_state.cooldown_until_ms, Some(4_102_444_800_000));
    assert_eq!(sonnet_state.reason.as_deref(), Some("model_429"));
    assert!(vm.is_model_denied_or_cooling("claude-opus-4-6", 2_000));
    assert!(vm.is_model_denied_or_cooling("claude-sonnet-4-6", 2_000));
    assert!(!vm.is_model_denied_or_cooling("claude-haiku-4-5", 2_000));
    assert_eq!(
        vm.allowed_models,
        vec![CompactString::const_new("claude-sonnet-4-6")]
    );

    // Disk file refresh preserves DB overlay.
    fs::write(
        vms_dir.join("vm-claude.json"),
        r#"{"id":"vm-claude","status":"active","schedulable":true,"claude":{"account_uuid":"acc-c1"}}"#,
    )
    .unwrap();
    view.refresh_files_now();
    let vm_reloaded = view.get_vm("vm-claude").unwrap();
    assert_eq!(
        vm_reloaded
            .model_denied_until
            .get("claude-opus-4-6")
            .copied(),
        Some(4_102_444_800_000)
    );
    assert!(vm_reloaded.model_states.contains_key("claude-sonnet-4-6"));
    drop(client);
    drop(view);
    pg.cleanup().await;
}

#[tokio::test]
async fn daily_session_creations_persist_drain_load_and_prune() {
    let Some(pg) = TestPg::open("daily_sess").await else {
        return;
    };
    let store = SchedulerPersistenceStore::new(pg.db());
    let row_old = scheduler_proto::DailySessionCreationDto {
        platform: CompactString::const_new("anthropic"),
        account_key: CompactString::const_new("acc-1"),
        day_key: CompactString::const_new("2026-12-01"),
        session_id: CompactString::const_new("sess-old"),
        vm_id: CompactString::const_new("vm1"),
        created_at_ms: 1_000,
    };
    let row_recent = scheduler_proto::DailySessionCreationDto {
        platform: CompactString::const_new("anthropic"),
        account_key: CompactString::const_new("acc-1"),
        day_key: CompactString::const_new("2026-12-08"),
        session_id: CompactString::const_new("sess-recent"),
        vm_id: CompactString::const_new("vm1"),
        created_at_ms: 50_000,
    };

    // Duplicate PK in same DrainResponse must dedup cleanly and persist idempotently.
    let batch = scheduler_proto::DrainResponse {
        ok: true,
        daily_session_creations: vec![row_old.clone(), row_recent.clone(), row_recent.clone()],
        ..Default::default()
    };
    // Both transactions settle three inputs. Deduplication and ON CONFLICT
    // DO NOTHING must not be counted as physical inserts.
    for expected in [(2, 0, 1), (0, 0, 3)] {
        let result = store.persist_drain_outcome(&batch).await.unwrap();
        assert_eq!((result.written, result.rejected, result.no_op), expected);
    }

    let all = store.load_daily_session_creations(0).await.unwrap();
    assert_eq!(all, vec![row_old, row_recent.clone()]);

    let filtered = store.load_daily_session_creations(10_000).await.unwrap();
    assert_eq!(filtered, vec![row_recent.clone()]);

    let pruned = store.prune_daily_session_creations(10_000).await.unwrap();
    assert_eq!(pruned, 1);
    assert_eq!(
        store.load_daily_session_creations(0).await.unwrap(),
        vec![row_recent]
    );
    drop(store);
    pg.cleanup().await;
}

#[tokio::test]
async fn credential_health_states_persist_drain_and_load_roundtrip() {
    let Some(pg) = TestPg::open("cred_health").await else {
        return;
    };
    let store = SchedulerPersistenceStore::new(pg.db());
    let dto_ban = scheduler_proto::PersistedCredentialHealthDto {
        codex_grant: Default::default(),
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: scheduler_proto::NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        channel: CompactString::const_new("claude_node"),
        axis: CompactString::const_new("credential"),
        scope_kind: CompactString::const_new("account"),
        scope_id: CompactString::default(),
        code: CompactString::const_new("ban_suspected"),
        source: CompactString::const_new("inference"),
        observed_at_ms: 10_000,
        until_ms: 310_000,
        confirm_deadline_ms: 2_110_000,
        history_json: r#"[{"source":"inference","code":"ban_suspected","observed_at_ms":10000}]"#
            .to_owned(),
        updated_at_ms: 10_000,
    };
    let dto_cap_expired = scheduler_proto::PersistedCredentialHealthDto {
        codex_grant: Default::default(),
        node_key: CompactString::const_new("claude_vm:vm1"),
        node_type: scheduler_proto::NodeType::ClaudeVm,
        node_id: CompactString::const_new("vm1"),
        channel: CompactString::const_new("claude_node"),
        axis: CompactString::const_new("capacity"),
        scope_kind: CompactString::const_new("model"),
        scope_id: CompactString::const_new("claude-sonnet"),
        code: CompactString::const_new("rate_limited"),
        source: CompactString::const_new("inference"),
        observed_at_ms: 1_000,
        until_ms: 70_000,
        confirm_deadline_ms: 0,
        history_json: "[]".to_owned(),
        updated_at_ms: 1_000,
    };
    let batch = scheduler_proto::DrainResponse {
        ok: true,
        credential_health_upserts: vec![dto_ban.clone(), dto_cap_expired.clone()],
        ..Default::default()
    };
    assert_eq!(store.persist_drain_batch(&batch).await.unwrap(), 2);

    // At now=80_000, expired capacity is filtered while long-lived ban_suspected remains.
    let loaded = store.load_credential_health_states(80_000).await.unwrap();
    assert_eq!(loaded, vec![dto_ban.clone()]);

    // Delete via DrainResponse removes row cleanly.
    let del_batch = scheduler_proto::DrainResponse {
        ok: true,
        credential_health_deletes: vec![scheduler_proto::CredentialHealthDeleteKeyDto {
            codex_grant: Default::default(),
            node_key: CompactString::const_new("claude_vm:vm1"),
            node_type: scheduler_proto::NodeType::ClaudeVm,
            node_id: CompactString::const_new("vm1"),
            axis: CompactString::const_new("credential"),
            scope_kind: CompactString::const_new("account"),
            scope_id: CompactString::default(),
        }],
        ..Default::default()
    };
    assert_eq!(store.persist_drain_batch(&del_batch).await.unwrap(), 1);
    let after_del = store.load_credential_health_states(80_000).await.unwrap();
    assert!(after_del.is_empty());

    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute(
            "ALTER TABLE scheduler_credential_health_states RENAME TO health_awaiting_migration",
        )
        .await
        .unwrap();
    assert!(
        store.persist_drain_batch(&batch).await.is_err(),
        "must not ACK undurable health upserts"
    );
    assert!(
        store.persist_drain_batch(&del_batch).await.is_err(),
        "must not ACK undurable health deletes"
    );
    client
        .batch_execute(
            "ALTER TABLE health_awaiting_migration RENAME TO scheduler_credential_health_states",
        )
        .await
        .unwrap();
    drop(client);
    assert_eq!(store.persist_drain_batch(&batch).await.unwrap(), 2);
    assert_eq!(
        store.load_credential_health_states(80_000).await.unwrap(),
        vec![dto_ban]
    );

    drop(store);
    pg.cleanup().await;
}

#[tokio::test]
async fn f05_post_commit_lease_gen_ack_and_crash_recovery_integration() {
    let (Some(pg), Some(redis_url)) = (TestPg::open("f05ack").await, test_redis_url()) else {
        return;
    };
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES
                 ('k_f05_rust', 'f05', 'kf05', 'hf05', 'active'),
                 ('k_f05_race', 'f05r', 'kf05r', 'hf05r', 'active'),
                 ('k_f05_dbfail', 'f05f', 'kf05f', 'hf05f', 'active');",
            )
            .await
            .unwrap();
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    let prefix = format!("vm2api_f05_{}_{}:", std::process::id(), now_ms % 100_000);
    let cache = Arc::new(
        GatewayCache::connect(GatewayCacheConfig {
            key_prefix: prefix,
            redis_url: Some(redis_url.clone()),
            ..GatewayCacheConfig::default()
        })
        .await,
    );
    assert!(cache.has_state_redis());
    let mut rconn = cache.state_redis_connection().unwrap();

    let auth_a = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            write_behind_enabled: true,
            inflight_lease_ms: 250,
            ..Default::default()
        },
    );
    let auth_b = GatewayAuthStore::new(
        pg.db(),
        Arc::clone(&cache),
        AuthStoreConfig {
            write_behind_enabled: true,
            inflight_lease_ms: 5_000,
            ..Default::default()
        },
    );

    // 1. Worker A claims delta WITHOUT ACKing -> inflight persists with TTL == -1 until PG commit or lease expiry.
    auth_a
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("k_f05_rust"),
            requests: 2,
            tokens_in: 400,
            cost_usd: 1.75,
            now_ms,
            ..Default::default()
        })
        .await
        .unwrap();
    let claim_a = auth_a.claim_dirty_billing_entries(50).await;
    assert_eq!(claim_a.entries.len(), 1);
    assert_eq!(claim_a.redis_claims.len(), 1);
    let inflight_key = cache.redis_key("billing:keyusage:inflight:k_f05_rust");
    let inflight_ttl: i64 = redis::cmd("TTL")
        .arg(&inflight_key)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        inflight_ttl, -1,
        "claimed inflight hash must stay persisted with TTL=-1 before PG commit"
    );

    // Active lease prevents duplicate claim by peer worker B.
    let early_b = auth_b.claim_dirty_billing_entries(50).await;
    assert!(early_b.entries.is_empty());

    // Simulate worker A crash: wait past 250ms lease -> worker B reclaims and commits to PG18 cleanly.
    tokio::time::sleep(Duration::from_millis(320)).await;
    let flush_b = auth_b.flush_pending_billing(50).await.unwrap();
    assert_eq!(flush_b.flushed, 1);
    assert!(flush_b.reclaimed >= 1);
    let row = pg
        .pool
        .get()
        .await
        .unwrap()
        .query_one(
            "SELECT requests::bigint, tokens_in::bigint, quota_used::double precision FROM api_keys WHERE id = 'k_f05_rust'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, i64>(0), 2);
    assert_eq!(row.get::<_, i64>(1), 400);
    assert!((row.get::<_, f64>(2) - 1.75).abs() < 1e-6);

    // 2. Stale lease_gen ACK/reclaim from slow worker A must NOT touch worker B's active lease.
    auth_a
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("k_f05_race"),
            requests: 1,
            cost_usd: 0.5,
            now_ms: now_ms + 1_000,
            ..Default::default()
        })
        .await
        .unwrap();
    let old_claim = auth_a.claim_dirty_billing_entries(50).await;
    assert_eq!(old_claim.redis_claims.len(), 1);
    tokio::time::sleep(Duration::from_millis(320)).await;
    let new_claim = auth_b.claim_dirty_billing_entries(50).await;
    assert_eq!(new_claim.redis_claims.len(), 1);
    assert_ne!(old_claim.redis_claims[0].1, new_claim.redis_claims[0].1);

    assert_eq!(
        auth_a
            .ack_claimed_billing_entries(&old_claim.redis_claims)
            .await,
        0,
        "stale lease_gen ACK must return 0 without deleting newer worker's inflight"
    );
    assert_eq!(
        auth_a
            .reclaim_claimed_billing_entries(&old_claim.redis_claims)
            .await,
        0,
        "stale lease_gen reclaim must return 0 without rolling back newer worker's inflight"
    );
    let race_inflight = cache.redis_key("billing:keyusage:inflight:k_f05_race");
    let cur_gen: Option<String> = redis::cmd("HGET")
        .arg(&race_inflight)
        .arg("_lease_gen")
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        cur_gen.as_deref(),
        Some(new_claim.redis_claims[0].1.as_str())
    );
    assert_eq!(
        auth_b
            .ack_claimed_billing_entries(&new_claim.redis_claims)
            .await,
        1
    );

    // 3. PG failure reclaims claimed Redis delta back into Redis delta + dirty without local double-count.
    auth_b
        .record_billing_delta(BillingDelta {
            api_key_id: CompactString::const_new("k_f05_dbfail"),
            requests: 3,
            cost_usd: 2.25,
            now_ms: now_ms + 2_000,
            ..Default::default()
        })
        .await
        .unwrap();
    {
        let client = pg.pool.get().await.unwrap();
        client.batch_execute("DROP TABLE api_keys").await.unwrap();
    }
    assert!(auth_b.flush_pending_billing(50).await.is_err());
    let delta_fail = cache.redis_key("billing:keyusage:delta:k_f05_dbfail");
    let exists_delta: i64 = redis::cmd("EXISTS")
        .arg(&delta_fail)
        .query_async(&mut rconn)
        .await
        .unwrap();
    assert_eq!(
        exists_delta, 1,
        "PG failure must reclaim Redis delta back to delta hash"
    );
    assert_eq!(
        auth_b.pending_local_dirty_count(),
        0,
        "Redis-backed reclaim must NOT duplicate into local_dirty_queue"
    );
    // Clean up test key in shared Redis
    let pop_clean = auth_b.claim_dirty_billing_entries(50).await;
    let _ = auth_b
        .ack_claimed_billing_entries(&pop_clean.redis_claims)
        .await;

    pg.cleanup().await;
}

#[tokio::test]
async fn load_topology_snapshot_from_pg_hydrates_pools_members_nodes_and_virtual_pools() {
    use scheduler_proto::{MainPoolKind, NodeType, Provider, ProviderScope};
    use std::collections::BTreeMap;

    let Some(pg) = TestPg::open("topo_db").await else {
        return;
    };

    struct TestFleet {
        vms: Vec<Arc<VmRuntimeRecord>>,
        endpoints: Vec<Arc<ApiEndpointRecord>>,
        routing: serde_json::Value,
    }

    impl FleetSnapshotStore for TestFleet {
        fn routing(&self) -> Arc<RoutingSnapshot> {
            Arc::new(RoutingSnapshot {
                version: 1,
                loaded_at_ms: 0,
                raw: self.routing.clone(),
            })
        }
        fn get_vm(&self, vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
            self.vms.iter().find(|v| v.vm_id.as_str() == vm_id).cloned()
        }
        fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
            self.vms.clone()
        }
        fn get_api_endpoint(&self, id: &str) -> Option<Arc<ApiEndpointRecord>> {
            self.endpoints.iter().find(|e| e.id.as_str() == id).cloned()
        }
        fn list_api_endpoints(&self) -> Vec<Arc<ApiEndpointRecord>> {
            self.endpoints.clone()
        }
        fn read_token_cached(&self, _path: &std::path::Path) -> Result<Arc<str>, StoreError> {
            Err(StoreError::Config("unused".to_string()))
        }
    }

    let fleet = TestFleet {
        vms: vec![Arc::new(VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-topo-1"),
            node_key: CompactString::const_new("claude_vm:vm-topo-1"),
            status: CompactString::const_new("running"),
            dataplane: CompactString::const_new("crag"),
            proxy_id: Some(CompactString::const_new("proxy-1")),
            proxy_ready: true,
            schedulable: true,
            plan_tier: Some(CompactString::const_new("max")),
            allowed_models: vec![CompactString::const_new("claude-opus-4-6")],
            ..Default::default()
        })],
        endpoints: vec![Arc::new(ApiEndpointRecord {
            id: CompactString::const_new("ep-topo-1"),
            node_key: CompactString::const_new("api_endpoint:ep-topo-1"),
            protocol: CompactString::const_new("anthropic"),
            enabled: true,
            model_map: BTreeMap::from([(
                "claude-sonnet-4-6".to_string(),
                "claude-sonnet-4-6".to_string(),
            )]),
            ..Default::default()
        })],
        routing: serde_json::json!({
            "pool": {
                "strategy": "cache_first",
                "unbound_idle_first_window_seconds": 180
            },
            "codex": { "pool": { "strategy": "fill" } },
            "gemini": { "pool": { "strategy": null } }
        }),
    };

    let store = SchedulerPersistenceStore::new(pg.db());
    // 1. Missing scheduler_pools table (42P01) gracefully returns Ok(None).
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute("DROP TABLE IF EXISTS scheduler_pools CASCADE;")
            .await
            .unwrap();
    }
    assert!(
        store
            .load_topology_snapshot(&fleet)
            .await
            .expect("missing table must return Ok(None)")
            .is_none()
    );

    // 2. Seed PG18 scheduler_pools, scheduler_pool_members, and proxies -> full snapshot hydrated.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "CREATE TABLE scheduler_pools (
                   id TEXT PRIMARY KEY,
                   slug TEXT NOT NULL,
                   name TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1,
                   exclusive_members INTEGER NOT NULL DEFAULT 0,
                   provider_scope TEXT NOT NULL DEFAULT 'mixed',
                   plan_tags_json TEXT NOT NULL DEFAULT '[]',
                   pool_role TEXT NOT NULL DEFAULT 'standard',
                   sort_order INTEGER NOT NULL DEFAULT 0,
                   fallback_pool_id TEXT,
                   allow_cross_prompt_fallback INTEGER NOT NULL DEFAULT 0,
                   intra_tier_strategy TEXT NOT NULL DEFAULT 'balanced',
                   session_queue_max INTEGER NOT NULL DEFAULT 16,
                   session_queue_timeout_ms INTEGER NOT NULL DEFAULT 60000,
                   queue_wait_ms INTEGER NOT NULL DEFAULT 15000,
                   queue_max INTEGER NOT NULL DEFAULT 50,
                   machine_sticky_enabled INTEGER NOT NULL DEFAULT 1,
                   machine_ttl_seconds INTEGER NOT NULL DEFAULT 604800,
                   session_sticky_enabled INTEGER NOT NULL DEFAULT 1,
                   session_ttl_seconds INTEGER NOT NULL DEFAULT 86400,
                   session_busy_wait_ms INTEGER NOT NULL DEFAULT 0,
                   session_overflow_policy TEXT NOT NULL DEFAULT 'spill_immediately',
                   system_prompt_mode TEXT NOT NULL DEFAULT 'inherit_global',
                   system_prompt_preset TEXT NOT NULL DEFAULT 'official_full',
                   system_prompt_text TEXT NOT NULL DEFAULT '',
                   client_system_policy TEXT NOT NULL DEFAULT 'prepend_pool',
                   jev_profile TEXT NOT NULL DEFAULT 'inherit_global',
                   required_runtime_capabilities_json TEXT NOT NULL DEFAULT '[]'
                 );
                 CREATE TABLE scheduler_pool_members (
                   pool_id TEXT NOT NULL,
                   node_type TEXT NOT NULL,
                   node_id TEXT NOT NULL,
                   enabled INTEGER NOT NULL DEFAULT 1,
                   member_role TEXT NOT NULL DEFAULT 'active',
                   weight_tier_override INTEGER,
                   sub_weight_override INTEGER,
                   member_order INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE TABLE proxies (
                   id TEXT PRIMARY KEY,
                   enabled INTEGER DEFAULT 1,
                   status TEXT,
                   deleted_at TEXT
                 );
                 INSERT INTO proxies (id, enabled, status) VALUES ('proxy-1', 1, 'healthy');
                 INSERT INTO scheduler_pools (
                   id, slug, name, provider_scope, pool_role, sort_order, intra_tier_strategy, required_runtime_capabilities_json
                 ) VALUES (
                   'pool_pg_custom', 'pg-custom', 'PG Custom Pool', 'anthropic', 'primary', 1, 'inherit', '[\"os_kvm_native_smbios\"]'
                 ), (
                   'pool_pg_downgrade', 'pg-dg', 'PG Downgrade Pool', 'mixed', 'downgrade', 2, 'fill', '[]'
                 );
                 INSERT INTO scheduler_pool_members (
                   pool_id, node_type, node_id, enabled, member_role, member_order
                 ) VALUES
                   ('pool_pg_custom', 'claude_vm', 'vm-topo-1', 1, 'active', 0),
                   ('pool_pg_custom', 'api_endpoint', 'ep-topo-1', 1, 'standby', 1);",
            )
            .await
            .unwrap();
    }

    let snap = store
        .load_topology_snapshot(&fleet)
        .await
        .expect("query topology")
        .expect("populated topology snapshot");
    assert_eq!(snap.config_version, 0);
    assert_eq!(
        snap.trusted_downgrade_pool_ids,
        vec![CompactString::const_new("pool_pg_downgrade")]
    );
    assert_eq!(snap.nodes.len(), 2);
    let vm_node = snap
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "claude_vm:vm-topo-1")
        .expect("vm node");
    assert_eq!(vm_node.node_type, NodeType::ClaudeVm);
    assert_eq!(vm_node.provider, Provider::Anthropic);
    assert_eq!(vm_node.plan_tier.as_deref(), Some("max"));
    assert_eq!(
        vm_node.model_allowlist,
        vec![CompactString::const_new("claude-opus-4-6")]
    );
    let ep_node = snap
        .nodes
        .iter()
        .find(|n| n.node_key.as_str() == "api_endpoint:ep-topo-1")
        .expect("endpoint node");
    assert_eq!(ep_node.node_type, NodeType::ApiEndpoint);
    assert_eq!(ep_node.provider, Provider::Anthropic);
    assert_eq!(
        ep_node.supported_models,
        vec![CompactString::const_new("claude-sonnet-4-6")]
    );

    let custom_pool = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_custom")
        .expect("custom DB pool");
    assert_eq!(custom_pool.provider_scope, ProviderScope::Anthropic);
    assert_eq!(custom_pool.main_pool, Some(MainPoolKind::Anthropic));
    assert_eq!(
        custom_pool.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::CacheFirst
    );
    assert_eq!(custom_pool.unbound_idle_first_window_seconds, 180);
    let dg_pool = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_downgrade")
        .expect("downgrade DB pool");
    assert_eq!(
        dg_pool.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::Fill
    );
    assert_eq!(
        custom_pool.required_runtime_capabilities,
        vec!["os_kvm_native_smbios".to_string()]
    );
    assert_eq!(custom_pool.members.len(), 2);

    for vid in [
        "__virtual_claude__",
        "__virtual_codex__",
        "__virtual_gemini__",
        "__virtual_api__",
        "__virtual_all__",
    ] {
        assert!(
            snap.pools.iter().any(|p| p.id.as_str() == vid),
            "expected synthesized virtual pool {vid}"
        );
    }

    let v_claude = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_claude__")
        .unwrap();
    assert_eq!(v_claude.members.len(), 1);
    assert_eq!(
        v_claude.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::CacheFirst
    );
    assert_eq!(v_claude.unbound_idle_first_window_seconds, 180);
    let v_codex = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_codex__")
        .unwrap();
    assert_eq!(
        v_codex.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::Fill
    );
    let v_gemini = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_gemini__")
        .unwrap();
    assert_eq!(
        v_gemini.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::CacheFirst
    );
    assert_eq!(v_gemini.unbound_idle_first_window_seconds, 180);
    let v_all = snap
        .pools
        .iter()
        .find(|p| p.id.as_str() == "__virtual_all__")
        .unwrap();
    assert_eq!(v_all.members.len(), 2);
    assert_eq!(
        v_all.intra_tier_strategy,
        scheduler_proto::IntraTierStrategy::CacheFirst
    );

    // 3. Migrated schema (031 allowed_models_json) hydrates pool allowed_models cleanly.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "ALTER TABLE scheduler_pools ADD COLUMN allowed_models_json TEXT NOT NULL DEFAULT '[]';
                 UPDATE scheduler_pools SET allowed_models_json = '[\"@anthropic:legacy\",\"claude-sonnet-4-6\"]' WHERE id = 'pool_pg_custom';",
            )
            .await
            .unwrap();
    }
    let snap_with_models = store
        .load_topology_snapshot(&fleet)
        .await
        .expect("query topology with allowed_models")
        .expect("populated snapshot with allowed_models");
    let custom_with_models = snap_with_models
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_custom")
        .unwrap();
    assert_eq!(
        custom_with_models.allowed_models,
        vec![
            CompactString::const_new("@anthropic:legacy"),
            CompactString::const_new("claude-sonnet-4-6")
        ]
    );

    // 3b. Pre-032 fallback defaults prompt_mask_mode to Inherit and member override to None.
    assert_eq!(
        custom_with_models.prompt_mask_mode,
        scheduler_proto::PromptMaskMode::Inherit
    );
    assert!(
        custom_with_models
            .members
            .iter()
            .all(|m| m.prompt_mask_override.is_none())
    );

    // 4. Migrated schema (032 prompt_mask_mode + member prompt_mask_override) roundtrips cleanly.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "ALTER TABLE scheduler_pools ADD COLUMN prompt_mask_mode TEXT NOT NULL DEFAULT 'inherit';
                 ALTER TABLE scheduler_pool_members ADD COLUMN prompt_mask_override TEXT;
                 UPDATE scheduler_pools SET prompt_mask_mode = 'on' WHERE id = 'pool_pg_custom';
                 UPDATE scheduler_pool_members SET prompt_mask_override = 'off' WHERE pool_id = 'pool_pg_custom' AND node_id = 'vm-topo-1';",
            )
            .await
            .unwrap();
    }
    let snap_with_masks = store
        .load_topology_snapshot(&fleet)
        .await
        .expect("query topology with prompt mask columns")
        .expect("populated snapshot with prompt mask columns");
    let custom_with_masks = snap_with_masks
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_custom")
        .unwrap();
    assert_eq!(
        custom_with_masks.prompt_mask_mode,
        scheduler_proto::PromptMaskMode::On
    );
    let m_vm = custom_with_masks
        .members
        .iter()
        .find(|m| m.node_id.as_str() == "vm-topo-1")
        .unwrap();
    let m_ep = custom_with_masks
        .members
        .iter()
        .find(|m| m.node_id.as_str() == "ep-topo-1")
        .unwrap();
    assert_eq!(
        m_vm.prompt_mask_override,
        Some(scheduler_proto::PromptMaskMode::Off)
    );
    assert_eq!(m_ep.prompt_mask_override, None);

    // 5. Migrated schema (029 unbound_idle_first_window_seconds) applies per-pool override over global default.
    {
        let client = pg.pool.get().await.unwrap();
        client
            .batch_execute(
                "ALTER TABLE scheduler_pools ADD COLUMN unbound_idle_first_window_seconds INTEGER;
                 UPDATE scheduler_pools SET unbound_idle_first_window_seconds = 450 WHERE id = 'pool_pg_custom';
                 UPDATE scheduler_pools SET unbound_idle_first_window_seconds = 0 WHERE id = 'pool_pg_downgrade';",
            )
            .await
            .unwrap();
    }
    let snap_with_idle_overrides = store
        .load_topology_snapshot(&fleet)
        .await
        .expect("query topology with idle-first column")
        .expect("populated snapshot with idle-first column");
    let custom_idle = snap_with_idle_overrides
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_custom")
        .unwrap();
    let dg_idle = snap_with_idle_overrides
        .pools
        .iter()
        .find(|p| p.id.as_str() == "pool_pg_downgrade")
        .unwrap();
    assert_eq!(custom_idle.unbound_idle_first_window_seconds, 450);
    assert_eq!(dg_idle.unbound_idle_first_window_seconds, 0);

    drop(store);
    pg.cleanup().await;
}

#[test]
fn resolve_global_prompt_policy_mirrors_node_compatibility_precedence() {
    use scheduler_proto::SystemPromptMode;

    let def = resolve_global_prompt_policy_from_routing(&serde_json::json!({}));
    assert_eq!(def.mode, SystemPromptMode::Official);
    assert_eq!(def.preset.as_str(), "official_full");

    let zero = resolve_global_prompt_policy_from_routing(&serde_json::json!({
        "compatibility": { "persona_preset": "zero" }
    }));
    assert_eq!(zero.mode, SystemPromptMode::ZeroInject);
    assert_eq!(zero.preset.as_str(), "zero");

    let off = resolve_global_prompt_policy_from_routing(&serde_json::json!({
        "compatibility": { "persona_preset": "off", "crag_persona_preset": "official_full" }
    }));
    assert_eq!(off.mode, SystemPromptMode::Passthrough);
    assert_eq!(off.preset.as_str(), "");

    let custom = resolve_global_prompt_policy_from_routing(&serde_json::json!({
        "compatibility": { "persona_inject": "custom" }
    }));
    assert_eq!(custom.mode, SystemPromptMode::Custom);
    assert_eq!(custom.preset.as_str(), "custom");

    let crag_official = resolve_global_prompt_policy_from_routing(&serde_json::json!({
        "compatibility": { "crag_persona_preset": "official" }
    }));
    assert_eq!(crag_official.mode, SystemPromptMode::Official);
    assert_eq!(crag_official.preset.as_str(), "official");
}

#[test]
fn resolve_credential_health_policy_defaults_enforce_and_honors_overrides() {
    use scheduler_proto::CredentialHealthMode;

    let def = resolve_credential_health_policy_from_routing(&serde_json::json!({}));
    assert_eq!(def.claude, CredentialHealthMode::Enforce);
    assert_eq!(def.codex, CredentialHealthMode::Enforce);
    assert_eq!(def.gemini, CredentialHealthMode::Enforce);

    let custom = resolve_credential_health_policy_from_routing(&serde_json::json!({
        "credential_health": {
            "claude": "off",
            "codex": "SHADOW",
            "gemini": "unknown"
        }
    }));
    assert_eq!(custom.claude, CredentialHealthMode::Off);
    assert_eq!(custom.codex, CredentialHealthMode::Shadow);
    assert_eq!(custom.gemini, CredentialHealthMode::Enforce);
}

#[tokio::test]
async fn vm_prompt_mask_override_pg_overlay_and_pre032_fallback() {
    let Some(pg) = TestPg::open("vm_mask_ov").await else {
        return;
    };
    let dir = TempDir::new("vm-mask-ov");
    let vms_dir = dir.path.join("vms");
    fs::create_dir_all(&vms_dir).unwrap();
    fs::write(
        vms_dir.join("vm-ov-1.json"),
        r#"{"id":"vm-ov-1","status":"active","schedulable":true,"claude":{"account_uuid":"acc-ov"}}"#,
    )
    .unwrap();

    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute(
            r#"
            CREATE TABLE accounts (
                id TEXT PRIMARY KEY,
                vm_id TEXT,
                platform TEXT NOT NULL DEFAULT 'claude',
                status TEXT NOT NULL DEFAULT 'active',
                schedulable INTEGER NOT NULL DEFAULT 1,
                extra TEXT NOT NULL DEFAULT '{}',
                deleted_at TEXT
            );
            CREATE TABLE account_runtime (
                account_id TEXT PRIMARY KEY,
                vm_id TEXT NOT NULL,
                model_states_json TEXT
            );
            CREATE TABLE vms (
                id TEXT PRIMARY KEY,
                vm_json TEXT NOT NULL DEFAULT '{}'
            );
            INSERT INTO accounts (id, vm_id, platform, status, schedulable)
            VALUES ('acc-ov', 'vm-ov-1', 'claude', 'active', 1);
            INSERT INTO vms (id, vm_json) VALUES ('vm-ov-1', '{}');
            "#,
        )
        .await
        .unwrap();

    let view = RuntimeViewStore::new(
        RuntimeViewConfig {
            project_root: dir.path.clone(),
            routing_file: dir.path.join("routing.json"),
            mtime_fallback_interval: Duration::from_secs(60),
            enable_watcher: false,
        },
        Some(pg.db()),
        None,
    )
    .unwrap();

    view.refresh_vm_runtime_states_from_db().await.unwrap();
    let vm_pre032 = view.get_vm("vm-ov-1").expect("vm-ov-1 present pre-032");
    assert_eq!(vm_pre032.prompt_mask_override, None);

    // Migrate vms with 032 column and verify PG overlay + reload preservation.
    client
        .batch_execute(
            r#"
            ALTER TABLE vms ADD COLUMN prompt_mask_override TEXT;
            UPDATE vms SET prompt_mask_override = 'off' WHERE id = 'vm-ov-1';
            "#,
        )
        .await
        .unwrap();

    view.refresh_vm_runtime_states_from_db().await.unwrap();
    let vm_post032 = view.get_vm("vm-ov-1").expect("vm-ov-1 present post-032");
    assert_eq!(vm_post032.prompt_mask_override.as_deref(), Some("off"));

    view.refresh_files_now();
    let vm_after_disk = view.get_vm("vm-ov-1").unwrap();
    assert_eq!(vm_after_disk.prompt_mask_override.as_deref(), Some("off"));

    drop(client);
    drop(view);
    pg.cleanup().await;
}

async fn seat_schema(pg: &TestPg, legacy: Option<&str>) {
    let client = pg.pool.get().await.unwrap();
    let schema = include_str!("../../../../migrations/008_scheduler_center.sql");
    let start = schema
        .find("CREATE TABLE IF NOT EXISTS scheduler_sticky_bindings")
        .unwrap();
    let end = schema
        .find("CREATE TABLE IF NOT EXISTS scheduler_node_penalties")
        .unwrap();
    client.batch_execute(&schema[start..end]).await.unwrap();
    if let Some(sql) = legacy {
        client.execute(sql, &[]).await.unwrap();
    }
    client
        .batch_execute(include_str!(
            "../../../../migrations/050_scheduler_session_seats.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/051_scheduler_sticky_callers.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/052_scheduler_stand_in.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/053_scheduler_seat_retirement.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/054_scheduler_seat_generations.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/055_codex_drain_order.sql"
        ))
        .await
        .unwrap();
    client
        .batch_execute(include_str!(
            "../../../../migrations/056_scheduler_admission.sql"
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn legacy_quota_store_has_no_seat_floors_but_partial_seat_schema_fails() {
    let Some(pg) = TestPg::open("seat_legacy").await else {
        return;
    };
    let store = SchedulerPersistenceStore::new(pg.db());
    assert!(store.load_retired_sessions(0).await.unwrap().is_empty());
    seat_schema(&pg, None).await;
    let client = pg.pool.get().await.unwrap();
    client
        .batch_execute("DROP TABLE scheduler_seat_generations")
        .await
        .unwrap();
    assert!(store.load_retired_sessions(0).await.is_err());
    drop(client);
    pg.cleanup().await;
}

#[tokio::test]
async fn sticky_retirement_fences_unflushed_and_physically_purged_generations() {
    let Some(pg) = TestPg::open("seat_floor").await else {
        return;
    };
    seat_schema(&pg, None).await;
    let old = SchedulerPersistenceStore::new(pg.db());
    let next = SchedulerPersistenceStore::new(pg.db());
    let batch = |id, generation| {
        serde_json::from_value::<scheduler_proto::DrainResponse>(serde_json::json!({
            "batch_id":id,"ok":true,"remaining":0,"sticky_upserts":[{
            "scope_kind":"session","pool_id":"p","model_family":"claude","identity_id":"P",
            "node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","api_key_id":"A",
            "bound_at_ms":1,"last_seen_ms":2,"generation":generation,"expires_at_ms":60003}]
        }))
        .unwrap()
    };
    let mut delete = batch(1, 2);
    delete.sticky_deletes.push(
        serde_json::from_value(serde_json::to_value(delete.sticky_upserts.remove(0)).unwrap())
            .unwrap(),
    );
    old.persist_drain_batch(&delete).await.unwrap();
    next.begin_seat_writer_term().await.unwrap();
    let retired = next.load_retired_sessions(10).await.unwrap();
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].1, 2);
    for generation in [0, 1, 2] {
        let outcome = next
            .persist_drain_outcome(&batch(3, generation))
            .await
            .unwrap();
        assert_eq!((outcome.written, outcome.rejected_seats), (0, 1));
    }
    assert_eq!(next.persist_drain_batch(&batch(2, 3)).await.unwrap(), 1);
    delete.batch_id = Some(4);
    assert!(next.persist_drain_outcome(&delete).await.is_err());
    assert_eq!(
        next.load_active_sticky_bindings(10).await.unwrap()[0].generation,
        3
    );
    let client = pg.pool.get().await.unwrap();
    assert_eq!(
        client
            .execute(
                "DELETE FROM scheduler_seat_bindings WHERE expires_at_ms <= 60003",
                &[]
            )
            .await
            .unwrap(),
        1
    );
    drop(client);
    assert_eq!(next.load_retired_sessions(60004).await.unwrap()[0].1, 3);
    assert_eq!(
        next.persist_drain_outcome(&batch(5, 3))
            .await
            .unwrap()
            .rejected_seats,
        1
    );
    assert_eq!(next.persist_drain_batch(&batch(6, 4)).await.unwrap(), 1);
    pg.cleanup().await;
}

#[tokio::test]
async fn sticky_retired_writer_reclaims_revisions_and_fences_delayed_batches() {
    let Some(pg) = TestPg::open("seat_gc").await else {
        return;
    };
    seat_schema(&pg, None).await;
    let client = pg.pool.get().await.unwrap();
    let old = SchedulerPersistenceStore::new(pg.db());
    let next = SchedulerPersistenceStore::new(pg.db());
    let rows: Vec<_> = (0..3000).map(|i| serde_json::json!({
        "scope_kind":"session", "pool_id":"p", "model_family":"openai", "identity_id":format!("fake-{i}"),
        "node_key":"codex_vm:A", "node_type":"codex_vm", "node_id":"A", "api_key_id":"A",
        "bound_at_ms":1,"last_seen_ms":2,"idle_since_ms":2,"held_until_ms":1002,"expires_at_ms":60002
    })).collect();
    let mut batch: scheduler_proto::DrainResponse = serde_json::from_value(serde_json::json!({
        "batch_id":2,"ok":true,"remaining":0,"sticky_upserts":rows
    }))
    .unwrap();
    old.persist_drain_batch(&batch).await.unwrap();
    assert_eq!(
        client
            .execute(
                "DELETE FROM scheduler_seat_bindings WHERE expires_at_ms <= 4000000000000",
                &[]
            )
            .await
            .unwrap(),
        3000
    );
    let count = async || {
        client
            .query_one("SELECT count(*) FROM scheduler_seat_revisions", &[])
            .await
            .unwrap()
            .get::<_, i64>(0)
    };
    assert_eq!(count().await, 3000);
    batch.batch_id = Some(1);
    old.persist_drain_batch(&batch).await.unwrap();
    assert!(old.load_active_sticky_bindings(0).await.unwrap().is_empty());
    let mut fresh = batch.clone();
    fresh.sticky_upserts.truncate(1);
    fresh.sticky_upserts[0].identity_id = "new-leader".into();
    // An old writer that already passed RETURNING must finish its binding
    // transaction before a disjoint key can advance the global floor.
    client
        .batch_execute("BEGIN; INSERT INTO scheduler_seat_revisions VALUES ('[\"in-flight\"]',1,3)")
        .await
        .unwrap();
    let mut promotion = std::pin::pin!(next.persist_drain_batch(&fresh));
    tokio::select! {
        result = &mut promotion => panic!("promotion passed an in-flight writer: {result:?}"),
        _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
    }
    client.batch_execute("COMMIT").await.unwrap();
    promotion.await.unwrap();
    let retired = count().await - 1;
    batch.batch_id = Some(99);
    old.persist_drain_batch(&batch).await.unwrap();
    let after_late = next.load_active_sticky_bindings(0).await.unwrap();
    drop(client);
    pg.cleanup().await;
    assert_eq!((retired, after_late.len()), (0, 1));
    assert_eq!(after_late[0].identity_id, "new-leader");
}

#[tokio::test]
async fn sticky_later_batches_cannot_extend_or_rewind_a_corrected_turn() {
    let Some(pg) = TestPg::open("seat_order").await else {
        return;
    };
    seat_schema(&pg, None).await;
    let store = SchedulerPersistenceStore::new(pg.db());
    let row = |seen: i64, idle: i64, end: Option<i64>| {
        serde_json::json!({
            "scope_kind":"session","pool_id":"p","model_family":"claude","identity_id":"P",
            "node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","api_key_id":"A",
            "bound_at_ms":1,"last_seen_ms":seen,"idle_since_ms":idle,"held_until_ms":end,"expires_at_ms":60003
        })
    };
    let long = row(52, 52, Some(30052));
    let short = row(52, 52, Some(1052));
    let revoked = row(52, 0, None);
    let mut observed = Vec::new();
    for (id, rows) in [
        vec![short.clone(), long.clone()],
        vec![short],
        vec![long.clone()],
        vec![revoked],
        vec![long],
        vec![row(2, 2, Some(30002))],
        vec![row(53, 53, Some(30053))],
    ]
    .into_iter()
    .enumerate()
    {
        let batch = serde_json::from_value(serde_json::json!({
            "batch_id":id+1,"ok":true,"remaining":0,"sticky_upserts":rows
        }))
        .unwrap();
        store.persist_drain_batch(&batch).await.unwrap();
        let saved = store.load_active_sticky_bindings(10).await.unwrap();
        observed.push((
            saved[0].last_seen_ms,
            saved[0].idle_since_ms,
            saved[0].held_until_ms,
        ));
    }
    pg.cleanup().await;
    let short = (52, Some(52), Some(1052));
    let revoked = (52, Some(0), None);
    assert_eq!(
        observed,
        [
            short,
            short,
            short,
            revoked,
            revoked,
            revoked,
            (53, Some(53), Some(30053))
        ]
    );
}

#[tokio::test]
async fn sticky_rejected_generation_cannot_fence_a_delayed_new_turn() {
    let Some(pg) = TestPg::open("seat_rejected").await else {
        return;
    };
    seat_schema(&pg, None).await;
    let store = SchedulerPersistenceStore::new(pg.db());
    let batch = |id, generation, seen| {
        serde_json::from_value::<scheduler_proto::DrainResponse>(serde_json::json!({
            "batch_id":id,"ok":true,"remaining":0,"sticky_upserts":[{
            "scope_kind":"session","pool_id":"p","model_family":"claude","identity_id":"P",
            "node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","api_key_id":"A",
            "bound_at_ms":1,"last_seen_ms":seen,"generation":generation,"expires_at_ms":60003}]
        }))
        .unwrap()
    };
    let mut results = Vec::new();
    for input in [
        batch(1, 2, 5002),
        batch(3, 1, 5003),
        batch(2, 3, 2),
        batch(2, 3, 2),
    ] {
        let outcome = store.persist_drain_outcome(&input).await.unwrap();
        results.push((outcome.written, outcome.rejected, outcome.no_op));
    }
    let rows = store.load_active_sticky_bindings(0).await.unwrap();
    pg.cleanup().await;
    assert_eq!(results, [(1, 0, 0), (0, 1, 0), (1, 0, 0), (0, 0, 1)]);
    assert_eq!(rows[0].generation, 3);
}

#[tokio::test]
async fn sticky_reverse_batches_do_not_resurrect_holds() {
    let Some(pg) = TestPg::open("reverse").await else {
        return;
    };
    seat_schema(&pg, None).await;
    let store = SchedulerPersistenceStore::new(pg.db());
    let batch = |id, idle| {
        serde_json::from_value::<scheduler_proto::DrainResponse>(serde_json::json!({
            "batch_id":id,"ok":true,"remaining":0,"sticky_upserts":[{
            "scope_kind":"session","pool_id":"p","model_family":"claude","identity_id":"P",
            "node_key":"claude_vm:A","node_type":"claude_vm","node_id":"A","api_key_id":"A",
            "bound_at_ms":1,"last_seen_ms":2,"idle_since_ms":idle,"expires_at_ms":60003}]
        }))
        .unwrap()
    };
    store.persist_drain_batch(&batch(2, 0)).await.unwrap();
    store.persist_drain_batch(&batch(1, 3)).await.unwrap();
    assert_eq!(
        store.load_active_sticky_bindings(10).await.unwrap()[0].idle_since_ms,
        Some(0)
    );
    let mut delete = batch(4, 0);
    delete.sticky_deletes.push(
        serde_json::from_value(serde_json::to_value(delete.sticky_upserts.remove(0)).unwrap())
            .unwrap(),
    );
    store.persist_drain_batch(&delete).await.unwrap();
    store.persist_drain_batch(&batch(3, 3)).await.unwrap();
    assert!(
        store
            .load_active_sticky_bindings(10)
            .await
            .unwrap()
            .is_empty()
    );
    let next = SchedulerPersistenceStore::new(pg.db());
    next.persist_drain_batch(&batch(1, 5)).await.unwrap();
    store.persist_drain_batch(&delete).await.unwrap();
    assert_eq!(
        next.load_active_sticky_bindings(10).await.unwrap()[0].idle_since_ms,
        Some(5)
    );
    pg.cleanup().await;
}

#[tokio::test]
async fn sticky_batch_preserves_callers_and_scopes_deletes() {
    let Some(pg) = TestPg::open("seat_scope").await else {
        return;
    };
    let client = pg.pool.get().await.unwrap();
    let legacy = "INSERT INTO scheduler_sticky_bindings
        (scope_kind,pool_id,model_family,identity_id,node_type,node_id,bound_at_ms,last_seen_ms,expires_at_ms)
        VALUES ('session','pool','claude','P','claude_vm','A',1,2,60003)
        ON CONFLICT(scope_kind,pool_id,model_family,identity_id) DO UPDATE SET last_seen_ms=excluded.last_seen_ms";
    seat_schema(&pg, Some(legacy)).await;
    let store = SchedulerPersistenceStore::new(pg.db());
    let row = |caller: &str| {
        serde_json::json!({
            "scope_kind":"session", "pool_id":"pool", "model_family":"claude", "identity_id":"P",
            "node_key":"claude_vm:A", "node_type":"claude_vm", "node_id":"A", "api_key_id":caller,
            "bound_at_ms":1, "last_seen_ms":2, "idle_since_ms":3, "stand_in_node":"claude_vm:B", "stood_in":true, "expires_at_ms":60003
        })
    };
    let batch = serde_json::from_value(
        serde_json::json!({"ok":true,"remaining":0,"sticky_upserts":[row("A"),row("B"),row("B")]}),
    )
    .unwrap();
    store.persist_drain_batch(&batch).await.unwrap();
    // Old leader flushes after standby migration, then deletes its own hint on rollback.
    client.execute(legacy, &[]).await.unwrap();
    let mixed = store.load_active_sticky_bindings(10).await.unwrap();
    assert_eq!(mixed.len(), 3);
    assert_eq!(
        mixed.iter().filter(|row| row.api_key_id.is_empty()).count(),
        1
    );
    assert_eq!(client.execute("DELETE FROM scheduler_sticky_bindings WHERE scope_kind='session' AND pool_id='pool' AND model_family='claude' AND identity_id='P'", &[]).await.unwrap(), 1);
    assert_eq!(
        store.load_active_sticky_bindings(10).await.unwrap().len(),
        2
    );
    let delete = serde_json::from_value(
        serde_json::json!({"ok":true,"remaining":0,"sticky_deletes":[row("B")]}),
    )
    .unwrap();
    store.persist_drain_batch(&delete).await.unwrap();
    let rows = store.load_active_sticky_bindings(10).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].api_key_id, "A");
    assert_eq!(rows[0].stand_in_node.as_deref(), Some("claude_vm:B"));
    drop(client);
    pg.cleanup().await;
}
