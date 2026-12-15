//! `refusal_session_blocks` adapter over `GatewayStore`'s PG pool.

use super::js_compat::{js_trim, utf16_prefix};
use super::{RISK_BANS_SESSION_PREFIX, Vm2Result, Vm2RiskStore, clamp_limit, map_pg_err};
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
    pub fn from_row(r: &Row) -> Self {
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

fn clip(v: Option<&str>, max: usize) -> Option<String> {
    let t = js_trim(v?);
    if t.is_empty() {
        None
    } else {
        Some(utf16_prefix(t, max).into_owned())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionBlockInput {
    pub session_id: String,
    pub request_id: Option<String>,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub preview: Option<String>,
    pub reason: Option<String>,
}

pub struct RefusalSessionBlocksRepo {
    store: Vm2RiskStore,
}

impl RefusalSessionBlocksRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    pub async fn get(&self, session_id: &str) -> Vm2Result<Option<SessionBlockRecord>> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let c = self.store.get_conn().await?;
        let row = c
            .query_opt(
                "SELECT * FROM refusal_session_blocks WHERE session_id = $1",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(row.as_ref().map(SessionBlockRecord::from_row))
    }

    pub async fn block(&self, input: &SessionBlockInput) -> Vm2Result<Option<SessionBlockRecord>> {
        let id = js_trim(&input.session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_iso();
        let reason = input.reason.as_deref().or(Some("refusal"));
        let c = self.store.get_conn().await?;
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
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.store.notify_risk_prefixes(&[RISK_BANS_SESSION_PREFIX]);
        Ok(Some(SessionBlockRecord::from_row(&row)))
    }

    pub async fn hit(&self, session_id: &str) -> Vm2Result<Option<SessionBlockRecord>> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(None);
        }
        let now = self.store.now_iso();
        let c = self.store.get_conn().await?;
        c.execute(
            "UPDATE refusal_session_blocks SET hit_count = hit_count + 1, last_seen_at = $1 WHERE session_id = $2",
            &[&now, &id],
        )
        .await
        .map_err(map_pg_err)?;
        drop(c);
        self.get(id).await
    }

    pub async fn list(&self, limit: Option<i64>) -> Vm2Result<Vec<SessionBlockRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let c = self.store.get_conn().await?;
        let rows = c
            .query(
                "SELECT * FROM refusal_session_blocks ORDER BY last_seen_at DESC, session_id LIMIT $1",
                &[&n],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows.iter().map(SessionBlockRecord::from_row).collect())
    }

    pub async fn remove(&self, session_id: &str) -> Vm2Result<bool> {
        let id = js_trim(session_id);
        if id.is_empty() {
            return Ok(false);
        }
        let c = self.store.get_conn().await?;
        let n = c
            .execute(
                "DELETE FROM refusal_session_blocks WHERE session_id = $1",
                &[&id],
            )
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.store.notify_risk_prefixes(&[RISK_BANS_SESSION_PREFIX]);
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Vm2Result<u64> {
        let c = self.store.get_conn().await?;
        let n = c
            .execute("DELETE FROM refusal_session_blocks", &[])
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.store.notify_risk_prefixes(&[RISK_BANS_SESSION_PREFIX]);
        Ok(n)
    }
}
