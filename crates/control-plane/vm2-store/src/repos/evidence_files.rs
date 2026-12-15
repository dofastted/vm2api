//! `evidence_files`: metadata of full-body evidence files (bodies are gzip files on disk). Port of
//! the async paths of `src/lib/db/repos/evidence-files-repo.mjs`. Pinned rows (`pinned_until` in
//! the future) are excluded from every retention query, so cleanup never removes evidence held for
//! an account event.

use super::{Committed, committed_if, row_json, text_param};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{to_number, truthy};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio_postgres::types::ToSql;

pub const KIND_REFUSAL: &str = "refusal";
pub const KIND_AUTH_EVENT: &str = "auth_event";
pub const KIND_SESSION_SNAPSHOT: &str = "session_snapshot";

const COLUMNS: &[&str] = &[
    "evidence_id",
    "kind",
    "request_id",
    "account_id",
    "vm_id",
    "session_key",
    "status",
    "error_code",
    "error_class",
    "path",
    "sha256",
    "bytes",
    "raw_bytes",
    "hold",
    "created_at",
    "pinned_until",
    "pinned_at",
    "pin_reason",
    "unpinned_at",
    "unpinned_by",
];

/// `decodeRow(row)`.
fn decode(row: &tokio_postgres::Row) -> Map<String, Value> {
    let mut m = row_json(row);
    let hold = m.get("hold").map(to_number).unwrap_or(0.0) == 1.0;
    for k in ["bytes", "raw_bytes"] {
        let n = m.get(k).filter(|v| truthy(v)).map(to_number).unwrap_or(0.0);
        m.insert(k.into(), crate::jscompat_local::number_value(n));
    }
    m.insert("hold".into(), Value::Bool(hold));
    m
}

/// `isPinnedRow(row, nowIso)`.
pub fn is_pinned_row(row: &Map<String, Value>, now_iso: &str) -> bool {
    row.get("pinned_until")
        .filter(|v| truthy(v))
        .is_some_and(|v| crate::jscompat_local::to_js_string(v).as_str() > now_iso)
}

/// `listAsync` filter.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct EvidenceFilter {
    #[serde(rename = "accountId", default)]
    pub account_id: Option<String>,
    #[serde(rename = "vmId", default)]
    pub vm_id: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub limit: Option<f64>,
    #[serde(rename = "nowIso", default)]
    pub now_iso: Option<String>,
}

const TABLES: &[&str] = &["evidence_files"];

pub struct EvidenceFilesRepo {
    store: Store,
}

impl EvidenceFilesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    async fn rows(&self, sql: &str, p: &[&(dyn ToSql + Sync)]) -> Result<Vec<Map<String, Value>>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query(sql, p).await?.iter().map(decode).collect())
    }

    async fn exec(&self, sql: &str, p: &[&(dyn ToSql + Sync)]) -> Result<Committed<u64>> {
        let c = self.store.db().write().await?;
        let n = c.execute(sql, p).await?;
        Ok(committed_if(n, n > 0, TABLES))
    }

    /// `insertAsync(row)` (`ON CONFLICT(evidence_id) DO NOTHING`).
    pub async fn insert(&self, row: &Map<String, Value>) -> Result<Committed<()>> {
        let mut text: Vec<Option<String>> = Vec::new();
        let mut status: Option<i32> = None;
        let mut bytes: [Option<i64>; 2] = [None, None];
        for &c in COLUMNS {
            match c {
                "status" => {
                    status = row
                        .get(c)
                        .filter(|v| !v.is_null())
                        .map(|v| crate::loose::to_i32(to_number(v)))
                        .transpose()?
                }
                "bytes" | "raw_bytes" => {
                    let v = row
                        .get(c)
                        .filter(|v| !v.is_null())
                        .map(|v| crate::loose::to_i64(to_number(v)))
                        .transpose()?;
                    bytes[(c == "raw_bytes") as usize] = v;
                }
                "hold" => {}
                _ => text.push(text_param(row.get(c))),
            }
        }
        let hold = row.get("hold").is_some_and(truthy) as i32;
        // COLUMNS order with status / bytes / raw_bytes / hold at their positions.
        let c = self.store.db().write().await?;
        c.execute(
            &format!(
                "INSERT INTO evidence_files ({}) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, \
                 $15, $16, $17, $18, $19, $20) ON CONFLICT(evidence_id) DO NOTHING",
                COLUMNS.join(", ")
            ),
            &[
                &text[0], &text[1], &text[2], &text[3], &text[4], &text[5], &status, &text[6], &text[7], &text[8],
                &text[9], &bytes[0], &bytes[1], &hold, &text[10], &text[11], &text[12], &text[13], &text[14],
                &text[15],
            ],
        )
        .await?;
        Ok(super::committed((), TABLES))
    }

    pub async fn get(&self, evidence_id: &str) -> Result<Option<Map<String, Value>>> {
        Ok(self
            .rows(
                "SELECT * FROM evidence_files WHERE evidence_id = $1",
                &[&evidence_id],
            )
            .await?
            .into_iter()
            .next())
    }

    pub async fn list_by_request_id(&self, request_id: &str) -> Result<Vec<Map<String, Value>>> {
        self.rows(
            "SELECT * FROM evidence_files WHERE request_id = $1 ORDER BY created_at ASC",
            &[&request_id],
        )
        .await
    }

    /// `findReplaceableSnapshotAsync(sessionKey, nowIso)`.
    pub async fn find_replaceable_snapshot(
        &self,
        session_key: &str,
        now_iso: &str,
    ) -> Result<Option<Map<String, Value>>> {
        Ok(self
            .rows(
                "SELECT * FROM evidence_files WHERE session_key = $1 AND kind = $2 AND hold = 0 \
                 AND (pinned_until IS NULL OR pinned_until <= $3) ORDER BY created_at DESC LIMIT 1",
                &[&session_key, &KIND_SESSION_SNAPSHOT, &now_iso],
            )
            .await?
            .into_iter()
            .next())
    }

    /// `holdSessionSnapshotsAsync(sessionKey)`.
    pub async fn hold_session_snapshots(&self, session_key: &str) -> Result<Committed<u64>> {
        if session_key.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        self.exec(
            "UPDATE evidence_files SET hold = 1 WHERE session_key = $1 AND kind = $2 AND hold = 0",
            &[&session_key, &KIND_SESSION_SNAPSHOT],
        )
        .await
    }

    pub async fn delete_if_unpinned(
        &self,
        evidence_id: &str,
        now_iso: &str,
    ) -> Result<Committed<u64>> {
        self.exec(
            "DELETE FROM evidence_files WHERE evidence_id = $1 AND (pinned_until IS NULL OR pinned_until <= $2)",
            &[&evidence_id, &now_iso],
        )
        .await
    }

    pub async fn delete_if_replaceable(
        &self,
        evidence_id: &str,
        now_iso: &str,
    ) -> Result<Committed<u64>> {
        self.exec(
            "DELETE FROM evidence_files WHERE evidence_id = $1 AND hold = 0 AND (pinned_until IS NULL OR pinned_until <= $2)",
            &[&evidence_id, &now_iso],
        )
        .await
    }

    /// `pinForAccountEventAsync({ accountId, vmId, sinceIso, untilIso, reason, nowIso })`.
    pub async fn pin_for_account_event(
        &self,
        account_id: Option<&str>,
        vm_id: Option<&str>,
        since_iso: &str,
        until_iso: &str,
        reason: Option<&str>,
        now_iso: &str,
    ) -> Result<Committed<u64>> {
        let mut params: Vec<Option<String>> = vec![
            Some(until_iso.into()),
            Some(now_iso.into()),
            reason.map(str::to_string),
        ];
        let mut subjects = Vec::new();
        if let Some(a) = account_id.filter(|s| !s.is_empty()) {
            params.push(Some(a.into()));
            subjects.push(format!("account_id = ${}", params.len()));
        }
        if let Some(v) = vm_id.filter(|s| !s.is_empty()) {
            params.push(Some(v.into()));
            subjects.push(format!("vm_id = ${}", params.len()));
        }
        if subjects.is_empty() {
            return Ok(Committed::new(0, super::Invalidation::none()));
        }
        params.push(Some(since_iso.into()));
        let si = params.len();
        params.push(Some(until_iso.into()));
        let ui = params.len();
        let refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        self.exec(
            &format!(
                "UPDATE evidence_files SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, \
                 unpinned_by = NULL WHERE ({}) AND created_at >= ${si} AND (pinned_until IS NULL OR pinned_until < ${ui})",
                subjects.join(" OR ")
            ),
            &refs,
        )
        .await
    }

    pub async fn pin_one(
        &self,
        evidence_id: &str,
        until_iso: &str,
        reason: Option<&str>,
        now_iso: &str,
    ) -> Result<Committed<u64>> {
        self.exec(
            "UPDATE evidence_files SET pinned_until = $1, pinned_at = $2, pin_reason = $3, unpinned_at = NULL, \
             unpinned_by = NULL WHERE evidence_id = $4",
            &[&until_iso, &now_iso, &reason, &evidence_id],
        )
        .await
    }

    /// `unpinAsync({ evidenceId | accountId | vmId, by, nowIso })`.
    pub async fn unpin(
        &self,
        evidence_id: Option<&str>,
        account_id: Option<&str>,
        vm_id: Option<&str>,
        by: Option<&str>,
        now_iso: &str,
    ) -> Result<Committed<u64>> {
        let ne = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(str::to_string);
        let (col, target) = if let Some(e) = ne(evidence_id) {
            ("evidence_id", e)
        } else if let Some(a) = ne(account_id) {
            ("account_id", a)
        } else if let Some(v) = ne(vm_id) {
            ("vm_id", v)
        } else {
            return Ok(Committed::new(0, super::Invalidation::none()));
        };
        self.exec(
            &format!(
                "UPDATE evidence_files SET pinned_until = NULL, unpinned_at = $1, unpinned_by = $2 WHERE {col} = $3 AND pinned_until IS NOT NULL"
            ),
            &[&now_iso, &by, &target],
        )
        .await
    }

    /// `listAsync({ accountId, vmId, kind, pinned, limit, nowIso })`: newest first, 1–500 (default 50).
    pub async fn list(&self, f: &EvidenceFilter) -> Result<Vec<Map<String, Value>>> {
        let mut params: Vec<Box<dyn ToSql + Sync + Send>> = Vec::new();
        let mut wh = Vec::new();
        for (col, v) in [
            ("account_id", &f.account_id),
            ("vm_id", &f.vm_id),
            ("kind", &f.kind),
        ] {
            if let Some(v) = v.as_ref().filter(|s| !s.is_empty()) {
                params.push(Box::new(v.clone()));
                wh.push(format!("{col} = ${}", params.len()));
            }
        }
        match f.pinned {
            Some(true) => {
                params.push(Box::new(f.now_iso.clone()));
                wh.push(format!("pinned_until > ${}", params.len()));
            }
            Some(false) => {
                params.push(Box::new(f.now_iso.clone()));
                wh.push(format!(
                    "(pinned_until IS NULL OR pinned_until <= ${})",
                    params.len()
                ));
            }
            None => {}
        }
        let n = match f.limit {
            Some(l) if l.is_finite() && l != 0.0 => l.clamp(1.0, 500.0) as i64,
            _ => 50,
        };
        params.push(Box::new(n));
        let sql = format!(
            "SELECT * FROM evidence_files {} ORDER BY created_at DESC LIMIT ${}",
            if wh.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", wh.join(" AND "))
            },
            params.len()
        );
        let refs: Vec<&(dyn ToSql + Sync)> = params
            .iter()
            .map(|b| b.as_ref() as &(dyn ToSql + Sync))
            .collect();
        self.rows(&sql, &refs).await
    }

    /// `listExpiredAsync({ refusalCutoffIso, snapshotCutoffIso, nowIso, limit })`.
    pub async fn list_expired(
        &self,
        refusal_cutoff_iso: &str,
        snapshot_cutoff_iso: &str,
        now_iso: &str,
        limit: Option<i64>,
    ) -> Result<Vec<Map<String, Value>>> {
        let n = limit.filter(|l| *l != 0).unwrap_or(1000).max(1);
        self.rows(
            "SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= $1) \
             AND ((kind = $2 AND hold = 0 AND created_at < $3) OR ((kind <> $4 OR hold = 1) AND created_at < $5)) \
             ORDER BY created_at ASC LIMIT $6",
            &[
                &now_iso,
                &KIND_SESSION_SNAPSHOT,
                &snapshot_cutoff_iso,
                &KIND_SESSION_SNAPSHOT,
                &refusal_cutoff_iso,
                &n,
            ],
        )
        .await
    }

    pub async fn list_unpinned_oldest(
        &self,
        now_iso: &str,
        limit: Option<i64>,
    ) -> Result<Vec<Map<String, Value>>> {
        let n = limit.filter(|l| *l != 0).unwrap_or(1000).max(1);
        self.rows(
            "SELECT * FROM evidence_files WHERE (pinned_until IS NULL OR pinned_until <= $1) ORDER BY created_at ASC LIMIT $2",
            &[&now_iso, &n],
        )
        .await
    }

    pub async fn total_bytes(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one(
            "SELECT COALESCE(SUM(bytes), 0)::bigint AS n FROM evidence_files",
            &[],
        )
        .await?
        .get::<_, i64>(0))
    }
}
