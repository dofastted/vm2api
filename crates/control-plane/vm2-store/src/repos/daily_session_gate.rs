//! Per-account daily new-session gate: committed creations (`vm_daily_session_creations`) and
//! cross-process in-flight reservations (`vm_daily_session_reservations`). Port of the PostgreSQL
//! paths of `src/lib/db/repos/daily-session-gate-repo.mjs`. Reserve and commit run in one
//! transaction holding `pg_advisory_xact_lock(hashtext(platform), hashtext(account_key))` — the
//! same key Node takes, so Node and Rust instances serialize on the same account.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, to_js_string, to_number};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))";
const HAS_SESSION_SQL: &str = "SELECT 1 AS ok FROM vm_daily_session_creations WHERE platform = $1 AND account_key = $2 AND session_id = $3 LIMIT 1";
const COUNT_USED_SQL: &str = "SELECT COUNT(DISTINCT session_id)::int AS c FROM vm_daily_session_creations WHERE platform = $1 AND account_key = $2 AND created_at >= $3";
const COUNT_PENDING_SQL: &str = "SELECT COUNT(DISTINCT r.session_id)::int AS c FROM vm_daily_session_reservations r \
     WHERE r.platform = $1 AND r.account_key = $2 AND r.expires_at > $3 AND NOT EXISTS (SELECT 1 FROM vm_daily_session_creations c \
     WHERE c.platform = r.platform AND c.account_key = r.account_key AND c.session_id = r.session_id AND c.created_at >= $4)";
const COUNT_OTHER_PENDING_SQL: &str = "SELECT COUNT(DISTINCT r.session_id)::int AS c FROM vm_daily_session_reservations r \
     WHERE r.platform = $1 AND r.account_key = $2 AND r.expires_at > $3 AND r.session_id <> $4 AND NOT EXISTS (SELECT 1 FROM \
     vm_daily_session_creations c WHERE c.platform = r.platform AND c.account_key = r.account_key AND c.session_id = r.session_id \
     AND c.created_at >= $5)";
const HAS_PENDING_SQL: &str = "SELECT 1 AS ok FROM vm_daily_session_reservations WHERE platform = $1 AND account_key = $2 AND session_id = $3 AND expires_at > $4 LIMIT 1";
const UPSERT_RES_SQL: &str = "INSERT INTO vm_daily_session_reservations (lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at) \
     VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT (lease_token) DO UPDATE SET platform = EXCLUDED.platform, \
     account_key = EXCLUDED.account_key, session_id = EXCLUDED.session_id, vm_id = EXCLUDED.vm_id, \
     reserved_at = EXCLUDED.reserved_at, expires_at = EXCLUDED.expires_at";
const DELETE_EXPIRED_SQL: &str = "DELETE FROM vm_daily_session_reservations WHERE platform = $1 AND account_key = $2 AND expires_at <= $3";
const DELETE_BY_TOKEN_SQL: &str =
    "DELETE FROM vm_daily_session_reservations WHERE lease_token = $1";
const DELETE_BY_SESSION_SQL: &str = "DELETE FROM vm_daily_session_reservations WHERE platform = $1 AND account_key = $2 AND session_id = $3";
const INSERT_SQL: &str = "INSERT INTO vm_daily_session_creations (platform, account_key, day_key, session_id, vm_id, created_at) \
     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (platform, account_key, day_key, session_id) DO NOTHING";

/// `cleanText(value)`.
fn clean(v: Option<&str>) -> String {
    js_trim(v.unwrap_or("")).to_string()
}

/// `cleanTimestampMs(value, fallback)`.
fn clean_ts(v: Option<&Value>, fallback: Option<i64>) -> Option<i64> {
    match v {
        None | Some(Value::Null) => fallback,
        Some(Value::String(s)) if s.is_empty() => fallback,
        Some(v) => {
            let n = to_number(v);
            if !n.is_finite() || n < 0.0 {
                fallback
            } else {
                Some(n.floor() as i64)
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionCreation {
    pub platform: String,
    pub account_key: String,
    pub day_key: String,
    pub session_id: String,
    pub vm_id: String,
    pub created_at: i64,
}

/// Record input (`normalizeDailySessionCreationRecord`: camelCase or snake_case keys).
pub fn normalize_creation(
    rec: &serde_json::Map<String, Value>,
    now_ms: i64,
) -> Option<SessionCreation> {
    let g = |a: &str, b: &str| rec.get(a).filter(|v| !v.is_null()).or_else(|| rec.get(b));
    let s = |v: Option<&Value>| match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_trim(&to_js_string(v)).to_string(),
    };
    let platform = s(rec.get("platform"));
    let account_key = s(g("accountKey", "account_key"));
    let day_key = s(g("dayKey", "day_key"));
    let session_id = s(g("sessionId", "session_id"));
    let vm_id = s(g("vmId", "vm_id"));
    let created_at = clean_ts(g("createdAt", "created_at"), Some(now_ms))?;
    if platform.is_empty() || account_key.is_empty() || day_key.is_empty() || session_id.is_empty()
    {
        return None;
    }
    Some(SessionCreation {
        vm_id: if vm_id.is_empty() {
            account_key.clone()
        } else {
            vm_id
        },
        platform,
        account_key,
        day_key,
        session_id,
        created_at,
    })
}

/// `tryReserveAtomic` / `commitAtomic` parameters.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct GateParams {
    pub platform: String,
    #[serde(rename = "accountKey")]
    pub account_key: String,
    #[serde(rename = "dayKey", default)]
    pub day_key: Option<String>,
    #[serde(rename = "sessionId")]
    pub session_id: String,
    #[serde(rename = "vmId", default)]
    pub vm_id: Option<String>,
    #[serde(rename = "leaseToken", default)]
    pub lease_token: Option<String>,
    #[serde(rename = "dayStartMs")]
    pub day_start_ms: i64,
    pub limit: i64,
    #[serde(default, deserialize_with = "crate::loose::opt_bool")]
    pub active: Option<bool>,
    pub now: i64,
    #[serde(rename = "expiresAt", default)]
    pub expires_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReserveOutcome {
    pub ok: bool,
    #[serde(rename = "alreadyCommitted")]
    pub already_committed: bool,
    pub reserved: bool,
    pub duplicate: bool,
    pub used: i64,
    pub pending: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitOutcome {
    pub recorded: bool,
    pub duplicate: bool,
    pub rejected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub persisted: bool,
    pub used: i64,
    pub pending: i64,
}

/// An active reservation row.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub lease_token: String,
    pub platform: String,
    pub account_key: String,
    pub session_id: String,
    pub vm_id: String,
    pub reserved_at: i64,
    pub expires_at: i64,
}

async fn count(
    tx: &tokio_postgres::Transaction<'_>,
    sql: &str,
    p: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<i64> {
    Ok(tx.query_one(sql, p).await?.get::<_, i32>(0) as i64)
}

pub struct DailySessionGateRepo {
    store: Store,
}

impl DailySessionGateRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// `listDailySessionCreationsSincePgAsync(platform, sinceMs)`.
    pub async fn list_since(&self, platform: &str, since_ms: i64) -> Result<Vec<SessionCreation>> {
        let plat = clean(Some(platform));
        if plat.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT platform, account_key, day_key, session_id, vm_id, created_at FROM vm_daily_session_creations \
                 WHERE platform = $1 AND created_at >= $2 ORDER BY created_at ASC",
                &[&plat, &since_ms.max(0)],
            )
            .await?;
        Ok(rows
            .iter()
            .filter_map(|r| {
                let p = clean(Some(r.get(0)));
                let a = clean(Some(r.get(1)));
                let d = clean(Some(r.get(2)));
                let s = clean(Some(r.get(3)));
                let v = clean(Some(r.get(4)));
                let created: i64 = r.get(5);
                if p.is_empty() || a.is_empty() || d.is_empty() || s.is_empty() || created < 0 {
                    return None;
                }
                Some(SessionCreation {
                    vm_id: if v.is_empty() { a.clone() } else { v },
                    platform: p,
                    account_key: a,
                    day_key: d,
                    session_id: s,
                    created_at: created,
                })
            })
            .collect())
    }

    /// `recordDailySessionCreationPgAsync(record)` → `{ inserted }`.
    pub async fn record_creation(&self, rec: &serde_json::Map<String, Value>) -> Result<bool> {
        let Some(n) = normalize_creation(rec, self.store.now_ms()) else {
            return Ok(false);
        };
        let c = self.store.db().write().await?;
        Ok(c.execute(
            INSERT_SQL,
            &[
                &n.platform,
                &n.account_key,
                &n.day_key,
                &n.session_id,
                &n.vm_id,
                &n.created_at,
            ],
        )
        .await?
            > 0)
    }

    /// `pruneDailySessionCreationsBeforePgAsync(platform, beforeMs)`.
    pub async fn prune_before(&self, platform: &str, before_ms: i64) -> Result<u64> {
        let plat = clean(Some(platform));
        if plat.is_empty() || before_ms < 0 {
            return Ok(0);
        }
        let c = self.store.db().write().await?;
        Ok(c.execute(
            "DELETE FROM vm_daily_session_creations WHERE platform = $1 AND created_at < $2",
            &[&plat, &before_ms],
        )
        .await?)
    }

    pub async fn has_committed_session(
        &self,
        platform: &str,
        account_key: &str,
        session_id: &str,
    ) -> Result<bool> {
        let (p, a, s) = (
            clean(Some(platform)),
            clean(Some(account_key)),
            clean(Some(session_id)),
        );
        if p.is_empty() || a.is_empty() || s.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(HAS_SESSION_SQL, &[&p, &a, &s]).await?.is_some())
    }

    pub async fn find_committed_accounts_for_session(
        &self,
        platform: &str,
        session_id: &str,
    ) -> Result<Vec<String>> {
        let (p, s) = (clean(Some(platform)), clean(Some(session_id)));
        if p.is_empty() || s.is_empty() {
            return Ok(Vec::new());
        }
        let c = self.store.db().hot().await?;
        Ok(c
            .query(
                "SELECT DISTINCT account_key FROM vm_daily_session_creations WHERE platform = $1 AND session_id = $2",
                &[&p, &s],
            )
            .await?
            .iter()
            .map(|r| clean(Some(r.get(0))))
            .filter(|s| !s.is_empty())
            .collect())
    }

    /// `tryReserveDailySessionPgAsync(params)`.
    pub async fn try_reserve(&self, g: &GateParams) -> Result<Option<ReserveOutcome>> {
        let plat = clean(Some(&g.platform));
        let acc = clean(Some(&g.account_key));
        let sid = clean(Some(&g.session_id));
        let tok = clean(g.lease_token.as_deref());
        if plat.is_empty() || acc.is_empty() || sid.is_empty() || tok.is_empty() {
            return Ok(None);
        }
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[&plat, &acc]).await?;
        tx.execute(DELETE_EXPIRED_SQL, &[&plat, &acc, &g.now])
            .await?;
        let committed_hit = tx
            .query_opt(HAS_SESSION_SQL, &[&plat, &acc, &sid])
            .await?
            .is_some();
        let used = count(&tx, COUNT_USED_SQL, &[&plat, &acc, &g.day_start_ms]).await?;
        let pending = count(
            &tx,
            COUNT_PENDING_SQL,
            &[&plat, &acc, &g.now, &g.day_start_ms],
        )
        .await?;
        let out = if committed_hit {
            ReserveOutcome {
                ok: true,
                already_committed: true,
                reserved: false,
                duplicate: true,
                used,
                pending,
            }
        } else {
            let already = tx
                .query_opt(HAS_PENDING_SQL, &[&plat, &acc, &sid, &g.now])
                .await?
                .is_some();
            if !already && g.active.unwrap_or(false) && g.limit > 0 && used + pending >= g.limit {
                ReserveOutcome {
                    ok: false,
                    already_committed: false,
                    reserved: false,
                    duplicate: false,
                    used,
                    pending,
                }
            } else {
                let vm = Some(clean(g.vm_id.as_deref()))
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| acc.clone());
                tx.execute(
                    UPSERT_RES_SQL,
                    &[&tok, &plat, &acc, &sid, &vm, &g.now, &g.expires_at],
                )
                .await?;
                ReserveOutcome {
                    ok: true,
                    already_committed: false,
                    reserved: !already,
                    duplicate: already,
                    used,
                    pending: if already { pending } else { pending + 1 },
                }
            }
        };
        tx.commit().await?;
        Ok(Some(out))
    }

    /// `commitDailySessionPgAsync(params)`.
    pub async fn commit(&self, g: &GateParams) -> Result<Option<CommitOutcome>> {
        let plat = clean(Some(&g.platform));
        let acc = clean(Some(&g.account_key));
        let dkey = clean(g.day_key.as_deref());
        let sid = clean(Some(&g.session_id));
        let vid = Some(clean(g.vm_id.as_deref()))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| acc.clone());
        let tok = clean(g.lease_token.as_deref());
        if plat.is_empty() || acc.is_empty() || dkey.is_empty() || sid.is_empty() {
            return Ok(None);
        }
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(LOCK_SQL, &[&plat, &acc]).await?;
        tx.execute(DELETE_EXPIRED_SQL, &[&plat, &acc, &g.now])
            .await?;
        if !tok.is_empty() {
            tx.execute(DELETE_BY_TOKEN_SQL, &[&tok]).await?;
        }
        let committed_hit = tx
            .query_opt(HAS_SESSION_SQL, &[&plat, &acc, &sid])
            .await?
            .is_some();
        let used = count(&tx, COUNT_USED_SQL, &[&plat, &acc, &g.day_start_ms]).await?;
        let other = count(
            &tx,
            COUNT_OTHER_PENDING_SQL,
            &[&plat, &acc, &g.now, &sid, &g.day_start_ms],
        )
        .await?;
        let out = if committed_hit {
            tx.execute(DELETE_BY_SESSION_SQL, &[&plat, &acc, &sid])
                .await?;
            CommitOutcome {
                recorded: false,
                duplicate: true,
                rejected: false,
                reason: None,
                persisted: true,
                used,
                pending: other,
            }
        } else if g.active.unwrap_or(false) && g.limit > 0 && used + other >= g.limit {
            CommitOutcome {
                recorded: false,
                duplicate: false,
                rejected: true,
                reason: Some("daily_session_limit".into()),
                persisted: false,
                used,
                pending: other,
            }
        } else {
            let inserted = tx
                .execute(INSERT_SQL, &[&plat, &acc, &dkey, &sid, &vid, &g.now])
                .await?
                > 0;
            tx.execute(DELETE_BY_SESSION_SQL, &[&plat, &acc, &sid])
                .await?;
            CommitOutcome {
                recorded: inserted,
                duplicate: !inserted,
                rejected: false,
                reason: None,
                persisted: true,
                used: used + inserted as i64,
                pending: other,
            }
        };
        tx.commit().await?;
        Ok(Some(out))
    }

    /// `releaseDailySessionReservationPgAsync(leaseToken)`.
    pub async fn release_reservation(&self, lease_token: &str) -> Result<bool> {
        let tok = clean(Some(lease_token));
        if tok.is_empty() {
            return Ok(false);
        }
        let c = self.store.db().write().await?;
        Ok(c.execute(DELETE_BY_TOKEN_SQL, &[&tok]).await? > 0)
    }

    /// `touchDailySessionReservationsPgAsync(leaseTokens, expiresAt)`.
    pub async fn touch_reservations(&self, tokens: &[String], expires_at: i64) -> Result<u64> {
        let toks: Vec<String> = tokens
            .iter()
            .map(|t| clean(Some(t)))
            .filter(|t| !t.is_empty())
            .collect();
        if toks.is_empty() {
            return Ok(0);
        }
        let c = self.store.db().write().await?;
        Ok(c
            .execute(
                "UPDATE vm_daily_session_reservations SET expires_at = $1 WHERE lease_token = ANY($2::text[])",
                &[&expires_at, &toks],
            )
            .await?)
    }

    /// `listActiveReservationsAsync(platform, now)` (table order).
    pub async fn list_active_reservations(
        &self,
        platform: &str,
        now: i64,
    ) -> Result<Vec<Reservation>> {
        let c = self.store.db().hot().await?;
        Ok(c.query(
            "SELECT lease_token, platform, account_key, session_id, vm_id, reserved_at, expires_at \
                 FROM vm_daily_session_reservations WHERE platform = $1 AND expires_at > $2",
            &[&clean(Some(platform)), &now],
        )
        .await?
        .iter()
        .map(|r| Reservation {
            lease_token: r.get(0),
            platform: r.get(1),
            account_key: r.get(2),
            session_id: r.get(3),
            vm_id: r.get(4),
            reserved_at: r.get(5),
            expires_at: r.get(6),
        })
        .collect())
    }
}
