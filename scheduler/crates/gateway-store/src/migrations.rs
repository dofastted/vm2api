use crate::crypto::sha256_hex;
use crate::error::StoreError;
use rusqlite::Connection;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

/// Historical SQLite migration 001 checksums accepted by `src/lib/db/database.mjs`.
pub const HISTORICAL_001_PROXY_CHECKSUMS: &[&str] = &[
    "376c686118bbd8aaa6db6ea13fb2ff0afecc0c7464bc3d668743a55c9ccafdde",
    "d6769ea311718b5af91e47295f97c3bf2722ece6d26acee7e89df84b88599ae2",
];

#[derive(Clone, Debug)]
pub struct MigrationChecksums {
    pub canonical: String,
    pub variants: HashSet<String>,
}

/// Compute LF-canonical SHA-256 plus raw and CRLF variants, matching
/// `src/lib/db/database.mjs` and `src/lib/db/pg/migrations-runner.mjs`.
pub fn migration_checksums(sql: &str) -> MigrationChecksums {
    let lf = sql.replace("\r\n", "\n");
    let crlf = lf.replace('\n', "\r\n");
    let canonical = sha256_hex(lf.as_bytes());
    let mut variants = HashSet::with_capacity(3);
    variants.insert(sha256_hex(sql.as_bytes()));
    variants.insert(canonical.clone());
    variants.insert(sha256_hex(crlf.as_bytes()));
    MigrationChecksums {
        canonical,
        variants,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct MigrationVerificationReport {
    pub verified: usize,
    pub normalized_checksums: usize,
    pub pending_files: Vec<String>,
}

fn collect_migration_files(dir: &Path) -> Result<Vec<(String, String)>, StoreError> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !file_name.ends_with(".sql") {
            continue;
        }
        let first_char = file_name.chars().next();
        if !matches!(first_char, Some(c) if c.is_ascii_digit()) {
            continue;
        }
        let version = file_name
            .split('_')
            .next()
            .unwrap_or(&file_name)
            .to_string();
        entries.push((version, file_name));
    }
    entries.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(entries)
}

/// Verify `schema_migrations` checksums in SQLite against `migrations_dir` using
/// LF-canonical SHA-256 (accepting raw/CRLF variants and normalizing stored
/// checksums to LF-canonical when `normalize_stored` is true).
pub fn verify_sqlite_schema_migrations(
    conn: &Connection,
    migrations_dir: &Path,
    normalize_stored: bool,
) -> Result<MigrationVerificationReport, StoreError> {
    let table_exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let files = collect_migration_files(migrations_dir)?;
    if table_exists == 0 {
        return Ok(MigrationVerificationReport {
            verified: 0,
            normalized_checksums: 0,
            pending_files: files.into_iter().map(|(_, f)| f).collect(),
        });
    }

    let mut stmt = conn
        .prepare("SELECT version, checksum FROM schema_migrations")
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })
        .map_err(|e| StoreError::Database(e.to_string()))?;

    let mut applied = BTreeMap::new();
    for row in rows {
        let (ver, sum) = row.map_err(|e| StoreError::Database(e.to_string()))?;
        applied.insert(ver, sum);
    }

    let mut report = MigrationVerificationReport::default();
    for (version, file) in files {
        let sql = fs::read_to_string(migrations_dir.join(&file))?;
        let checksums = migration_checksums(&sql);
        let Some(stored) = applied.get(&version) else {
            report.pending_files.push(file);
            continue;
        };
        let historical_ok = version == "001"
            && HISTORICAL_001_PROXY_CHECKSUMS
                .iter()
                .any(|h| *h == stored.as_str());
        if !stored.is_empty() && !checksums.variants.contains(stored) && !historical_ok {
            return Err(StoreError::Database(format!(
                "migration checksum mismatch for {file}: applied={stored} current={}",
                checksums.canonical
            )));
        }
        if normalize_stored && stored != &checksums.canonical && !historical_ok {
            conn.execute(
                "UPDATE schema_migrations SET checksum = ?1 WHERE version = ?2",
                rusqlite::params![checksums.canonical, version],
            )
            .map_err(|e| StoreError::Database(e.to_string()))?;
            report.normalized_checksums += 1;
        }
        report.verified += 1;
    }

    Ok(report)
}

/// Verify `schema_migrations` checksums in PostgreSQL against `migrations_dir`
/// using LF-canonical SHA-256 (matching `src/lib/db/pg/migrations-runner.mjs`).
pub async fn verify_pg_schema_migrations(
    client: &tokio_postgres::Client,
    migrations_dir: &Path,
    normalize_stored: bool,
) -> Result<MigrationVerificationReport, StoreError> {
    let files = collect_migration_files(migrations_dir)?;
    let exists_row = client
        .query_one(
            "SELECT to_regclass('public.schema_migrations') IS NOT NULL AS exists",
            &[],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let table_exists: bool = exists_row.get(0);
    if !table_exists {
        return Ok(MigrationVerificationReport {
            verified: 0,
            normalized_checksums: 0,
            pending_files: files.into_iter().map(|(_, f)| f).collect(),
        });
    }

    let rows = client
        .query("SELECT version, checksum FROM schema_migrations", &[])
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?;
    let mut applied = BTreeMap::new();
    for row in rows {
        let ver: String = row.get(0);
        let sum: Option<String> = row.get(1);
        applied.insert(ver, sum.unwrap_or_default());
    }

    let mut report = MigrationVerificationReport::default();
    for (version, file) in files {
        let sql = fs::read_to_string(migrations_dir.join(&file))?;
        let checksums = migration_checksums(&sql);
        let Some(stored) = applied.get(&version) else {
            report.pending_files.push(file);
            continue;
        };
        if !stored.is_empty() && !checksums.variants.contains(stored) {
            return Err(StoreError::Database(format!(
                "pg migration checksum mismatch for {file}: applied={stored} current={}",
                checksums.canonical
            )));
        }
        if normalize_stored && stored != &checksums.canonical {
            client
                .execute(
                    "UPDATE schema_migrations SET checksum = $1 WHERE version = $2",
                    &[&checksums.canonical, &version],
                )
                .await
                .map_err(|e| StoreError::Database(e.to_string()))?;
            report.normalized_checksums += 1;
        }
        report.verified += 1;
    }

    Ok(report)
}
