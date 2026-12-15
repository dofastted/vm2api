//! `sticky_sessions`: conversation key → account / slot bindings. Port of
//! `src/lib/db/repos/sticky-repo.mjs` (async paths). Single-statement writes; the upsert keeps an
//! existing `device_id` when the new entry has none.

use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{js_trim, to_number};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StickyEntry {
    pub account_id: Option<String>,
    pub vm_id: Option<String>,
    pub session_id: Option<String>,
    pub device_id: Option<String>,
    pub bound_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub hits: i64,
    pub generation: i64,
    pub slot_index: Option<i64>,
}

impl StickyEntry {
    fn from_row(r: &Row) -> Self {
        StickyEntry {
            account_id: r.get("account_id"),
            vm_id: r.get("vm_id"),
            session_id: r.get("session_id"),
            device_id: r
                .get::<_, Option<String>>("device_id")
                .filter(|s| !s.is_empty()),
            bound_at: r.get("bound_at"),
            expires_at: r.get("expires_at"),
            hits: r.get::<_, Option<i64>>("hits").unwrap_or(0),
            generation: r.get("generation"),
            slot_index: r.get::<_, Option<i32>>("slot_index").map(i64::from),
        }
    }
}

/// Upsert input (`ent` of `upsertAsync(key, ent)`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct StickyInput {
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub vm_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    #[serde(default)]
    pub bound_at: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub hits: Option<i64>,
    #[serde(default)]
    pub generation: Value,
    #[serde(default)]
    pub slot_index: Value,
}

/// `removeByFilterAsync` filter.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct StickyFilter {
    #[serde(rename = "sessionId", default)]
    pub session_id: Option<String>,
    #[serde(rename = "machineId", default)]
    pub machine_id: Option<String>,
    #[serde(rename = "identityId", default)]
    pub identity_id: Option<String>,
    #[serde(rename = "scopeKind", default)]
    pub scope_kind: Option<String>,
    #[serde(rename = "nodeId", default)]
    pub node_id: Option<String>,
    #[serde(rename = "accountId", default)]
    pub account_id: Option<String>,
    #[serde(rename = "allowAll", default)]
    pub allow_all: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RemovedKeys {
    pub deleted: u64,
    pub keys: Vec<String>,
}

/// `escapeLikePattern`.
fn escape_like(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn nonempty(v: &Option<String>) -> &str {
    v.as_deref().unwrap_or("")
}

pub struct StickySessionsRepo {
    store: Store,
}

impl StickySessionsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get(&self, key: &str) -> Result<Option<StickyEntry>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_opt("SELECT * FROM sticky_sessions WHERE key = $1", &[&key])
                .await?
                .as_ref()
                .map(StickyEntry::from_row),
        )
    }

    /// `upsertAsync(key, ent)`.
    pub async fn upsert(&self, key: &str, e: &StickyInput) -> Result<()> {
        let generation = {
            let n = to_number(&e.generation);
            if n.is_nan() { 0 } else { n.trunc() as i64 }
        };
        let slot_index: Option<i32> = match &e.slot_index {
            Value::Null => None,
            v => Some(crate::loose::to_i32(to_number(v))?),
        };
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO sticky_sessions (key, account_id, vm_id, session_id, device_id, bound_at, expires_at, hits, generation, slot_index) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) ON CONFLICT (key) DO UPDATE SET \
             account_id = EXCLUDED.account_id, vm_id = EXCLUDED.vm_id, session_id = EXCLUDED.session_id, \
             device_id = COALESCE(EXCLUDED.device_id, sticky_sessions.device_id), bound_at = EXCLUDED.bound_at, \
             expires_at = EXCLUDED.expires_at, hits = EXCLUDED.hits, generation = EXCLUDED.generation, \
             slot_index = EXCLUDED.slot_index",
            &[
                &key,
                &e.account_id,
                &e.vm_id,
                &e.session_id,
                &e.device_id,
                &e.bound_at.unwrap_or_else(|| self.store.now_ms()),
                &e.expires_at,
                &e.hits.unwrap_or(0),
                &generation,
                &slot_index,
            ],
        )
        .await?;
        Ok(())
    }

    pub async fn remove(&self, key: &str) -> Result<()> {
        let c = self.store.db().write().await?;
        c.execute("DELETE FROM sticky_sessions WHERE key = $1", &[&key])
            .await?;
        Ok(())
    }

    /// `removeByAccountAsync({ accountId, vmId })`.
    pub async fn remove_by_account(
        &self,
        account_id: Option<&str>,
        vm_id: Option<&str>,
    ) -> Result<u64> {
        let acct = js_trim(account_id.unwrap_or("")).to_string();
        let vm = js_trim(vm_id.unwrap_or("")).to_string();
        if acct.is_empty() && vm.is_empty() {
            return Ok(0);
        }
        let c = self.store.db().write().await?;
        Ok(if !acct.is_empty() && !vm.is_empty() {
            c.execute(
                "DELETE FROM sticky_sessions WHERE account_id = $1 OR vm_id = $2",
                &[&acct, &vm],
            )
            .await?
        } else if !acct.is_empty() {
            c.execute(
                "DELETE FROM sticky_sessions WHERE account_id = $1",
                &[&acct],
            )
            .await?
        } else {
            c.execute("DELETE FROM sticky_sessions WHERE vm_id = $1", &[&vm])
                .await?
        })
    }

    /// `removeByFilterAsync(filter)`: `{ deleted, keys }` for cache invalidation and reset tombstones.
    pub async fn remove_by_filter(&self, f: &StickyFilter) -> Result<RemovedKeys> {
        let c = self.store.db().write().await?;
        let keys_of = |rows: Vec<Row>| {
            rows.iter()
                .map(|r| r.get::<_, String>(0))
                .collect::<Vec<_>>()
        };
        if f.allow_all {
            let keys = keys_of(
                c.query("DELETE FROM sticky_sessions RETURNING key", &[])
                    .await?,
            );
            return Ok(RemovedKeys {
                deleted: keys.len() as u64,
                keys,
            });
        }
        let scope = f.scope_kind.as_deref().unwrap_or("");
        let identity = nonempty(&f.identity_id);
        let sid = js_trim(if !nonempty(&f.session_id).is_empty() {
            nonempty(&f.session_id)
        } else if scope == "session" {
            identity
        } else {
            ""
        })
        .to_string();
        let mid = js_trim(if !nonempty(&f.machine_id).is_empty() {
            nonempty(&f.machine_id)
        } else if scope == "machine" {
            identity
        } else {
            ""
        })
        .to_string();
        let any = if scope.is_empty() && !identity.is_empty() {
            js_trim(identity).to_string()
        } else {
            String::new()
        };
        let vm = js_trim(nonempty(&f.node_id)).to_string();
        let acct = js_trim(nonempty(&f.account_id)).to_string();
        if sid.is_empty() && mid.is_empty() && any.is_empty() && vm.is_empty() && acct.is_empty() {
            return Ok(RemovedKeys::default());
        }
        let mut params: Vec<String> = Vec::new();
        let mut push = |v: String| {
            params.push(v);
            format!("${}", params.len())
        };
        let mut clauses = Vec::new();
        if !vm.is_empty() {
            clauses.push(format!("vm_id = {}", push(vm.clone())));
        }
        if !acct.is_empty() {
            clauses.push(format!("account_id = {}", push(acct.clone())));
        }
        let session_clause = |push: &mut dyn FnMut(String) -> String, t: &str| {
            let esc = escape_like(t);
            format!(
                "key = {} OR key = {} OR key LIKE {} ESCAPE '\\' OR key LIKE {} ESCAPE '\\' OR key = {}",
                push(format!("sess:{t}")),
                push(format!("family2:{t}")),
                push(format!("%:sess:{esc}")),
                push(format!("%:family:{esc}")),
                push(t.to_string())
            )
        };
        let machine_clause = |push: &mut dyn FnMut(String) -> String, t: &str| {
            let esc = escape_like(t);
            format!(
                "device_id = {} OR key = {} OR key LIKE {} ESCAPE '\\'",
                push(t.to_string()),
                push(format!("dev2:{t}")),
                push(format!("%:dev2:{esc}"))
            )
        };
        if !sid.is_empty() {
            clauses.push(format!("({})", session_clause(&mut push, &sid)));
        }
        if !mid.is_empty() {
            clauses.push(format!("({})", machine_clause(&mut push, &mid)));
        }
        if !any.is_empty() {
            let s = session_clause(&mut push, &any);
            let m = machine_clause(&mut push, &any);
            clauses.push(format!("({s} OR {m})"));
        }
        let refs: Vec<&(dyn ToSql + Sync)> =
            params.iter().map(|p| p as &(dyn ToSql + Sync)).collect();
        let keys = keys_of(
            c.query(
                &format!(
                    "DELETE FROM sticky_sessions WHERE {} RETURNING key",
                    clauses.join(" AND ")
                ),
                &refs,
            )
            .await?,
        );
        Ok(RemovedKeys {
            deleted: keys.len() as u64,
            keys,
        })
    }

    /// `purgeExpiredAsync(now)`.
    pub async fn purge_expired(&self, now_ms: Option<i64>) -> Result<u64> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let c = self.store.db().write().await?;
        Ok(
            c.execute("DELETE FROM sticky_sessions WHERE expires_at < $1", &[&now])
                .await?,
        )
    }

    /// `dropAliasKeysAsync()`: content fingerprints and device aliases are not conversation slots.
    pub async fn drop_alias_keys(&self) -> Result<u64> {
        let c = self.store.db().write().await?;
        Ok(c
            .execute(
                "DELETE FROM sticky_sessions WHERE key = 'envelope' OR key LIKE 'ch:%' OR key LIKE 'dev:%' \
                 OR key LIKE '%:envelope' OR key LIKE '%:ch:%' OR key LIKE '%:dev:%'",
                &[],
            )
            .await?)
    }

    /// `allAsync()`: key → entry.
    pub async fn all(&self) -> Result<BTreeMap<String, StickyEntry>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query("SELECT * FROM sticky_sessions", &[])
            .await?
            .iter()
            .map(|r| (r.get::<_, String>("key"), StickyEntry::from_row(r)))
            .collect())
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_one("SELECT COUNT(*)::int AS c FROM sticky_sessions", &[])
                .await?
                .get::<_, i32>(0) as i64,
        )
    }
}
