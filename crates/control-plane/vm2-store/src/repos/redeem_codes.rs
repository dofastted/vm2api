//! `redeem_codes`: balance top-up codes. Port of `src/lib/db/repos/redeem-codes-repo.mjs` (async
//! paths). Redeeming flips `unused → used` with an optimistic `WHERE status = 'unused'` and credits
//! the balance in the same transaction.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, parse_date_ms};
use serde::{Deserialize, Serialize};
use tokio_postgres::Row;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedeemCode {
    pub id: i64,
    pub code: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub value: f64,
    pub status: String,
    pub used_by: Option<String>,
    pub used_at: Option<String>,
    pub notes: Option<String>,
    pub expires_at: Option<String>,
    pub created_at: Option<String>,
}

impl RedeemCode {
    fn from_row(r: &Row) -> Self {
        let v: f64 = r.get("value");
        RedeemCode {
            id: r.get("id"),
            code: r.get("code"),
            kind: r.get("type"),
            value: if v.is_nan() { 0.0 } else { v },
            status: r.get("status"),
            used_by: r.get("used_by"),
            used_at: r.get("used_at"),
            notes: r.get("notes"),
            expires_at: r.get("expires_at"),
            created_at: r.get("created_at"),
        }
    }
}

/// `{ ok, code?, error? }`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RedeemOutcome {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<RedeemCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RedeemOutcome {
    fn err(e: &str) -> Self {
        RedeemOutcome {
            ok: false,
            code: None,
            error: Some(e.into()),
        }
    }
}

/// `generateRedeemCode()`: `kin-<24 hex>`.
pub fn generate_redeem_code() -> String {
    format!("kin-{}", super::random_hex(12))
}

pub struct RedeemCodesRepo {
    store: Store,
}

impl RedeemCodesRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn list(&self) -> Result<Vec<RedeemCode>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query("SELECT * FROM redeem_codes ORDER BY id DESC", &[])
            .await?
            .iter()
            .map(RedeemCode::from_row)
            .collect())
    }

    pub async fn get_by_code(&self, code: &str) -> Result<Option<RedeemCode>> {
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            "SELECT * FROM redeem_codes WHERE code = $1",
            &[&js_trim(code)],
        )
        .await?
        .as_ref()
        .map(RedeemCode::from_row))
    }

    /// `createAsync({ value, notes, expires_at, code })`: `None` unless `value` is finite and > 0.
    pub async fn create(
        &self,
        value: f64,
        notes: Option<&str>,
        expires_at: Option<&str>,
        code: Option<&str>,
    ) -> Result<Committed<Option<RedeemCode>>> {
        if !value.is_finite() || value <= 0.0 {
            return Ok(Committed::new(None, super::Invalidation::none()));
        }
        let c_code = code
            .filter(|c| !c.is_empty())
            .map(str::to_string)
            .unwrap_or_else(generate_redeem_code);
        let c = self.store.db().write().await?;
        let row = c
            .query_one(
                "INSERT INTO redeem_codes (code, type, value, status, notes, expires_at, created_at) \
                 VALUES ($1, 'balance', $2, 'unused', $3, $4, $5) RETURNING *",
                &[&c_code, &value, &notes, &expires_at, &self.store.now_iso()],
            )
            .await?;
        Ok(committed(
            Some(RedeemCode::from_row(&row)),
            &["redeem_codes"],
        ))
    }

    /// `removeAsync(id)`: unused codes only (used codes are the audit ledger).
    pub async fn remove(&self, id: i64) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM redeem_codes WHERE id = $1 AND status = 'unused'",
                &[&id],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["redeem_codes"]))
    }

    /// `redeemAsync(code, userId)`.
    pub async fn redeem(&self, code: &str, user_id: &str) -> Result<Committed<RedeemOutcome>> {
        let none = |o| Committed::new(o, super::Invalidation::none());
        let Some(rec) = self.get_by_code(code).await? else {
            return Ok(none(RedeemOutcome::err("code_not_found")));
        };
        if rec.status != "unused" {
            return Ok(none(RedeemOutcome::err("code_used")));
        }
        if let Some(exp) = rec.expires_at.as_deref().filter(|e| !e.is_empty()) {
            // `Date.parse(expires_at) < Date.now()`: an unparsable date is NaN and never expires.
            if parse_date_ms(exp).is_some_and(|ms| ms < self.store.now_ms()) {
                return Ok(none(RedeemOutcome::err("code_expired")));
            }
        }
        if self.store.users().get_by_id(user_id).await?.is_none() {
            return Ok(none(RedeemOutcome::err("user_not_found")));
        }
        let now = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        let Some(row) = tx
            .query_opt(
                "UPDATE redeem_codes SET status = 'used', used_by = $1, used_at = $2 WHERE id = $3 AND status = 'unused' RETURNING *",
                &[&user_id, &now, &rec.id],
            )
            .await?
        else {
            return Ok(none(RedeemOutcome::err("code_used")));
        };
        tx.execute(
            "UPDATE users SET balance = balance + $1, updated_at = $2 WHERE id = $3 AND deleted_at IS NULL",
            &[&rec.value, &now, &user_id],
        )
        .await?;
        tx.commit().await?;
        // `users` routes to the whole `entity:user:` domain (covers invalidateUser(id, username)).
        Ok(committed(
            RedeemOutcome {
                ok: true,
                code: Some(RedeemCode::from_row(&row)),
                error: None,
            },
            &["redeem_codes", "users"],
        ))
    }
}
