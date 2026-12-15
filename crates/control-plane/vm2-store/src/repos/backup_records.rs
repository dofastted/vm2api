//! `backup_records`: ledger of local backup archives. Port of `src/lib/db/repos/backup-repo.mjs`
//! (async paths). Records are `{ ...row, size_bytes, db_bytes, includes }` JSON objects.

use super::{Committed, committed, committed_if, row_json, text_param};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::to_number;
use serde_json::{Map, Value};

const COLUMNS: &[&str] = &[
    "id",
    "created_at",
    "kind",
    "status",
    "file_path",
    "file_name",
    "size_bytes",
    "sha256",
    "db_bytes",
    "includes_json",
    "error",
    "note",
];

/// `normalizeNullableInt`.
fn nullable_int(v: Option<&Value>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(v) => {
            let n = to_number(v);
            n.is_finite().then(|| n.trunc() as i64)
        }
    }
}

/// `fromRow(row)`.
fn from_row(row: &tokio_postgres::Row) -> Map<String, Value> {
    let mut m = row_json(row);
    let includes = m
        .get("includes_json")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null);
    let sb = nullable_int(m.get("size_bytes"))
        .map(Value::from)
        .unwrap_or(Value::Null);
    let db = nullable_int(m.get("db_bytes"))
        .map(Value::from)
        .unwrap_or(Value::Null);
    m.insert("size_bytes".into(), sb);
    m.insert("db_bytes".into(), db);
    m.insert("includes".into(), includes);
    m
}

pub struct BackupRecordsRepo {
    store: Store,
}

impl BackupRecordsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `insertAsync(rec)` (`includes` object wins over `includes_json` text).
    pub async fn insert(
        &self,
        rec: &Map<String, Value>,
    ) -> Result<Committed<Option<Map<String, Value>>>> {
        let mut text: Vec<Option<String>> = Vec::new();
        let mut ints: Vec<Option<i64>> = Vec::new();
        for &c in COLUMNS {
            match c {
                "size_bytes" | "db_bytes" => ints.push(nullable_int(rec.get(c))),
                "includes_json" => text.push(
                    match rec
                        .get("includes")
                        .filter(|v| crate::jscompat_local::truthy(v))
                    {
                        Some(v) => Some(crate::jscompat_local::json_stringify(v)),
                        None => text_param(rec.get("includes_json")),
                    },
                ),
                _ => text.push(text_param(rec.get(c))),
            }
        }
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                &format!(
                    "INSERT INTO backup_records ({}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) RETURNING *",
                    COLUMNS.join(", ")
                ),
                &[
                    &text[0], &text[1], &text[2], &text[3], &text[4], &text[5], &ints[0], &text[6], &ints[1],
                    &text[7], &text[8], &text[9],
                ],
            )
            .await?;
        Ok(committed(row.as_ref().map(from_row), &["backup_records"]))
    }

    pub async fn get(&self, id: &str) -> Result<Option<Map<String, Value>>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_opt("SELECT * FROM backup_records WHERE id = $1", &[&id])
                .await?
                .as_ref()
                .map(from_row),
        )
    }

    /// `listAsync({ limit })`: newest first, limit clamped to 1–500 (default 100).
    pub async fn list(&self, limit: Option<f64>) -> Result<Vec<Map<String, Value>>> {
        let n = match limit {
            Some(l) if l.is_finite() && l != 0.0 => l.clamp(1.0, 500.0) as i64,
            _ => 100,
        };
        let c = self.store.db().heavy().await?;
        Ok(c.query(
            "SELECT * FROM backup_records ORDER BY created_at DESC LIMIT $1",
            &[&n],
        )
        .await?
        .iter()
        .map(from_row)
        .collect())
    }

    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM backup_records WHERE id = $1", &[&id])
            .await?;
        Ok(committed_if(n > 0, n > 0, &["backup_records"]))
    }

    fn status_ok(r: &Map<String, Value>) -> bool {
        r.get("status").and_then(Value::as_str) == Some("ok")
    }
    fn kind(r: &Map<String, Value>) -> Option<&str> {
        r.get("kind").and_then(Value::as_str)
    }

    /// `lastSuccessfulAsync({ kinds })`.
    pub async fn last_successful(
        &self,
        kinds: Option<&[String]>,
    ) -> Result<Option<Map<String, Value>>> {
        Ok(self.list(Some(200.0)).await?.into_iter().find(|r| {
            Self::status_ok(r)
                && kinds.is_none_or(|ks| Self::kind(r).is_some_and(|k| ks.iter().any(|x| x == k)))
        }))
    }

    /// `beyondRetentionAsync(keep)`: successful non-`pre_restore` backups past the newest `keep`.
    pub async fn beyond_retention(&self, keep: i64) -> Result<Vec<Map<String, Value>>> {
        let rows: Vec<_> = self
            .list(Some(500.0))
            .await?
            .into_iter()
            .filter(|r| Self::status_ok(r) && Self::kind(r) != Some("pre_restore"))
            .collect();
        Ok(rows.into_iter().skip(keep.max(0) as usize).collect())
    }

    /// `preRestoreBeyondAsync(keep = 3)`.
    pub async fn pre_restore_beyond(&self, keep: i64) -> Result<Vec<Map<String, Value>>> {
        let rows: Vec<_> = self
            .list(Some(500.0))
            .await?
            .into_iter()
            .filter(|r| Self::status_ok(r) && Self::kind(r) == Some("pre_restore"))
            .collect();
        Ok(rows.into_iter().skip(keep.max(0) as usize).collect())
    }
}
