//! `panel_sessions` (durable panel login sessions). SQL ported verbatim from
//! `src/lib/core/security.mjs:801-919` (`upsertSessionPg`, `readSessionFromPg`,
//! `deleteSessionFromPg`, `deleteUserSessionsFromPg`, `pruneExpiredPanelSessionsAsync`).

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::json_stringify;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::Ordering;

pub const PRUNE_INTERVAL_MS: i64 = 10 * 60_000;
pub const PRUNE_BATCH: i64 = 500;

/// Session entry as Node keeps it (`{ user, role, user_id?, buyer?, exp }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PanelSession {
    pub user: String,
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub user_id: Option<String>,
    /// `undefined` → `None` (column NULL); JSON `null` is `Some(Value::Null)`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub buyer: Option<Value>,
    /// Expiry in epoch ms (fractional values are kept to the microsecond by `to_timestamp`).
    pub exp: f64,
}

/// `readSessionFromPg` result.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SessionRead {
    pub entry: Option<PanelSession>,
    pub expired: bool,
    pub user: Option<String>,
}

/// `parseBuyerJson`.
fn parse_buyer(raw: Option<&str>) -> Option<Value> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    serde_json::from_str(raw).ok()
}

pub struct PanelSessionsRepo {
    store: Store,
}

impl PanelSessionsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `upsertSessionPg`.
    pub async fn upsert(&self, token_hash: &str, s: &PanelSession) -> Result<()> {
        let role = s
            .role
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| "user".to_string());
        let buyer_json = s.buyer.as_ref().map(json_stringify);
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO panel_sessions (token_hash, username, role, user_id, buyer_json, expires_at, created_at, updated_at)
       VALUES ($1, $2, $3, $4, $5, to_timestamp($6::double precision / 1000.0), NOW(), NOW())
       ON CONFLICT (token_hash) DO UPDATE SET
         username = EXCLUDED.username,
         role = EXCLUDED.role,
         user_id = EXCLUDED.user_id,
         buyer_json = EXCLUDED.buyer_json,
         expires_at = EXCLUDED.expires_at,
         updated_at = NOW()",
            &[&token_hash, &s.user, &role, &s.user_id, &buyer_json, &s.exp],
        )
        .await?;
        Ok(())
    }

    /// `readSessionFromPg(tokenHash, now)`.
    pub async fn read(&self, token_hash: &str, now_ms: i64) -> Result<SessionRead> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT username, role, user_id, buyer_json,
              ROUND(EXTRACT(EPOCH FROM expires_at) * 1000)::BIGINT AS exp_ms
       FROM panel_sessions
       WHERE token_hash = $1",
                &[&token_hash],
            )
            .await?;
        let Some(row) = row else {
            return Ok(SessionRead {
                entry: None,
                expired: false,
                user: None,
            });
        };
        let username: String = row.get(0);
        let exp: Option<i64> = row.get(4);
        let user = (!username.is_empty()).then(|| username.clone());
        match exp {
            Some(exp) if now_ms <= exp => {
                let exp = exp as f64;
                let role: Option<String> =
                    row.get::<_, Option<String>>(1).filter(|r| !r.is_empty());
                let user_id: Option<String> =
                    row.get::<_, Option<String>>(2).filter(|u| !u.is_empty());
                Ok(SessionRead {
                    entry: Some(PanelSession {
                        user: username,
                        role,
                        user_id,
                        buyer: parse_buyer(row.get::<_, Option<&str>>(3)),
                        exp,
                    }),
                    expired: false,
                    user,
                })
            }
            _ => Ok(SessionRead {
                entry: None,
                expired: true,
                user,
            }),
        }
    }

    /// `deleteSessionFromPg`: `(deleted, username)`.
    pub async fn delete(&self, token_hash: &str) -> Result<(bool, Option<String>)> {
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "DELETE FROM panel_sessions WHERE token_hash = $1 RETURNING username",
                &[&token_hash],
            )
            .await?;
        Ok(match row {
            Some(r) => {
                let u: String = r.get(0);
                (true, (!u.is_empty()).then_some(u))
            }
            None => (false, None),
        })
    }

    /// `deleteUserSessionsFromPg`: token hashes removed.
    pub async fn delete_user_sessions(
        &self,
        username: &str,
        except_hash: Option<&str>,
    ) -> Result<Vec<String>> {
        let c = self.store.db().write().await?;
        let rows = match except_hash.filter(|h| !h.is_empty()) {
            Some(h) => {
                c.query(
                    "DELETE FROM panel_sessions WHERE username = $1 AND token_hash <> $2 RETURNING token_hash",
                    &[&username, &h],
                )
                .await?
            }
            None => {
                c.query(
                    "DELETE FROM panel_sessions WHERE username = $1 RETURNING token_hash",
                    &[&username],
                )
                .await?
            }
        };
        Ok(rows
            .iter()
            .map(|r| r.get::<_, String>(0))
            .filter(|h| !h.is_empty())
            .collect())
    }

    /// `pruneExpiredPanelSessionsAsync`: bounded, throttled to once per 10 minutes unless forced.
    pub async fn prune_expired(&self, now_ms: i64, limit: Option<i64>, force: bool) -> Result<u64> {
        let last = &self.store.inner.panel_sessions_last_prune_at;
        if !force && now_ms - last.load(Ordering::SeqCst) < PRUNE_INTERVAL_MS {
            return Ok(0);
        }
        last.store(now_ms, Ordering::SeqCst);
        let batch = limit.unwrap_or(PRUNE_BATCH).clamp(1, 5_000);
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM panel_sessions
         WHERE token_hash IN (
           SELECT token_hash FROM panel_sessions
           WHERE expires_at <= to_timestamp($1::double precision / 1000.0)
           LIMIT $2
         )",
            &[&(now_ms as f64), &batch],
        )
        .await?)
    }
}
