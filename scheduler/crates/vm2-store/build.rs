//! Keeps the embedded migration list (`src/embedded_migrations.rs`) and the single SQL source
//! (`src/lib/db/pg/pg-migrations/`, `/^\d+.*\.sql$/` like `listPgMigrationFiles`) identical: a file
//! added there but not registered here (or registered with another path) fails the build.

use std::collections::BTreeSet;
use std::path::Path;

const MIGRATIONS_DIR: &str = "../../../src/lib/db/pg/pg-migrations";
const LIST: &str = "src/embedded_migrations.rs";
const INCLUDE_PREFIX: &str = "../../../../src/lib/db/pg/pg-migrations/";

fn is_migration_name(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_digit()) && name.ends_with(".sql")
}

fn main() {
    println!("cargo:rerun-if-changed={MIGRATIONS_DIR}");
    println!("cargo:rerun-if-changed={LIST}");

    let dir = Path::new(MIGRATIONS_DIR);
    let on_disk: BTreeSet<String> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("cannot read {}: {e}", dir.display()))
        .map(|e| {
            e.expect("readable dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|n| is_migration_name(n))
        .collect();

    let list = std::fs::read_to_string(LIST).unwrap_or_else(|e| panic!("cannot read {LIST}: {e}"));
    let mut registered = BTreeSet::new();
    for line in list.lines().map(str::trim).filter(|l| l.starts_with("(\"")) {
        let name = line[2..].split('"').next().unwrap_or_default().to_string();
        let expected = format!("include_str!(\"{INCLUDE_PREFIX}{name}\")");
        assert!(
            line.contains(&expected),
            "{LIST}: entry {name} must be embedded with {expected}"
        );
        assert!(
            registered.insert(name.clone()),
            "{LIST}: duplicate entry {name}"
        );
    }

    let missing: Vec<_> = on_disk.difference(&registered).collect();
    let stale: Vec<_> = registered.difference(&on_disk).collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "{LIST} is out of sync with {MIGRATIONS_DIR}: not registered {missing:?}, no such file {stale:?}"
    );
}
