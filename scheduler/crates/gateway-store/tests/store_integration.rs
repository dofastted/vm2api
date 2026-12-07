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

async fn init_test_sqlite_schema(sqlite: &Arc<SqliteStore>) {
    sqlite
        .write(|conn| {
            conn.execute_batch(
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
                    deleted_at TEXT
                );
                CREATE TABLE IF NOT EXISTS groups (
                    id INTEGER PRIMARY KEY,
                    name TEXT NOT NULL,
                    rate_multiplier REAL NOT NULL DEFAULT 1.0,
                    deleted_at TEXT
                );
                INSERT OR IGNORE INTO groups (id, name, rate_multiplier) VALUES (1, 'coding', 1.0);
                CREATE TABLE IF NOT EXISTS api_keys (
                    id TEXT PRIMARY KEY,
                    name TEXT,
                    key TEXT UNIQUE NOT NULL,
                    status TEXT DEFAULT 'active',
                    max_concurrency INTEGER DEFAULT 2,
                    quota_requests INTEGER DEFAULT 0,
                    quota_requests_used INTEGER DEFAULT 0,
                    rpm INTEGER DEFAULT 0,
                    expires_at TEXT,
                    created_at TEXT,
                    updated_at TEXT,
                    last_used_at TEXT,
                    requests INTEGER DEFAULT 0,
                    tokens_in INTEGER DEFAULT 0,
                    tokens_out INTEGER DEFAULT 0,
                    key_hash TEXT,
                    cache_read_tokens INTEGER DEFAULT 0,
                    cache_creation_tokens INTEGER DEFAULT 0,
                    category TEXT NOT NULL DEFAULT 'oauth',
                    user_id TEXT,
                    group_id INTEGER DEFAULT 1,
                    quota REAL NOT NULL DEFAULT 0,
                    quota_used REAL NOT NULL DEFAULT 0,
                    rate_limit_5h REAL NOT NULL DEFAULT 0,
                    rate_limit_1d REAL NOT NULL DEFAULT 0,
                    rate_limit_7d REAL NOT NULL DEFAULT 0,
                    usage_5h REAL NOT NULL DEFAULT 0,
                    usage_1d REAL NOT NULL DEFAULT 0,
                    usage_7d REAL NOT NULL DEFAULT 0,
                    window_5h_start TEXT,
                    window_1d_start TEXT,
                    window_7d_start TEXT,
                    deleted_at TEXT,
                    group_type TEXT NOT NULL DEFAULT 'all',
                    allowed_vms TEXT NOT NULL DEFAULT '[]',
                    vm_pool_id TEXT,
                    allowed_models TEXT NOT NULL DEFAULT '[]'
                );
                CREATE TABLE IF NOT EXISTS api_key_pool_bindings (
                    api_key_id TEXT NOT NULL,
                    pool_id TEXT NOT NULL,
                    is_default INTEGER NOT NULL DEFAULT 0,
                    created_at TEXT NOT NULL DEFAULT '',
                    PRIMARY KEY (api_key_id, pool_id)
                );
                CREATE TABLE IF NOT EXISTS api_endpoints (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL DEFAULT '',
                    disabled INTEGER NOT NULL DEFAULT 0,
                    base_url TEXT NOT NULL,
                    headers_json TEXT,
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
                    created_at TEXT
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
                    duration_ms INTEGER,
                    api_key_kind TEXT,
                    api_key_id TEXT,
                    vm_id TEXT,
                    account_id TEXT,
                    workspace TEXT,
                    input_tokens INTEGER,
                    output_tokens INTEGER,
                    error_code TEXT,
                    error_message TEXT,
                    user_agent TEXT,
                    ip_address TEXT,
                    api_key_presented TEXT,
                    has_tools INTEGER,
                    via TEXT,
                    cache_read_tokens INTEGER,
                    cache_creation_tokens INTEGER,
                    cache_creation_5m_tokens INTEGER,
                    cache_creation_1h_tokens INTEGER,
                    requested_model TEXT,
                    upstream_model TEXT,
                    model_mismatch INTEGER,
                    first_token_ms INTEGER,
                    first_byte_ms INTEGER,
                    generation_ms INTEGER,
                    stop_reason TEXT,
                    attempt_count INTEGER,
                    final_state TEXT,
                    final_account_id TEXT,
                    usage_account_id TEXT,
                    input_cost REAL,
                    output_cost REAL,
                    cache_read_cost REAL,
                    cache_creation_cost REAL,
                    web_search_requests INTEGER,
                    web_search_cost REAL,
                    total_cost REAL,
                    pricing_model TEXT,
                    price_source TEXT,
                    price_version TEXT,
                    user_id TEXT,
                    group_id INTEGER,
                    actual_cost REAL,
                    rate_multiplier REAL,
                    service_tier TEXT,
                    upstream_service_tier TEXT,
                    speed TEXT,
                    long_context INTEGER,
                    session_id TEXT,
                    outbound_session_id TEXT,
                    scheduler_session_id TEXT,
                    reasoning_effort TEXT,
                    inbound_device_id TEXT,
                    upstream_status INTEGER,
                    upstream_400_message TEXT,
                    intercept TEXT,
                    jev_state TEXT,
                    vm_owner_user_id TEXT,
                    image_model TEXT,
                    image_usage TEXT,
                    image_input_tokens INTEGER,
                    image_output_tokens INTEGER,
                    image_cost REAL,
                    advisor_usage TEXT,
                    advisor_cost REAL,
                    upstream_type TEXT,
                    error_details TEXT
                );
                CREATE TABLE IF NOT EXISTS request_attempts (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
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
                    cooldown_until INTEGER,
                    downstream_committed INTEGER NOT NULL DEFAULT 0,
                    terminal_state TEXT,
                    usage_json TEXT,
                    wait_ms INTEGER,
                    ttft_ms INTEGER,
                    latency_ms INTEGER,
                    queue_wait_ms INTEGER,
                    scheduling_ms INTEGER,
                    error_code TEXT,
                    upstream_type TEXT,
                    error_details_json TEXT,
                    hop_request_id TEXT,
                    provider_run_id TEXT,
                    provider_turn_id TEXT,
                    provider_attempt_id INTEGER,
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
                    hit_count INTEGER NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    error_message TEXT,
                    preview TEXT,
                    expires_at TEXT,
                    signature TEXT
                );
                CREATE TABLE IF NOT EXISTS refusal_device_blocks (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count INTEGER NOT NULL DEFAULT 0,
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
                    hit_count INTEGER NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    account_id TEXT,
                    model TEXT,
                    preview TEXT,
                    reason TEXT
                );
                "#,
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .expect("init sqlite schema");
}

#[tokio::test]
async fn sqlite_wal_concurrent_writes_and_reads_have_zero_busy_errors() {
    let dir = TempDir::new("wal-conc");
    let db_path = dir.path.join("kin.db");
    let sqlite = SqliteStore::open(&db_path).expect("open sqlite");
    init_test_sqlite_schema(&sqlite).await;

    let sink = GatewayLogSink::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
        LogSinkConfig {
            batch_size: 32,
            max_pending: 5_000,
            flush_interval: Duration::from_millis(20),
            ..LogSinkConfig::for_sqlite()
        },
    );

    // Spawn 16 concurrent writers + 4 concurrent readers hammering WAL simultaneously.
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
        let db = Arc::clone(&sqlite);
        handles.push(tokio::spawn(async move {
            for _ in 0..20 {
                let count: i64 = db
                    .read(|conn| {
                        conn.query_row("SELECT COUNT(*) FROM usage_logs", [], |r| r.get(0))
                            .map_err(|e| StoreError::Database(e.to_string()))
                    })
                    .await
                    .expect("concurrent WAL read must never hit SQLITE_BUSY");
                assert!(count >= 0);
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }));
    }

    for h in handles {
        h.await.expect("task panicked");
    }

    let drain = sink
        .drain(Duration::from_secs(5))
        .await
        .expect("drain succeeded");
    assert!(!drain.timed_out);
    assert_eq!(drain.errors, 0);

    let (usage_count, attempt_count, debug_count, regressed_attempts): (i64, i64, i64, i64) =
        sqlite
            .read(|conn| {
                let u: i64 =
                    conn.query_row("SELECT COUNT(*) FROM usage_logs", [], |r| r.get(0))
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                let a: i64 =
                    conn.query_row("SELECT COUNT(*) FROM request_attempts", [], |r| r.get(0))
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                let d: i64 =
                    conn.query_row("SELECT COUNT(*) FROM request_log_debug", [], |r| r.get(0))
                        .map_err(|e| StoreError::Database(e.to_string()))?;
                let reg: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM request_attempts WHERE downstream_committed <> 1 OR terminal_state <> 'completed'",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok((u, a, d, reg))
            })
            .await
            .expect("verify counts");

    assert_eq!(usage_count, 400);
    assert_eq!(attempt_count, 400);
    assert_eq!(debug_count, 400);
    assert_eq!(regressed_attempts, 0);
}

#[tokio::test]
async fn sqlite_lf_sha256_schema_migrations_verification() {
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

    let sqlite = SqliteStore::open(dir.path.join("mig.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;

    // Store Windows CRLF checksum for 001; verifier must accept it and normalize to LF-canonical.
    sqlite
        .write({
            let crlf_sum = crlf_sum.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES ('001', '001_init.sql', ?1, '2026-01-01T00:00:00Z')",
                    rusqlite::params![crlf_sum],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let report = sqlite
        .write({
            let mig_dir = mig_dir.clone();
            move |conn| verify_sqlite_schema_migrations(conn, &mig_dir, true)
        })
        .await
        .expect("CRLF variant should verify and normalize");
    assert_eq!(report.verified, 1);
    assert_eq!(report.normalized_checksums, 1);
    assert_eq!(report.pending_files, vec!["002_extra.sql"]);

    // Verify stored checksum is now canonical LF SHA-256.
    let stored: String = sqlite
        .read(|conn| {
            conn.query_row(
                "SELECT checksum FROM schema_migrations WHERE version = '001'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(stored, lf_sum);

    // Tampered migration must fail verification.
    fs::write(
        mig_dir.join("001_init.sql"),
        "CREATE TABLE tampered (x INT);\n",
    )
    .unwrap();
    let err = sqlite
        .write({
            let mig_dir = mig_dir.clone();
            move |conn| verify_sqlite_schema_migrations(conn, &mig_dir, false)
        })
        .await
        .expect_err("tampered migration must fail");
    assert!(err.to_string().contains("checksum mismatch"));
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
    let dir = TempDir::new("auth-quota");
    let sqlite = SqliteStore::open(dir.path.join("auth.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;

    let secret = "test-hmac-secret";
    let raw_key = "sk-vm-0123456789abcdef0123456789abcdef";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());

    sqlite
        .write({
            let key_hash = key_hash.clone();
            move |conn| {
                conn.execute(
                    "INSERT INTO users (id, email, username, role, status) VALUES ('u1', 'u1@test', 'u1', 'user', 'active')",
                    [],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO groups (id, name, rate_multiplier) VALUES (2, 'vip', 1.5)",
                    [],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, user_id, group_id, quota, quota_used, rate_limit_5h, allowed_vms, allowed_models)
                     VALUES ('key_1', 'test', 'hmac:' || ?1, ?1, 'active', 2, 'u1', 2, 10.0, 0.0, 5.0, '[\"vm-a\"]', '[\"claude-sonnet-4-6\"]')",
                    rusqlite::params![key_hash],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO api_key_pool_bindings (api_key_id, pool_id, is_default) VALUES ('key_1', 'pool_1', 1)",
                    [],
                )
                .map_err(|e| StoreError::Database(e.to_string()))?;
                Ok(())
            }
        })
        .await
        .unwrap();

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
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
    assert!(
        cache
            .get_l1_raw(&format!("apikey:auth:{key_hash}"))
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
            .get_l1_raw(&format!("apikey:auth:{key_hash}"))
            .is_none()
    );
    assert_eq!(auth.pending_local_dirty_count(), 0);

    // DB immediately holds the combined $5.50 (2.0 + 3.5) spend without waiting for timer!
    let (db_quota_used, db_usage_5h, db_status): (f64, f64, String) = sqlite
        .read(|conn| {
            conn.query_row(
                "SELECT quota_used, usage_5h, status FROM api_keys WHERE id = 'key_1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .unwrap();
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
}

#[tokio::test]
async fn api_key_expiry_and_request_quota_overlay_and_cap_hit_enforcement() {
    let dir = TempDir::new("auth-expiry-req-quota");
    let sqlite = SqliteStore::open(dir.path.join("auth_req.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;

    let secret = "test-hmac-secret-expiry-req";
    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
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

    sqlite
        .write(move |conn| {
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, expires_at, quota_requests, quota_requests_used)
                 VALUES ('key_exp', 'exp-key', ?1, ?2, 'active', '2023-11-14T22:13:20.000Z', 0, 0)",
                rusqlite::params![format!("hmac:{exp_hash}"), &exp_hash],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, quota_requests, quota_requests_used, quota)
                 VALUES ('key_req', 'req-key', ?1, ?2, 'active', 2, 0, 0.0)",
                rusqlite::params![format!("hmac:{req_hash}"), &req_hash],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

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
        QuotaCheckVerdict::StatusDisabled {
            status: "expired".to_string()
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
            .get_l1_raw(&format!("apikey:auth:{}", auth.hash_api_key(req_raw)))
            .is_none()
    );

    let db_req_used: i64 = sqlite
        .read(|conn| {
            conn.query_row(
                "SELECT quota_requests_used FROM api_keys WHERE id = 'key_req'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(db_req_used, 2);

    let req_rec2 = auth.authenticate_api_key(req_raw).await.unwrap().unwrap();
    assert_eq!(extract_request_quota(&req_rec2), (2, 2));
    assert_eq!(
        check_api_key_quota(&req_rec2, before_exp_ms + 1_000),
        QuotaCheckVerdict::UsdQuotaExhausted {
            limit: 2.0,
            used: 2.0,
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
    let dir = TempDir::new("billing-batch");
    let sqlite = SqliteStore::open(dir.path.join("bill.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;
    sqlite
        .write(|conn| {
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('key_b', 'b', 'k_b', 'hb', 'active')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('key_a', 'a', 'k_a', 'ha', 'active')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let auth = GatewayAuthStore::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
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
    sqlite
        .write(|conn| {
            conn.execute("DROP TABLE api_keys", [])
                .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    assert!(auth.flush_pending_billing(200).await.is_err());
    // Delta was reclaimed back into local dirty queue so zero billing data was lost.
    assert_eq!(auth.pending_local_dirty_count(), 1);
}

#[tokio::test]
async fn log_sink_backpressure_drops_debug_before_usage_and_truncates_512k_utf8() {
    let dir = TempDir::new("log-backpressure");
    let sqlite = SqliteStore::open(dir.path.join("logs.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;

    // Disable background worker so we can deterministically fill queue to max_pending=4.
    let sink = GatewayLogSink::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
        LogSinkConfig {
            batch_size: 16,
            max_pending: 4,
            auto_spawn_worker: false,
            ..LogSinkConfig::for_sqlite()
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
            created_at: "2026-12-06T00:00:00Z".to_string(),
            ..Default::default()
        });
    }
    let st = sink.stats();
    assert_eq!(st.pending_usage, 4);
    assert_eq!(st.pending_debug, 0);
    assert_eq!(st.dropped_debug, 3);
    assert_eq!(st.dropped_usage, 0);

    // Verify 512 KiB UTF-8 truncation produces strictly valid JSON <= MAX_DEBUG_RECORD_BYTES.
    let huge = "你好世界".repeat(200_000); // > 2MB UTF-8
    let truncated = truncate_debug_record_json(&huge, MAX_DEBUG_RECORD_BYTES);
    assert!(truncated.len() <= MAX_DEBUG_RECORD_BYTES);
    let parsed: serde_json::Value =
        serde_json::from_str(&truncated).expect("truncated debug payload must be valid JSON");
    assert_eq!(parsed["_truncated"], serde_json::Value::Bool(true));

    // Verify PG UNNEST SQL column counts match 77 / 29 / 3 exactly.
    assert_eq!(USAGE_LOG_COLUMNS.len(), 77);
    assert_eq!(REQUEST_ATTEMPT_COLUMNS.len(), 29);
    assert_eq!(REQUEST_DEBUG_COLUMNS.len(), 3);
    let usage_sql = build_unnest_insert_sql(
        "usage_logs",
        USAGE_LOG_COLUMNS,
        "ON CONFLICT (request_id) DO NOTHING",
    );
    assert!(usage_sql.contains("$77::text[]"));
    let att_sql = build_unnest_insert_sql("request_attempts", REQUEST_ATTEMPT_COLUMNS, "");
    assert!(att_sql.contains("$29::text[]"));

    // Verify drain flushes all 4 preserved usage rows cleanly.
    let drain = sink.drain(Duration::from_secs(5)).await.unwrap();
    assert!(!drain.timed_out);
    assert_eq!(drain.usage_flushed, 4);
    assert_eq!(drain.debug_flushed, 0);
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
    let dir = TempDir::new("risk-store");
    let sqlite = SqliteStore::open(dir.path.join("risk.db")).unwrap();
    init_test_sqlite_schema(&sqlite).await;

    sqlite
        .write(|conn| {
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('refusal_guard_enabled', 'true')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('distill_rules', '[{\"id\":\"r1\"}]')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO settings (key, value) VALUES ('jev_intercept', '{\"enabled\":true}')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO refusal_guards (fingerprint, model, first_seen_at, last_seen_at) VALUES ('fp-abc', 'claude-sonnet-4-6', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

    let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
    let risk = RiskSnapshotStore::new(
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
        Arc::clone(&cache),
        RiskStoreConfig {
            refresh_interval: Duration::from_secs(60),
            ban_steps_min: vec![10, 10, 0],
        },
    );

    let snap = risk.refresh_all().await.unwrap();
    assert_eq!(
        snap.settings.get("refusal_guard_enabled"),
        Some(&serde_json::json!(true))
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

    // Pool max clamping (default 32, min 4, max 200).
    assert_eq!(resolve_pg_pool_max_from_lookup(make_lookup(&[])), 32);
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

    // Driver auto-detection.
    assert_eq!(
        resolve_db_driver_from_lookup(make_lookup(&[]), Some("postgresql://localhost/vm2api")),
        DbBackend::Postgres
    );
    assert_eq!(
        resolve_db_driver_from_lookup(make_lookup(&[]), None),
        DbBackend::Sqlite
    );
    assert_eq!(
        resolve_db_driver_from_lookup(
            make_lookup(&[("VM2API_DB_DRIVER", "sqlite")]),
            Some("postgresql://localhost/vm2api")
        ),
        DbBackend::Sqlite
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
    let tmp = TempDir::new("hardening-unit");
    let db_path = tmp.path.join("kin.db");
    let sqlite = SqliteStore::open(&db_path).expect("open sqlite");
    init_test_sqlite_schema(&sqlite).await;

    let raw_key = "sk-ant-hardening-test-key";
    let secret = "test-hardening-secret";
    let key_hash = hmac_sha256_hex(secret.as_bytes(), raw_key.as_bytes());
    let kh_insert = key_hash.clone();
    sqlite
        .write(move |conn| {
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status, max_concurrency, quota, quota_used)
                 VALUES ('k_hard', 'hard', 'sk-masked', ?1, 'active', 2, 100.0, 0.0)",
                rusqlite::params![kh_insert],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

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
        StoreDatabase::Sqlite(Arc::clone(&sqlite)),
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
        "keys": [format!("apikey:auth:{key_hash}")],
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
        db_driver: DbBackend::Sqlite,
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
    assert_eq!(stats.db_driver, DbBackend::Sqlite);
    assert_eq!(stats.log_inflight, 1);
    assert!(!stats.redis_configured);
    store.logs.clear_inflight("req-live-1");
    assert_eq!(store.health_stats().log_inflight, 0);
    let drain = store.logs.drain(Duration::from_secs(3)).await.unwrap();
    assert!(!drain.timed_out);
    store.close_background_watchers();
}

/// Optional live PG18 + Redis 8 end-to-end hardening test.
/// Activated when both `TEST_PG_URL` and `TEST_REDIS_URL` are exported in the environment.
#[tokio::test]
async fn live_pg18_and_redis8_hardening_integration() {
    let (Ok(pg_url), Ok(redis_url)) = (
        std::env::var("TEST_PG_URL"),
        std::env::var("TEST_REDIS_URL"),
    ) else {
        return;
    };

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
        (1..=600).contains(&sess_ttl),
        "live:sess:conc:* TTL must be bounded to 600s, got {sess_ttl}"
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
    let live_tmp = TempDir::new("live-recent-redis");
    let live_sqlite = SqliteStore::open(live_tmp.path.join("live.db")).unwrap();
    init_test_sqlite_schema(&live_sqlite).await;
    let recent_sink = GatewayLogSink::new_with_cache(
        StoreDatabase::Sqlite(Arc::clone(&live_sqlite)),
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
    let err_db_count: i64 = live_sqlite
        .read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM usage_logs WHERE request_id = 'req-recent-err'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| StoreError::Database(e.to_string()))
        })
        .await
        .unwrap();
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
    live_sqlite
        .write(|conn| {
            conn.execute(
                "INSERT INTO api_keys (id, name, key, key_hash, status) VALUES ('k_persist', 'p', 'kp', 'hp', 'active')",
                [],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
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
        StoreDatabase::Sqlite(Arc::clone(&live_sqlite)),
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
}
