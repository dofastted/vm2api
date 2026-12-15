//! `refusal_session_blocks`: blocked caller sessions after an upstream refusal. Port of
//! `src/lib/db/repos/refusal-session-blocks-repo.mjs`. Every write is one atomic statement.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, utf16_prefix};
use crate::repos::clamp_limit;
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionBlockRecord {
    pub session_id: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub hit_count: i64,
    pub source_request_id: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub preview: Option<String>,
    pub reason: Option<String>,
}

impl SessionBlockRecord {
    fn from_row(r: &Row) -> Self {
        SessionBlockRecord {
            session_id: r.get("session_id"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            hit_count: r.get("hit_count"),
            source_request_id: r.get("source_request_id"),
            account_id: r.get("account_id"),
            model: r.get("model"),
            preview: r.get("preview"),
            reason: r.get("reason"),
        }
    }
}

/// `clip(value, max)`: trimmed, empty → NULL, cut to `max` UTF-16 units.
pub(crate) fn clip(v: Option<&str>, max: usize) -> Option<String> {
    let t = js_trim(v?);
    if t.is_empty() {
        None
    } else {
        Some(utf16_prefix(t, max).into_owned())
    }
}

/// Arguments of `block(...)`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionBlockInput {
    pub session_id: String,
    pub request_id: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub preview: Option<String>,
    /// Defaults to `refusal`.
    pub reason: Option<String>,
}

pub struct RefusalSessionBlocksRepo {
    store: Store,
}

impl RefusalSessionBlocksRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get(&self, session_id: &str) -> Result<Option<SessionBlockRecord>> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT * FROM refusal_session_blocks WHERE session_id = $1",
                &[&id],
            )
            .await?;
        Ok(row.as_ref().map(SessionBlockRecord::from_row))
    }

    /// Insert or keep the first details (COALESCE) and bump `last_seen_at`.
    pub async fn block(&self, input: &SessionBlockInput) -> Result<Option<SessionBlockRecord>> {
        let id = js_trim(&input.session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_iso();
        let reason = input.reason.as_deref().or(Some("refusal"));
        let c = self.store.db().write().await?;
        let row = c
            .query_one(
                "INSERT INTO refusal_session_blocks (
        session_id, first_seen_at, last_seen_at, hit_count,
        source_request_id, account_id, model, preview, reason
      ) VALUES ($1, $2, $3, 0, $4, $5, $6, $7, $8)
      ON CONFLICT(session_id) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        source_request_id = COALESCE(refusal_session_blocks.source_request_id, excluded.source_request_id),
        account_id = COALESCE(refusal_session_blocks.account_id, excluded.account_id),
        model = COALESCE(refusal_session_blocks.model, excluded.model),
        preview = COALESCE(refusal_session_blocks.preview, excluded.preview),
        reason = COALESCE(refusal_session_blocks.reason, excluded.reason)
      RETURNING *",
                &[
                    &id,
                    &now,
                    &now,
                    &clip(input.request_id.as_deref(), 120),
                    &clip(input.account_id.as_deref(), 120),
                    &clip(input.model.as_deref(), 120),
                    &clip(input.preview.as_deref(), 240),
                    &clip(reason, 80),
                ],
            )
            .await?;
        drop(c);
        self.store
            .cache()
            .on_tables_mutated(&["refusal_session_blocks"]);
        Ok(Some(SessionBlockRecord::from_row(&row)))
    }

    /// `hit()` / `recordHit()`: atomic counter bump; returns the row.
    pub async fn hit(&self, session_id: &str) -> Result<Option<SessionBlockRecord>> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_iso();
        let c = self.store.db().write().await?;
        c.execute(
            "UPDATE refusal_session_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE session_id = $2",
            &[&now, &id],
        )
        .await?;
        drop(c);
        self.get(id).await
    }

    pub async fn list(&self, limit: Option<i64>) -> Result<Vec<SessionBlockRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT * FROM refusal_session_blocks ORDER BY last_seen_at DESC, session_id LIMIT $1",
                &[&n],
            )
            .await?;
        Ok(rows.iter().map(SessionBlockRecord::from_row).collect())
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_one("SELECT COUNT(*) AS n FROM refusal_session_blocks", &[])
                .await?
                .get(0),
        )
    }

    pub async fn remove(&self, session_id: &str) -> Result<bool> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM refusal_session_blocks WHERE session_id = $1",
                &[&id],
            )
            .await?;
        drop(c);
        self.store
            .cache()
            .on_tables_mutated(&["refusal_session_blocks"]);
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Result<u64> {
        let c = self.store.db().write().await?;
        let n = c.execute("DELETE FROM refusal_session_blocks", &[]).await?;
        drop(c);
        self.store
            .cache()
            .on_tables_mutated(&["refusal_session_blocks"]);
        Ok(n)
    }
}
