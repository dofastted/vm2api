use crate::crypto::sha256_hex;
use crate::error::StoreError;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

/// Canonical LF SHA-256 for additive PG18 migration `037_client_policy_and_device_cooldowns.sql`
/// (matches `src/lib/db/pg/migrations-runner.mjs`; preserves `jev_usage_totals(period)` PK).
pub const MIGRATION_037_VERSION: &str = "037";
pub const MIGRATION_037_FILE: &str = "037_client_policy_and_device_cooldowns.sql";
pub const MIGRATION_037_SHA256: &str =
    "a73c0ff8055cd590a2841cf4e26c8876a22c3a22780abec37515ccd9b13197a1";

/// Registered PG18 migration checksums (`(version, filename, lf_canonical_sha256)`).
pub const KNOWN_PG_MIGRATION_CHECKSUMS: &[(&str, &str, &str)] = &[(
    MIGRATION_037_VERSION,
    MIGRATION_037_FILE,
    MIGRATION_037_SHA256,
)];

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
            "SELECT to_regclass('schema_migrations') IS NOT NULL AS exists",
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
        if let Some((_, _, expected)) = KNOWN_PG_MIGRATION_CHECKSUMS
            .iter()
            .find(|(ver, name, _)| *ver == version.as_str() && *name == file.as_str())
        {
            if checksums.canonical != *expected {
                return Err(StoreError::Database(format!(
                    "pg migration {file} does not match registered checksum: expected={expected} current={}",
                    checksums.canonical
                )));
            }
        }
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
