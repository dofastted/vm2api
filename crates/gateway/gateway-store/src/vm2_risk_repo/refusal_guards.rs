//! `refusal_guards` adapter over `GatewayStore`'s PG pool.

use super::js_compat::{iso_from_ms, js_trim, parse_date_ms, utf16_prefix};
use super::{RISK_GUARDS_PREFIX, Vm2Result, Vm2RiskStore, clamp_limit, map_pg_err};
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GuardRecord {
    pub fingerprint: String,
    pub model: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub hit_count: i64,
    pub source_request_id: Option<String>,
    pub error_message: Option<String>,
    pub preview: Option<String>,
    pub expires_at: Option<String>,
    #[serde(default)]
    pub chunk_signatures: Option<String>,
}

impl GuardRecord {
    pub fn from_row(r: &Row) -> Self {
        GuardRecord {
            fingerprint: r.get("fingerprint"),
            model: r.get("model"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            hit_count: r.get("hit_count"),
            source_request_id: r.get("source_request_id"),
            error_message: r.get("error_message"),
            preview: r.get("preview"),
            expires_at: r
                .get::<_, Option<String>>("expires_at")
                .filter(|e| !e.is_empty()),
            chunk_signatures: r
                .try_get::<_, Option<String>>("chunk_signatures")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty()),
        }
    }

    fn expires_at_ms(&self) -> Option<i64> {
        self.expires_at.as_deref().and_then(parse_date_ms)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RememberInput {
    pub fingerprint: String,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub error_message: Option<String>,
    pub preview: Option<String>,
    pub expires_at: Option<String>,
    pub signature: Option<String>,
    #[serde(default)]
    pub chunk_signatures: Option<String>,
}

pub struct RefusalGuardsRepo {
    store: Vm2RiskStore,
}

impl RefusalGuardsRepo {
    pub fn new(store: Vm2RiskStore) -> Self {
        Self { store }
    }

    pub async fn remember(&self, input: &RememberInput) -> Vm2Result<Option<GuardRecord>> {
        let fp = js_trim(&input.fingerprint).to_string();
        if fp.is_empty() {
            return Ok(None);
        }
        let now_ms = self.store.now_ms();
        let now = iso_from_ms(now_ms);
        let model = input.model.clone().unwrap_or_default();
        let err = input
            .error_message
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| utf16_prefix(s, 500).into_owned());
        let preview = input
            .preview
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|s| utf16_prefix(s, 240).into_owned());
        let exp = input.expires_at.clone().filter(|s| !s.is_empty());
        let sig = input.signature.clone().filter(|s| !s.is_empty());
        let chunk_sigs = input.chunk_signatures.clone().filter(|s| !s.is_empty());
        let c = self.store.get_conn().await?;
        let row = c
            .query_one(
                "INSERT INTO refusal_guards (
        fingerprint, model, first_seen_at, last_seen_at, hit_count,
        source_request_id, error_message, preview, expires_at, signature, chunk_signatures
      ) VALUES ($1, $2, $3, $4, 0, $5, $6, $7, $8, $9, $10)
      ON CONFLICT(fingerprint) DO UPDATE SET
        last_seen_at = excluded.last_seen_at,
        error_message = COALESCE(excluded.error_message, refusal_guards.error_message),
        preview = COALESCE(excluded.preview, refusal_guards.preview),
        signature = COALESCE(excluded.signature, refusal_guards.signature),
        chunk_signatures = COALESCE(excluded.chunk_signatures, refusal_guards.chunk_signatures),
        expires_at = CASE
          WHEN refusal_guards.expires_at IS NULL THEN NULL
          WHEN excluded.expires_at IS NULL THEN NULL
          ELSE excluded.expires_at
        END
      RETURNING *",
                &[
                    &fp,
                    &model,
                    &now,
                    &now,
                    &input.request_id,
                    &err,
                    &preview,
                    &exp,
                    &sig,
                    &chunk_sigs,
                ],
            )
            .await
            .map_err(map_pg_err)?;
        drop(c);
        let rec = GuardRecord::from_row(&row);
        let is_expired = rec.expires_at_ms().is_some_and(|e| e <= now_ms);
        self.store.notify_risk_prefixes(&[RISK_GUARDS_PREFIX]);
        Ok(if is_expired { None } else { Some(rec) })
    }

    pub async fn hit_at(&self, fingerprint: &str, now: String) -> Vm2Result<Option<GuardRecord>> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(None);
        }
        let c = self.store.get_conn().await?;
        let row = c
            .query_opt(
                "UPDATE refusal_guards SET hit_count = hit_count + 1, last_seen_at = $1 WHERE fingerprint = $2 RETURNING *",
                &[&now, &fp],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(row.as_ref().map(GuardRecord::from_row))
    }

    pub async fn list(&self, limit: Option<i64>) -> Vm2Result<Vec<GuardRecord>> {
        let n = clamp_limit(limit, 200, 500);
        let now = self.store.now_iso();
        let c = self.store.get_conn().await?;
        let rows = c
            .query(
                "SELECT fingerprint, model, first_seen_at, last_seen_at, hit_count,
                source_request_id, error_message, preview, expires_at, chunk_signatures
         FROM refusal_guards
         WHERE expires_at IS NULL OR expires_at > $1
         ORDER BY last_seen_at DESC, fingerprint
         LIMIT $2",
                &[&now, &n],
            )
            .await
            .map_err(map_pg_err)?;
        Ok(rows.iter().map(GuardRecord::from_row).collect())
    }

    pub async fn remove(&self, fingerprint: &str) -> Vm2Result<bool> {
        let fp = js_trim(fingerprint);
        if fp.is_empty() {
            return Ok(false);
        }
        let c = self.store.get_conn().await?;
        let n = c
            .execute("DELETE FROM refusal_guards WHERE fingerprint = $1", &[&fp])
            .await
            .map_err(map_pg_err)?;
        drop(c);
        if n > 0 {
            self.store.notify_risk_prefixes(&[RISK_GUARDS_PREFIX]);
        }
        Ok(n > 0)
    }

    pub async fn clear(&self) -> Vm2Result<u64> {
        let c = self.store.get_conn().await?;
        let n = c
            .execute("DELETE FROM refusal_guards", &[])
            .await
            .map_err(map_pg_err)?;
        drop(c);
        self.store.notify_risk_prefixes(&[RISK_GUARDS_PREFIX]);
        Ok(n)
    }
}
