//! Native port of `deploy/bluegreen/migration-guard.mjs`.
//!
//! Classifies added PostgreSQL 18 migration SQL files as additive-only (`exit 0`) or requiring a
//! downtime restart (`exit 3`), querying `pg_class` / bounded `COUNT(*)` over PG18 when needed.
//! On any configuration or query failure prints `{ additive: false, error }` and exits `1`.

use gateway_store::{
    SQLITE_REMOVED_ERROR, StoreConfig, resolve_pg_connect_timeout_ms_from_env,
    resolve_pg_database_url_from_lookup,
};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;

pub const DEFAULT_INDEX_MAX_ROWS: i64 = 100_000;
const MAX_SAFE_INT_MINUS_ONE: i64 = 9_007_199_254_740_990;

const IDENT_PAT: &str = r#"(?:"(?:[^"]|"")+"|`[^`]+`|\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_$]*)"#;

struct GuardRegexes {
    ident_end: Regex,
    dollar_tag: Regex,
    create_table: Regex,
    as_select: Regex,
    add_column: Regex,
    bad_add_keyword: Regex,
    single_quoted: Regex,
    bad_col_constraint: Regex,
    parens: Regex,
    has_default: Regex,
    literal_default: Regex,
    not_null: Regex,
    default_null: Regex,
    create_index: Regex,
}

fn regexes() -> &'static GuardRegexes {
    static RE: OnceLock<GuardRegexes> = OnceLock::new();
    RE.get_or_init(|| {
        let qname = format!(r#"(?:{IDENT_PAT}\s*\.\s*)?{IDENT_PAT}"#);
        GuardRegexes {
            ident_end: Regex::new(&format!(r#"{IDENT_PAT}$"#)).expect("valid ident_end regex"),
            dollar_tag: Regex::new(r#"^\$[A-Za-z_0-9]*\$"#).expect("valid dollar_tag regex"),
            create_table: Regex::new(&format!(
                r#"(?i)^CREATE TABLE (?:IF NOT EXISTS )?({qname}) ?\("#
            ))
            .expect("valid create_table regex"),
            as_select: Regex::new(r#"(?i)\bAS\s+SELECT\b"#).expect("valid as_select regex"),
            add_column: Regex::new(&format!(
                r#"(?i)^ALTER TABLE ({qname}) ADD (?:COLUMN )?(?:IF NOT EXISTS )?({IDENT_PAT})(?: (.*))?$"#
            ))
            .expect("valid add_column regex"),
            bad_add_keyword: Regex::new(r#"(?i)^(?:CONSTRAINT|PRIMARY|UNIQUE|CHECK|FOREIGN)$"#)
                .expect("valid bad_add_keyword regex"),
            single_quoted: Regex::new(r#"'(?:[^']|'')*'"#).expect("valid single_quoted regex"),
            bad_col_constraint: Regex::new(
                r#"(?i)\b(PRIMARY|UNIQUE|CHECK|REFERENCES|GENERATED|COLLATE|AS)\b"#,
            )
            .expect("valid bad_col_constraint regex"),
            parens: Regex::new(r#"\([^()]*\)"#).expect("valid parens regex"),
            has_default: Regex::new(r#"(?i)\bDEFAULT\b"#).expect("valid has_default regex"),
            literal_default: Regex::new(
                r#"(?i)\bDEFAULT\s+(?:'(?:[^']|'')*'|[+-]?\d+(?:\.\d+)?|NULL|TRUE|FALSE)(?:::[A-Za-z_][A-Za-z0-9_$]*(?:\[\])?)?(?:\s|$)"#,
            )
            .expect("valid literal_default regex"),
            not_null: Regex::new(r#"(?i)\bNOT\s+NULL\b"#).expect("valid not_null regex"),
            default_null: Regex::new(r#"(?i)\bDEFAULT\s+NULL(?:\s|$|::)"#)
                .expect("valid default_null regex"),
            create_index: Regex::new(&format!(
                r#"(?i)^CREATE (UNIQUE )?INDEX (CONCURRENTLY )?(?:IF NOT EXISTS )?{qname} ON ({qname}) ?(?:USING [A-Za-z_][A-Za-z0-9_$]* )?\("#
            ))
            .expect("valid create_index regex"),
        }
    })
}

pub fn run(args: &[String]) -> i32 {
    match run_inner(args) {
        Ok((verdict, additive)) => {
            println!("{verdict}");
            if additive { 0 } else { 3 }
        }
        Err(err) => {
            println!("{}", json!({ "additive": false, "error": err }));
            1
        }
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip quotes and schema prefix, lowercasing the identifier.
pub fn normalize_ident(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(m) = regexes().ident_end.find(trimmed) else {
        return trimmed.to_lowercase();
    };
    let last = m.as_str();
    let unquoted = if (last.starts_with('"') && last.ends_with('"'))
        || (last.starts_with('`') && last.ends_with('`'))
        || (last.starts_with('[') && last.ends_with(']'))
    {
        if last.len() >= 2 {
            last[1..last.len() - 1].replace("\"\"", "\"")
        } else {
            last.to_string()
        }
    } else {
        last.to_string()
    };
    unquoted.to_lowercase()
}

/// Strip SQL comments and split on semicolons while skipping `'...'`, `"..."`, `` `...` ``,
/// and PostgreSQL `$tag$...$tag$` dollar-quoted blocks.
pub fn split_statements(sql: &str) -> Vec<String> {
    let re = regexes();
    let bytes = sql.as_bytes();
    let n = bytes.len();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        if b == b'$' {
            if let Some(m) = re.dollar_tag.find(&sql[i..]) {
                let tag = m.as_str();
                let search_from = i + tag.len();
                let next = match sql[search_from..].find(tag) {
                    Some(rel) => search_from + rel + tag.len(),
                    None => n,
                };
                cur.push_str(&sql[i..next]);
                i = next;
                continue;
            }
        }
        if matches!(b, b'\'' | b'"' | b'`') {
            let q = b;
            let mut j = i + 1;
            while j < n {
                if bytes[j] == q {
                    if j + 1 < n && bytes[j + 1] == q {
                        j += 2;
                        continue;
                    }
                    break;
                }
                j += 1;
            }
            let end = (j + 1).min(n);
            cur.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if b == b'-' && i + 1 < n && bytes[i + 1] == b'-' {
            i = match sql[i..].find('\n') {
                Some(rel) => i + rel,
                None => n,
            };
            cur.push(' ');
            continue;
        }
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            i = match sql[i + 2..].find("*/") {
                Some(rel) => i + 2 + rel + 2,
                None => n,
            };
            cur.push(' ');
            continue;
        }
        if b == b';' {
            let stmt = collapse_ws(&cur);
            if !stmt.is_empty() {
                out.push(stmt);
            }
            cur.clear();
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().expect("valid utf-8 boundary");
        cur.push(ch);
        i += ch.len_utf8();
    }
    let tail = collapse_ws(&cur);
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

enum StmtKind {
    CreateTable {
        table: String,
    },
    AddColumn {
        table: String,
    },
    CreateIndex {
        table: String,
        unique: bool,
        concurrently: bool,
    },
    Unsafe {
        reason: String,
    },
}

impl StmtKind {
    fn table(&self) -> Option<&str> {
        match self {
            Self::CreateTable { table }
            | Self::AddColumn { table }
            | Self::CreateIndex { table, .. } => Some(table.as_str()),
            Self::Unsafe { .. } => None,
        }
    }
}

fn classify_statement(stmt: &str) -> StmtKind {
    let re = regexes();
    let s = collapse_ws(stmt);

    if let Some(caps) = re.create_table.captures(&s) {
        if re.as_select.is_match(&s) {
            return StmtKind::Unsafe {
                reason: "CREATE TABLE … AS SELECT".into(),
            };
        }
        return StmtKind::CreateTable {
            table: normalize_ident(&caps[1]),
        };
    }

    if let Some(caps) = re.add_column.captures(&s) {
        let col = &caps[2];
        if re.bad_add_keyword.is_match(col) {
            return StmtKind::Unsafe {
                reason: format!("ADD {}", col.to_ascii_uppercase()),
            };
        }
        let def = caps.get(3).map_or("", |m| m.as_str());
        let def_no_strings = re.single_quoted.replace_all(def, "''");
        if let Some(bad) = re.bad_col_constraint.captures(&def_no_strings) {
            return StmtKind::Unsafe {
                reason: format!("ADD COLUMN with {}", bad[1].to_ascii_uppercase()),
            };
        }
        let def_no_parens = re.parens.replace_all(&def_no_strings, "");
        if def_no_parens.contains(',') {
            return StmtKind::Unsafe {
                reason: "multi-action ALTER TABLE is not allowed".into(),
            };
        }
        let has_default = re.has_default.is_match(&def_no_strings);
        if has_default && !re.literal_default.is_match(def) {
            return StmtKind::Unsafe {
                reason: "ADD COLUMN with non-constant DEFAULT".into(),
            };
        }
        if re.not_null.is_match(&def_no_strings) {
            if !has_default {
                return StmtKind::Unsafe {
                    reason: "ADD COLUMN NOT NULL without DEFAULT".into(),
                };
            }
            if re.default_null.is_match(&def_no_strings) {
                return StmtKind::Unsafe {
                    reason: "ADD COLUMN NOT NULL with DEFAULT NULL".into(),
                };
            }
        }
        return StmtKind::AddColumn {
            table: normalize_ident(&caps[1]),
        };
    }

    if let Some(caps) = re.create_index.captures(&s) {
        return StmtKind::CreateIndex {
            table: normalize_ident(&caps[3]),
            unique: caps.get(1).is_some(),
            concurrently: caps.get(2).is_some(),
        };
    }

    let preview: String = s.chars().take(80).collect();
    StmtKind::Unsafe {
        reason: format!("statement not allowed: {preview}"),
    }
}

fn parse_index_max_rows() -> Result<i64, String> {
    let raw = match std::env::var("BG_MIGRATION_INDEX_MAX_ROWS") {
        Ok(v) if !v.is_empty() => v,
        _ => return Ok(DEFAULT_INDEX_MAX_ROWS),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid BG_MIGRATION_INDEX_MAX_ROWS: {raw}"));
    }
    let parsed = trimmed
        .parse::<i64>()
        .map_err(|_| format!("invalid BG_MIGRATION_INDEX_MAX_ROWS: {raw}"))?;
    if !(0..=MAX_SAFE_INT_MINUS_ONE).contains(&parsed) {
        return Err(format!("invalid BG_MIGRATION_INDEX_MAX_ROWS: {raw}"));
    }
    Ok(parsed)
}

fn resolve_engine_compat() -> Result<&'static str, String> {
    let raw = std::env::var("VM2API_DB_DRIVER")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var("DB_DRIVER").ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "postgres".to_string());
    let lower = raw.trim().to_ascii_lowercase();
    if lower == "sqlite" || lower == "sqlite3" {
        return Err(SQLITE_REMOVED_ERROR.to_string());
    }
    Ok("postgres")
}

fn resolve_pg_database_url_compat() -> Option<String> {
    resolve_pg_database_url_from_lookup(|key| {
        let direct = std::env::var(key).ok().filter(|v| !v.trim().is_empty());
        if direct.is_some() {
            return direct;
        }
        let fallback_keys: &[&str] = match key {
            "DATABASE_URL" => &["KIN_DATABASE_URL", "KIN_PG_URL"],
            "DATABASE_HOST" => &["KIN_PG_HOST"],
            "DATABASE_PORT" => &["KIN_PG_PORT"],
            "DATABASE_USER" => &["KIN_PG_USER"],
            "DATABASE_PASSWORD" => &["KIN_PG_PASSWORD"],
            "DATABASE_DBNAME" => &["KIN_PG_DATABASE"],
            "DATABASE_SSLMODE" => &["KIN_PG_SSLMODE"],
            "DATABASE_SSLROOTCERT" => &["KIN_PG_SSLROOTCERT"],
            _ => &[],
        };
        for fk in fallback_keys {
            if let Ok(val) = std::env::var(fk) {
                if !val.trim().is_empty() {
                    return Some(val);
                }
            }
        }
        None
    })
}

fn is_migration_filename(name: &str) -> bool {
    name.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && name.ends_with(".sql")
        && !name.contains('\n')
        && !name.contains('\r')
}

struct MigrationFile {
    name: String,
    sql: String,
}

struct PgInspector {
    existing: HashSet<String>,
    row_counts: HashMap<String, i64>,
}

impl PgInspector {
    fn table_exists(&self, table: &str) -> bool {
        self.existing.contains(table)
    }

    fn row_count(&self, table: &str) -> i64 {
        self.row_counts.get(table).copied().unwrap_or(0)
    }
}

async fn inspect_pg_tables(tables: &[String], index_max_rows: i64) -> Result<PgInspector, String> {
    let url = resolve_pg_database_url_compat()
        .ok_or_else(|| "postgres connection is not configured for migration guard".to_string())?;
    let store_cfg = StoreConfig {
        database_url: Some(url),
        pg_connect_timeout_ms: resolve_pg_connect_timeout_ms_from_env(),
        ..StoreConfig::default()
    };
    let client = vm2_store::pool::connect_direct(&store_cfg)
        .await
        .map_err(|e| e.to_string())?;

    let mut existing = HashSet::new();
    let mut row_counts = HashMap::new();
    if !tables.is_empty() {
        let rows = client
            .query(
                "SELECT c.relname, c.reltuples::bigint AS est_rows \
                 FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() \
                   AND c.relkind IN ('r', 'p') \
                   AND lower(c.relname) = ANY($1::text[])",
                &[&tables],
            )
            .await
            .map_err(|e| e.to_string())?;

        for row in rows {
            let relname: String = row.get(0);
            let est_rows: i64 = row.get(1);
            let key = relname.to_lowercase();
            existing.insert(key.clone());
            if est_rows > 0 && est_rows > index_max_rows.saturating_mul(2) {
                row_counts.insert(key, est_rows);
            } else {
                let ident = format!("\"{}\"", relname.replace('"', "\"\""));
                let limit = index_max_rows + 1;
                let exact_sql = format!(
                    "SELECT COUNT(*)::bigint AS n FROM (SELECT 1 FROM {ident} LIMIT $1) sub"
                );
                let exact_row = client
                    .query_one(&exact_sql, &[&limit])
                    .await
                    .map_err(|e| e.to_string())?;
                let exact_n: i64 = exact_row.get(0);
                row_counts.insert(key, exact_n);
            }
        }
    }

    Ok(PgInspector {
        existing,
        row_counts,
    })
}

fn collect_tables_from_files(files: &[MigrationFile]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tables = Vec::new();
    for file in files {
        for stmt in split_statements(&file.sql) {
            if let Some(table) = classify_statement(&stmt).table() {
                if seen.insert(table.to_string()) {
                    tables.push(table.to_string());
                }
            }
        }
    }
    tables
}

fn run_inner(args: &[String]) -> Result<(Value, bool), String> {
    let root = PathBuf::from(
        std::env::var("BG_PROJECT_ROOT")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/opt/vm2api".to_string()),
    );
    let index_max_rows = parse_index_max_rows()?;
    let engine = resolve_engine_compat()?;

    let root_mig_dir = root.join("migrations");
    let mig_dir = if root_mig_dir.exists() {
        root_mig_dir
    } else {
        root.join("src/lib/db/pg/pg-migrations")
    };

    let names: Vec<String> = args
        .iter()
        .filter(|n| is_migration_filename(n))
        .cloned()
        .collect();
    let mut files = Vec::new();
    for name in &names {
        let p = mig_dir.join(name);
        if p.exists() {
            let sql = fs::read_to_string(&p).map_err(|e| e.to_string())?;
            files.push(MigrationFile {
                name: name.clone(),
                sql,
            });
        }
    }
    let ignored: Vec<String> = names
        .iter()
        .filter(|n| !files.iter().any(|f| &f.name == *n))
        .cloned()
        .collect();

    let inspector = if !files.is_empty() {
        let tables = collect_tables_from_files(&files);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Some(rt.block_on(inspect_pg_tables(&tables, index_max_rows))?)
    } else {
        None
    };

    let mut created = HashSet::new();
    let mut counted: HashMap<String, i64> = HashMap::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut report: Vec<Value> = Vec::new();

    for file in &files {
        let mut file_reasons: Vec<String> = Vec::new();
        let is_no_tx = file.name.ends_with("_notx.sql");
        for stmt in split_statements(&file.sql) {
            match classify_statement(&stmt) {
                StmtKind::Unsafe { reason } => {
                    file_reasons.push(reason);
                }
                StmtKind::CreateTable { table } => {
                    let exists = inspector
                        .as_ref()
                        .is_none_or(|ins| ins.table_exists(&table));
                    if !created.contains(&table) && !exists {
                        created.insert(table);
                    }
                }
                StmtKind::AddColumn { .. } => {}
                StmtKind::CreateIndex {
                    table,
                    unique,
                    concurrently,
                } => {
                    if concurrently {
                        if !is_no_tx {
                            file_reasons.push(format!(
                                "CREATE INDEX CONCURRENTLY on {table} must live in a *_notx.sql migration"
                            ));
                            continue;
                        }
                        if unique && !created.contains(&table) {
                            file_reasons.push(format!("UNIQUE INDEX on existing table {table}"));
                            continue;
                        }
                        continue;
                    }
                    if created.contains(&table) {
                        continue;
                    }
                    if unique {
                        file_reasons.push(format!("UNIQUE INDEX on existing table {table}"));
                        continue;
                    }
                    let n = *counted.entry(table.clone()).or_insert_with(|| {
                        inspector
                            .as_ref()
                            .map_or(i64::MAX, |ins| ins.row_count(&table))
                    });
                    if n > index_max_rows {
                        file_reasons.push(format!(
                            "non-concurrent INDEX on {table} with more than {index_max_rows} rows (use *_notx.sql + CREATE INDEX CONCURRENTLY)"
                        ));
                    }
                }
            }
        }
        for r in &file_reasons {
            reasons.push(format!("{}: {r}", file.name));
        }
        report.push(json!({
            "name": file.name,
            "additive": file_reasons.is_empty(),
            "reasons": file_reasons,
        }));
    }

    let additive = reasons.is_empty();
    let verdict = json!({
        "additive": additive,
        "engine": engine,
        "reasons": reasons,
        "files": report,
        "ignored": ignored,
    });
    Ok((verdict, additive))
}
