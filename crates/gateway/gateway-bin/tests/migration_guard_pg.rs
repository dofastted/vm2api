//! `kin-gateway migration-guard` against a live PostgreSQL: the exit code is what `bg-deploy.sh`
//! reads to choose between a blue/green switch (0) and a stop-the-service restart (3).

use gateway_store::build_pg_pool;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn test_pg_url() -> Option<String> {
    ["TEST_PG_URL", "VM2API_TEST_PG_URL"].iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    })
}

/// A schema holding `api_keys` with 15 rows, and a project root for the migration files.
struct Fixture {
    base_url: String,
    schema: String,
    url: String,
    root: PathBuf,
}

impl Fixture {
    async fn open(base_url: String) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(1);
        let unique = format!(
            "{}_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let schema = format!("guard_{unique}");
        let admin = build_pg_pool(&base_url, 1).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!(
                "CREATE SCHEMA \"{schema}\"; \
                 CREATE TABLE \"{schema}\".api_keys (id TEXT PRIMARY KEY); \
                 INSERT INTO \"{schema}\".api_keys SELECT 'k' || i FROM generate_series(1, 15) i"
            ))
            .await
            .expect("create guard schema");
        drop(client);
        admin.close();

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        let root = std::env::temp_dir().join(format!("vm2api-guard-{unique}"));
        fs::create_dir_all(root.join("migrations")).expect("create migration dir");
        Self {
            base_url,
            schema,
            url,
            root,
        }
    }

    fn guard(&self, name: &str, sql: &str, index_max_rows: &str) -> (i32, Value) {
        fs::write(self.root.join("migrations").join(name), sql).expect("write migration");
        let out = Command::new(env!("CARGO_BIN_EXE_kin-gateway"))
            .args(["migration-guard", name])
            .env_clear()
            .env("BG_PROJECT_ROOT", &self.root)
            .env("DATABASE_URL", &self.url)
            .env("BG_MIGRATION_INDEX_MAX_ROWS", index_max_rows)
            .output()
            .expect("run migration-guard");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let verdict = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
            panic!(
                "guard output is not JSON ({e}): {stdout}{}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().expect("exit code"), verdict)
    }

    async fn close(self) {
        let _ = fs::remove_dir_all(&self.root);
        let admin = build_pg_pool(&self.base_url, 1).expect("build admin pg pool");
        let client = admin.get().await.expect("connect admin pg");
        client
            .batch_execute(&format!("DROP SCHEMA \"{}\" CASCADE", self.schema))
            .await
            .expect("drop guard schema");
        drop(client);
        admin.close();
    }
}

#[tokio::test]
async fn migration_guard_separates_blue_green_from_downtime_on_live_postgres() {
    let Some(base_url) = test_pg_url() else {
        eprintln!("skipped: TEST_PG_URL is not set");
        return;
    };
    let pg = Fixture::open(base_url).await;

    let additive = "ALTER TABLE api_keys ADD COLUMN IF NOT EXISTS note TEXT NOT NULL DEFAULT '';\n\
                    CREATE INDEX idx_guard_note ON api_keys (note);\n";
    let (code, verdict) = pg.guard("900_add.sql", additive, "50");
    assert_eq!(code, 0, "blue/green: {verdict}");
    assert_eq!(verdict["additive"], true, "{verdict}");

    // Same file, but the table is now over the index limit.
    let (code, verdict) = pg.guard("900_add.sql", additive, "5");
    assert_eq!(code, 3, "over the row limit: {verdict}");
    assert!(
        verdict["reasons"][0]
            .as_str()
            .is_some_and(|r| r.contains("more than 5 rows")),
        "{verdict}"
    );

    let (code, verdict) = pg.guard(
        "901_drop.sql",
        "ALTER TABLE api_keys DROP COLUMN id;\n",
        "50",
    );
    assert_eq!(code, 3, "destructive DDL needs downtime: {verdict}");

    // IF NOT EXISTS on a table the database already has must not make it count as new.
    let (code, verdict) = pg.guard(
        "902_unique.sql",
        "CREATE TABLE IF NOT EXISTS api_keys (id TEXT PRIMARY KEY);\n\
         CREATE UNIQUE INDEX idx_guard_u ON api_keys (id);\n",
        "50",
    );
    assert_eq!(code, 3, "unique index on an existing table: {verdict}");

    let (code, verdict) = pg.guard(
        "903_new.sql",
        "CREATE TABLE IF NOT EXISTS brand_new (id TEXT PRIMARY KEY, n INTEGER);\n\
         CREATE UNIQUE INDEX idx_guard_new ON brand_new (n);\n",
        "0",
    );
    assert_eq!(code, 0, "a table this batch creates is free: {verdict}");

    let (code, verdict) = pg.guard("900_add.sql", additive, "abc");
    assert_eq!(code, 1, "a bad limit fails closed: {verdict}");

    pg.close().await;
}
