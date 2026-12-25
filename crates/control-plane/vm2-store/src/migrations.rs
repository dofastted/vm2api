//! PostgreSQL migration runner, behaviourally identical to `src/lib/db/pg/migrations-runner.mjs`
//! (`applyPgMigrations`), so Node and Rust share one database and either can start after the
//! other. The SQL files (001..038) are embedded byte for byte straight from the single source
//! `migrations/` (`build.rs` fails the build when the embedded list and that
//! directory disagree; the Docker builder stages copy the directory):
//! - ledger `schema_migrations(version TEXT PK, name, checksum, applied_at TEXT)`;
//! - version = file-name prefix before the first `_`, duplicates rejected, files applied in
//!   name order; missing earlier versions are applied later (gap back-fill);
//! - checksum = SHA-256 of the LF-normalised text (`gateway_store::migrations`); raw / LF / CRLF
//!   variants accepted, a non-canonical stored variant is rewritten in place, anything else
//!   refuses to start; every entry of `gateway_store::KNOWN_PG_MIGRATION_CHECKSUMS` must be in the
//!   loaded set with exactly the registered checksum (037 keeps `jev_usage_totals(period)`);
//! - `pg_try_advisory_lock(hashtext(key))`, polled every 250 ms for 30 s; key
//!   `vm2api_schema_migrations_v1` (`lockScope: 'global'`, the default) or
//!   `vm2api_schema_migrations_v1:<current_schema()>` (`lockScope: 'schema'`);
//! - normal files: one transaction with `SET LOCAL lock_timeout`, retried with backoff on 55P03;
//! - `*_notx.sql`: statement by statement outside a transaction (`statement_timeout = 0`),
//!   invalid `CREATE INDEX CONCURRENTLY` leftovers dropped first and validity checked after;
//!   with `lockScope: 'schema'` the index is built without `CONCURRENTLY` (`withoutConcurrently`).
//!
//! Every statement runs on one unpooled session ([`crate::pool::connect_direct`]).

use crate::error::{Result, StoreError};
use crate::jscompat_local::{cmp_utf16, js_trim_start};
use crate::sql_split::split_sql_statements;
use crate::time::{Clock, SystemClock};
use gateway_store::StoreConfig;
use regex::Regex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub use gateway_store::migrations::{
    KNOWN_PG_MIGRATION_CHECKSUMS, MigrationChecksums as Checksums, migration_checksums,
};

pub const MIGRATION_LOCK_KEY: &str = "vm2api_schema_migrations_v1";
pub const DEFAULT_LOCK_TIMEOUT_MS: i64 = 3_000;
pub const DEFAULT_MAX_LOCK_RETRIES: u32 = 5;
pub const DEFAULT_LOCK_RETRY_DELAY_MS: u64 = 400;
const ADVISORY_LOCK_WAIT: Duration = Duration::from_secs(30);
const ADVISORY_POLL: Duration = Duration::from_millis(250);
const TRANSIENT_PG_CODES: &[&str] = &[
    "57P03", "57P01", "57P02", "08001", "08003", "08006", "53300",
];

include!("embedded_migrations.rs");

/// One migration (file name, version prefix, SQL text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationFile {
    pub version: String,
    pub name: String,
    pub sql: String,
}

/// Where migrations come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationSource {
    /// The files compiled into the binary (default).
    Embedded,
    /// A directory on disk (e.g. the Node tree), read like `listPgMigrationFiles`.
    Dir(PathBuf),
}

impl MigrationSource {
    /// `VM2_STORE_MIGRATIONS_DIR` overrides the embedded set.
    pub fn from_env() -> Self {
        match std::env::var("VM2_STORE_MIGRATIONS_DIR") {
            Ok(dir) if !dir.is_empty() => MigrationSource::Dir(PathBuf::from(dir)),
            _ => MigrationSource::Embedded,
        }
    }
}

/// `lockScope` of `applyPgMigrations`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockScope {
    /// One lock for the whole database (production; shared with Node).
    #[default]
    Global,
    /// One lock per schema, indexes built without `CONCURRENTLY` (fresh private schemas only).
    Schema,
}

/// `/^\d+.*\.sql$/`.
fn is_migration_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_digit())
        && name.ends_with(".sql")
        && !name.contains('\n')
}

/// Order like `Array.prototype.sort` and reject duplicate version prefixes.
fn order_and_check(mut items: Vec<(String, String)>, origin: &str) -> Result<Vec<MigrationFile>> {
    items.sort_by(|a, b| cmp_utf16(&a.0, &b.0));
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for (name, sql) in items {
        let version = name.split('_').next().unwrap_or(&name).to_string();
        if let Some(prev) = seen.get(&version) {
            return Err(StoreError::Migration(format!(
                "duplicate pg migration version prefix \"{version}\" in {origin}: {prev} vs {name}"
            )));
        }
        seen.insert(version.clone(), name.clone());
        out.push(MigrationFile { version, name, sql });
    }
    Ok(out)
}

/// `listPgMigrationFiles` + file contents for a directory.
pub fn list_migration_files(dir: &Path) -> Result<Vec<MigrationFile>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_migration_name(&name) {
            let sql = std::fs::read_to_string(entry.path())?;
            items.push((name, sql));
        }
    }
    order_and_check(items, &dir.display().to_string())
}

/// The embedded migrations in execution order.
pub fn embedded_migrations() -> Result<Vec<MigrationFile>> {
    order_and_check(
        EMBEDDED_MIGRATIONS
            .iter()
            .filter(|(n, _)| is_migration_name(n))
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .collect(),
        "<embedded>",
    )
}

/// Every registered `(version, file, sha256)` must be in `files` with exactly that LF checksum.
pub fn check_known_checksums(files: &[MigrationFile]) -> Result<()> {
    for (version, name, expected) in KNOWN_PG_MIGRATION_CHECKSUMS {
        let Some(file) = files
            .iter()
            .find(|f| f.version == *version && f.name == *name)
        else {
            return Err(StoreError::Migration(format!(
                "registered pg migration {name} (version {version}) is missing from the migration set"
            )));
        };
        let canonical = migration_checksums(&file.sql).canonical;
        if canonical != *expected {
            return Err(StoreError::Migration(format!(
                "pg migration {name} does not match registered checksum: expected={expected} current={canonical}"
            )));
        }
    }
    Ok(())
}

/// Load the migration set and enforce [`KNOWN_PG_MIGRATION_CHECKSUMS`].
pub fn load_migrations(source: &MigrationSource) -> Result<Vec<MigrationFile>> {
    let files = match source {
        MigrationSource::Embedded => embedded_migrations()?,
        MigrationSource::Dir(d) => list_migration_files(d)?,
    };
    check_known_checksums(&files)?;
    Ok(files)
}

/// Target of a `CREATE INDEX CONCURRENTLY` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexTarget {
    pub schema: Option<String>,
    pub name: String,
}

fn strip_leading_sql_comments(stmt: &str) -> &str {
    let mut s = stmt;
    loop {
        s = js_trim_start(s);
        if let Some(rest) = s.strip_prefix("--") {
            s = match rest.find('\n') {
                Some(i) => &rest[i + 1..],
                None => "",
            };
            continue;
        }
        if let Some(rest) = s.strip_prefix("/*") {
            s = match rest.find("*/") {
                Some(i) => &rest[i + 2..],
                None => "",
            };
            continue;
        }
        return s;
    }
}

fn concurrent_index_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^\s*(?i:CREATE)\s+(?:(?i:UNIQUE)\s+)?(?i:INDEX)\s+(?i:CONCURRENTLY)\s+(?:(?i:IF)\s+(?i:NOT)\s+(?i:EXISTS)\s+)?(?:(?:"([^"]+)"|([a-zA-Z_][a-zA-Z0-9_$]*))\s*\.\s*)?(?:"([^"]+)"|([a-zA-Z_][a-zA-Z0-9_$]*))\s+(?i:ON)\b"#,
        )
        .expect("valid regex")
    })
}

fn concurrently_keyword_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(\s*CREATE\s+(?:UNIQUE\s+)?INDEX\s+)CONCURRENTLY\s+")
            .expect("valid regex")
    })
}

/// `parseConcurrentCreateIndex`.
pub fn parse_concurrent_create_index(stmt: &str) -> Option<IndexTarget> {
    let caps = concurrent_index_re().captures(strip_leading_sql_comments(stmt))?;
    let schema = caps
        .get(1)
        .map(|m| m.as_str().to_string())
        .or_else(|| caps.get(2).map(|m| m.as_str().to_lowercase()));
    let name = caps
        .get(3)
        .map(|m| m.as_str().to_string())
        .or_else(|| caps.get(4).map(|m| m.as_str().to_lowercase()))?;
    Some(IndexTarget { schema, name })
}

/// `withoutConcurrently(stmt)`: the same CREATE INDEX built plainly; the keyword is removed from
/// the statement itself, after its leading comments (a comment may say CONCURRENTLY too).
pub fn without_concurrently(stmt: &str) -> String {
    concurrently_keyword_re()
        .replace(strip_leading_sql_comments(stmt), "$1")
        .into_owned()
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

/// Options for [`apply_migrations`] (defaults = Node defaults).
#[derive(Clone, Debug)]
pub struct MigrateOptions {
    pub source: MigrationSource,
    pub lock_scope: LockScope,
    pub max_connect_attempts: u32,
    pub base_delay_ms: u64,
    /// `VM2API_PG_MIGRATION_LOCK_TIMEOUT_MS` (0 disables `lock_timeout`).
    pub lock_timeout_ms: i64,
    pub max_lock_retries: u32,
    pub lock_retry_delay_ms: u64,
}

impl Default for MigrateOptions {
    fn default() -> Self {
        Self {
            source: MigrationSource::from_env(),
            lock_scope: LockScope::Global,
            max_connect_attempts: 10,
            base_delay_ms: 300,
            lock_timeout_ms: crate::config::migration_lock_timeout_ms(&crate::config::ProcessEnv),
            max_lock_retries: DEFAULT_MAX_LOCK_RETRIES,
            lock_retry_delay_ms: DEFAULT_LOCK_RETRY_DELAY_MS,
        }
    }
}

/// `isTransientConnectError`.
fn is_transient_connect_error(e: &StoreError) -> bool {
    if let Some(code) = e.sqlstate() {
        if TRANSIENT_PG_CODES.contains(&code) {
            return true;
        }
    }
    let msg = e.to_string().to_lowercase();
    [
        "starting up",
        "recovery mode",
        "connection terminated",
        "econnrefused",
        "timeout expired",
        "connection refused",
        "timed out",
    ]
    .iter()
    .any(|p| msg.contains(p))
        || matches!(e, StoreError::Io(_))
        || matches!(e, StoreError::Db(err) if err.as_db_error().is_none())
}

/// `connectWithRetry`: one direct session, retried with backoff while PostgreSQL is starting.
async fn connect_with_retry(
    config: &StoreConfig,
    opts: &MigrateOptions,
) -> Result<tokio_postgres::Client> {
    let mut attempt = 1u32;
    loop {
        let res = async {
            let client = crate::pool::connect_direct(config).await?;
            client.simple_query("SELECT 1").await?;
            Ok::<_, StoreError>(client)
        }
        .await;
        match res {
            Ok(c) => return Ok(c),
            Err(e) => {
                if !is_transient_connect_error(&e) || attempt >= opts.max_connect_attempts {
                    return Err(e);
                }
                let delay = (opts.base_delay_ms * 2u64.pow(attempt - 1)).min(5_000);
                tracing::warn!(attempt, delay_ms = delay, error = %e, "postgres not ready for migrations; retrying");
                tokio::time::sleep(Duration::from_millis(delay)).await;
                attempt += 1;
            }
        }
    }
}

/// `lockKeyFor(client, lockScope)`.
async fn lock_key_for(client: &tokio_postgres::Client, scope: LockScope) -> Result<String> {
    if scope != LockScope::Schema {
        return Ok(MIGRATION_LOCK_KEY.to_string());
    }
    let row = client
        .query_one("SELECT current_schema() AS schema", &[])
        .await?;
    let schema: Option<String> = row.get(0);
    Ok(format!(
        "{MIGRATION_LOCK_KEY}:{}",
        schema.unwrap_or_default()
    ))
}

/// `acquireAdvisoryLock`: `pg_try_advisory_lock` polled every 250 ms for 30 s.
async fn acquire_advisory_lock(client: &tokio_postgres::Client, key: &str) -> Result<()> {
    let deadline = Instant::now() + ADVISORY_LOCK_WAIT;
    loop {
        let row = client
            .query_one(
                "SELECT pg_try_advisory_lock(hashtext($1)) AS locked",
                &[&key],
            )
            .await?;
        if row.get::<_, bool>(0) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(StoreError::Migration(
                "timed out waiting for PostgreSQL schema migration advisory lock".to_string(),
            ));
        }
        tokio::time::sleep(ADVISORY_POLL).await;
    }
}

async fn release_advisory_lock(client: &tokio_postgres::Client, key: &str) {
    let _ = client
        .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
        .await;
}

struct IndexValidity {
    exists: bool,
    valid: bool,
}

async fn query_index_validity(
    client: &tokio_postgres::Client,
    target: &IndexTarget,
) -> Result<IndexValidity> {
    let row = match &target.schema {
        Some(schema) => {
            client
                .query_one(
                    "SELECT (SELECT i.indisvalid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_index i ON i.indexrelid = c.oid \
                     WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('i', 'I') LIMIT 1) AS indisvalid",
                    &[schema, &target.name],
                )
                .await?
        }
        None => {
            client
                .query_one(
                    "SELECT (SELECT i.indisvalid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_index i ON i.indexrelid = c.oid \
                     WHERE n.nspname = current_schema() AND c.relname = $1 AND c.relkind IN ('i', 'I') LIMIT 1) AS indisvalid",
                    &[&target.name],
                )
                .await?
        }
    };
    let v: Option<bool> = row.get(0);
    Ok(match v {
        None => IndexValidity {
            exists: false,
            valid: false,
        },
        Some(valid) => IndexValidity {
            exists: true,
            valid,
        },
    })
}

fn backoff(opts: &MigrateOptions, attempt: u32) -> Duration {
    Duration::from_millis(
        (opts.lock_retry_delay_ms * 2u64.pow(attempt.saturating_sub(1))).min(5_000),
    )
}

/// `applyPgMigrations`: apply every pending migration in name order; returns the file names
/// applied.
pub async fn apply_migrations(config: &StoreConfig, opts: &MigrateOptions) -> Result<Vec<String>> {
    apply_migrations_with_clock(config, opts, &SystemClock).await
}

pub async fn apply_migrations_with_clock(
    config: &StoreConfig,
    opts: &MigrateOptions,
    clock: &dyn Clock,
) -> Result<Vec<String>> {
    let files = load_migrations(&opts.source)?;
    let client = connect_with_retry(config, opts).await?;
    let key = lock_key_for(&client, opts.lock_scope).await?;
    acquire_advisory_lock(&client, &key).await?;
    let result = run_locked(&client, &files, opts, clock).await;
    release_advisory_lock(&client, &key).await;
    result
}

/// Stored `version → checksum` (`''` for NULL).
async fn read_ledger(client: &tokio_postgres::Client) -> Result<HashMap<String, String>> {
    let rows = client
        .query("SELECT version, checksum FROM schema_migrations", &[])
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            (
                r.get::<_, String>(0),
                r.get::<_, Option<String>>(1).unwrap_or_default(),
            )
        })
        .collect())
}

fn checksum_mismatch(file: &MigrationFile, stored: &str, canonical: &str) -> StoreError {
    StoreError::Migration(format!(
        "pg migration checksum mismatch for {}: applied={stored} current={canonical}",
        file.name
    ))
}

async fn run_locked(
    client: &tokio_postgres::Client,
    files: &[MigrationFile],
    opts: &MigrateOptions,
    clock: &dyn Clock,
) -> Result<Vec<String>> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (\n        version TEXT PRIMARY KEY,\n        name TEXT,\n        checksum TEXT,\n        applied_at TEXT\n      )",
        )
        .await?;
    // An ordinary numbered migration runs too late: the old version is already in the map.
    if files
        .iter()
        .any(|f| f.name == "058_proxies_retired_for.sql")
    {
        client
            .batch_execute(include_str!(
                "../../../../migrations/compat/proxy_history.sql"
            ))
            .await?;
    }
    let applied = read_ledger(client).await?;

    let mut results = Vec::new();
    for file in files {
        let sql = file.sql.as_str();
        let sums = migration_checksums(sql);
        if let Some(stored) = applied.get(&file.version) {
            if !stored.is_empty() && !sums.variants.contains(stored) {
                return Err(checksum_mismatch(file, stored, &sums.canonical));
            }
            if stored != &sums.canonical {
                client
                    .execute(
                        "UPDATE schema_migrations SET checksum = $1 WHERE version = $2",
                        &[&sums.canonical, &file.version],
                    )
                    .await?;
            }
            continue;
        }
        let applied_at = clock.now_iso();
        if file.name.ends_with("_notx.sql") {
            apply_notx(client, file, &sums.canonical, &applied_at, opts).await?;
        } else {
            apply_tx(client, file, &sums.canonical, &applied_at, opts).await?;
        }
        tracing::info!(migration = %file.name, "applied pg migration");
        results.push(file.name.clone());
    }
    Ok(results)
}

fn failed(file: &MigrationFile, e: &StoreError) -> StoreError {
    StoreError::Migration(format!(
        "pg migration {} failed: {}",
        file.name,
        e.db_message()
    ))
}

const INSERT_LEDGER: &str =
    "INSERT INTO schema_migrations (version, name, checksum, applied_at) VALUES ($1, $2, $3, $4)";

async fn apply_tx(
    client: &tokio_postgres::Client,
    file: &MigrationFile,
    checksum: &str,
    applied_at: &str,
    opts: &MigrateOptions,
) -> Result<()> {
    let mut attempt = 0u32;
    loop {
        client.batch_execute("BEGIN").await?;
        let res: Result<()> = async {
            if opts.lock_timeout_ms > 0 {
                client
                    .batch_execute(&format!(
                        "SET LOCAL lock_timeout = '{}ms'",
                        opts.lock_timeout_ms
                    ))
                    .await?;
            }
            client.batch_execute(&file.sql).await?;
            client
                .execute(
                    INSERT_LEDGER,
                    &[&file.version, &file.name, &checksum, &applied_at],
                )
                .await?;
            client.batch_execute("COMMIT").await?;
            Ok(())
        }
        .await;
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                let _ = client.batch_execute("ROLLBACK").await;
                if opts.lock_timeout_ms > 0
                    && e.is_lock_timeout()
                    && attempt < opts.max_lock_retries
                {
                    attempt += 1;
                    tokio::time::sleep(backoff(opts, attempt)).await;
                    continue;
                }
                return Err(failed(file, &e));
            }
        }
    }
}

async fn apply_notx(
    client: &tokio_postgres::Client,
    file: &MigrationFile,
    checksum: &str,
    applied_at: &str,
    opts: &MigrateOptions,
) -> Result<()> {
    let stmts = split_sql_statements(&file.sql);
    let timeout_disabled = client
        .batch_execute("SET statement_timeout = 0")
        .await
        .is_ok();
    let lock_timeout_set = opts.lock_timeout_ms > 0
        && client
            .batch_execute(&format!("SET lock_timeout = '{}ms'", opts.lock_timeout_ms))
            .await
            .is_ok();
    let res: Result<()> = async {
        for stmt in &stmts {
            let target = parse_concurrent_create_index(stmt);
            let run = match (&target, opts.lock_scope) {
                (Some(_), LockScope::Schema) => without_concurrently(stmt),
                _ => stmt.clone(),
            };
            let mut attempt = 0u32;
            loop {
                if let Some(t) = &target {
                    let before = query_index_validity(client, t).await?;
                    if before.exists && !before.valid {
                        let qualified = match &t.schema {
                            Some(s) => format!("{}.{}", quote_ident(s), quote_ident(&t.name)),
                            None => quote_ident(&t.name),
                        };
                        client
                            .batch_execute(&format!(
                                "DROP INDEX CONCURRENTLY IF EXISTS {qualified}"
                            ))
                            .await?;
                    }
                }
                match client.batch_execute(&run).await {
                    Ok(()) => break,
                    Err(err) => {
                        let e = StoreError::Db(err);
                        if opts.lock_timeout_ms > 0
                            && e.is_lock_timeout()
                            && attempt < opts.max_lock_retries
                        {
                            attempt += 1;
                            tokio::time::sleep(backoff(opts, attempt)).await;
                            continue;
                        }
                        return Err(failed(file, &e));
                    }
                }
            }
            if let Some(t) = &target {
                let after = query_index_validity(client, t).await?;
                if !after.exists || !after.valid {
                    return Err(StoreError::Migration(format!(
                        "pg migration {} left concurrent index {} invalid (exists={}, valid={})",
                        file.name, t.name, after.exists, after.valid
                    )));
                }
            }
        }
        client
            .execute(
                INSERT_LEDGER,
                &[&file.version, &file.name, &checksum, &applied_at],
            )
            .await?;
        Ok(())
    }
    .await;
    if lock_timeout_set {
        let _ = client.batch_execute("RESET lock_timeout").await;
    }
    if timeout_disabled {
        let _ = client.batch_execute("RESET statement_timeout").await;
    }
    res
}

/// Read-only verification (no DDL): which files are pending and whether stored checksums match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    pub verified: usize,
    pub pending: Vec<String>,
    pub non_canonical: Vec<String>,
}

/// Standby check: wait for the same advisory lock as [`apply_migrations`] (so a leader or Node
/// migrating right now finishes first), read the ledger, release. Fails on a checksum mismatch or
/// a registered checksum that does not match the embedded set; never writes.
pub async fn verify_migrations(
    config: &StoreConfig,
    opts: &MigrateOptions,
) -> Result<VerifyReport> {
    let files = load_migrations(&opts.source)?;
    let client = connect_with_retry(config, opts).await?;
    let key = lock_key_for(&client, opts.lock_scope).await?;
    acquire_advisory_lock(&client, &key).await?;
    let result = verify_locked(&client, files).await;
    release_advisory_lock(&client, &key).await;
    result
}

async fn verify_locked(
    client: &tokio_postgres::Client,
    files: Vec<MigrationFile>,
) -> Result<VerifyReport> {
    let exists: bool = client
        .query_one("SELECT to_regclass('schema_migrations') IS NOT NULL", &[])
        .await?
        .get(0);
    let mut report = VerifyReport::default();
    if !exists {
        report.pending = files.into_iter().map(|f| f.name).collect();
        return Ok(report);
    }
    let applied = read_ledger(client).await?;
    for f in files {
        let sums = migration_checksums(&f.sql);
        match applied.get(&f.version) {
            None => report.pending.push(f.name),
            Some(stored) => {
                if !stored.is_empty() && !sums.variants.contains(stored) {
                    return Err(checksum_mismatch(&f, stored, &sums.canonical));
                }
                if stored != &sums.canonical {
                    report.non_canonical.push(f.name);
                }
                report.verified += 1;
            }
        }
    }
    Ok(report)
}

#[tokio::test]
async fn gateway_verifies_full_scheduler_ledger() {
    let Some(url) = gateway_store::test_pg_url() else {
        return;
    };
    let (client, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../migrations");
    let files = embedded_migrations().unwrap();
    assert_eq!(files, list_migration_files(&dir).unwrap());
    let opts = MigrateOptions {
        lock_scope: LockScope::Schema,
        ..Default::default()
    };
    // dev shipped 055 while 050–054 were reserved for the seat branch.
    let dev: Vec<_> = files
        .iter()
        .filter(|file| file.version.as_str() <= "049" || file.version == "055")
        .cloned()
        .collect();
    let prefixes = std::iter::once(0)
        .chain(41..=files.len())
        .map(|n| &files[..n])
        .chain(std::iter::once(dev.as_slice()));
    for (prefix, initial) in prefixes.enumerate() {
        let schema = format!("seat_{}_{}", std::process::id(), prefix);
        client
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; SET search_path TO {schema}"
            ))
            .await
            .unwrap();
        run_locked(&client, initial, &opts, &SystemClock)
            .await
            .unwrap();
        let added = run_locked(&client, &files, &opts, &SystemClock)
            .await
            .unwrap();
        let repeated = run_locked(&client, &files, &opts, &SystemClock)
            .await
            .unwrap();
        let result = gateway_store::verify_pg_schema_migrations(&client, &dir, false).await;
        client
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        assert_eq!(added.len(), files.len() - initial.len());
        assert!(repeated.is_empty());
        let report = result.unwrap();
        assert_eq!(report.verified, files.len());
        assert!(report.pending_files.is_empty());
    }
}
