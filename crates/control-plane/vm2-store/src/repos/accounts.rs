//! `accounts` + `account_allocations`. Port of `src/lib/db/repos/accounts-repo.mjs` (async paths)
//! and of the batched quota write `AccountQuota._applyQuotaBatchToPg`
//! (`src/lib/pool/account-quota.mjs:497-700`) used by [`crate::flushers::QuotaFlusher`].
//! The usage/quota snapshots (`unified`, `last_blocked`, `last_cli_rate_limit`, `window_history`)
//! live in the `extra` JSON column.

use super::{Committed, committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, json_stringify, to_js_string, to_number, truthy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use tokio_postgres::Row;
use vm2_sched_helpers::dataplane::window::merge_quota;

pub const MAX_ALLOCATIONS_PER_ACCOUNT: i64 = 50;
/// `ALLOC_TRIM_EVERY` (account-quota.mjs:93): trim an account's allocation history every N inserts.
pub const ALLOC_TRIM_EVERY: u32 = 10;

fn default_unified() -> Value {
    json!({
        "5h": { "utilization": 0, "reset": null, "status": "active" },
        "7d": { "utilization": 0, "reset": null, "status": "active" },
        "representative_claim": null,
        "overage_status": null,
        "updated_at": null,
    })
}

/// `rowToAccount(row)`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AccountRecord {
    pub account_id: String,
    pub vm_id: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
    pub platform: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub status: String,
    pub priority: i64,
    pub rate_multiplier: f64,
    pub schedulable: bool,
    pub max_concurrency: Option<i64>,
    pub concurrency_override: i64,
    pub max_rpm: i64,
    pub rpm_override: i64,
    pub requests: i64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub cache_read_tokens: i64,
    pub cache_creation_tokens: i64,
    pub unified: Value,
    pub last_blocked: Value,
    pub last_cli_rate_limit: Value,
    pub window_history: Value,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|v| !v.is_empty())
}

impl AccountRecord {
    pub(crate) fn from_row(r: &Row) -> Self {
        let extra: Value = r
            .get::<_, Option<&str>>("extra")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(Value::Null);
        let ex = |k: &str| extra.get(k).filter(|v| !v.is_null()).cloned();
        let big = |c: &str| r.get::<_, Option<i64>>(c).unwrap_or(0);
        AccountRecord {
            account_id: r.get("id"),
            vm_id: r.get("vm_id"),
            email: r.get("email"),
            name: non_empty(r.get("name")),
            platform: non_empty(r.get("platform")).unwrap_or_else(|| "claude".into()),
            kind: non_empty(r.get("type")).unwrap_or_else(|| "oauth".into()),
            status: non_empty(r.get("status")).unwrap_or_else(|| "active".into()),
            priority: r
                .get::<_, Option<i32>>("priority")
                .map(i64::from)
                .unwrap_or(50),
            rate_multiplier: r.get::<_, Option<f64>>("rate_multiplier").unwrap_or(1.0),
            schedulable: r
                .get::<_, Option<i32>>("schedulable")
                .is_none_or(|v| v != 0),
            max_concurrency: r.get::<_, Option<i32>>("concurrency").map(i64::from),
            concurrency_override: (r.get::<_, Option<i32>>("concurrency_override").unwrap_or(0)
                != 0) as i64,
            max_rpm: r
                .get::<_, Option<i32>>("max_rpm")
                .map(i64::from)
                .unwrap_or(0),
            rpm_override: (r.get::<_, Option<i32>>("rpm_override").unwrap_or(0) != 0) as i64,
            requests: big("requests"),
            tokens_in: big("tokens_in"),
            tokens_out: big("tokens_out"),
            cache_read_tokens: big("cache_read_tokens"),
            cache_creation_tokens: big("cache_creation_tokens"),
            unified: ex("unified").unwrap_or_else(default_unified),
            last_blocked: ex("last_blocked").unwrap_or(Value::Null),
            last_cli_rate_limit: ex("last_cli_rate_limit").unwrap_or(Value::Null),
            window_history: ex("window_history").unwrap_or(Value::Null),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

/// `buildExtra(acc)` / `buildAccountExtraJson(acc)`.
pub fn build_extra(acc: &Map<String, Value>) -> String {
    let g = |k: &str| {
        acc.get(k)
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null)
    };
    let mut m = Map::new();
    m.insert("unified".into(), g("unified"));
    m.insert("last_blocked".into(), g("last_blocked"));
    m.insert("last_cli_rate_limit".into(), g("last_cli_rate_limit"));
    m.insert("window_history".into(), g("window_history"));
    json_stringify(&Value::Object(m))
}

fn merged_extra(acc: &Map<String, Value>, current: &str) -> String {
    let mut incoming = acc.clone();
    // Same legacy fallback as AccountRecord::from_row for an absent/invalid extra.
    if let Ok(Value::Object(stored)) = serde_json::from_str(current) {
        merge_quota(&mut incoming, &stored);
    }
    build_extra(&incoming)
}

/// One allocation sample (`formatAllocationRow`; absent `source` / `status_*` are omitted).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Allocation {
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub util_5h: Option<f64>,
    pub util_7d: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_5h: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_7d: Option<String>,
    pub claim: Option<String>,
    pub tokens_in: Option<i64>,
    pub tokens_out: Option<i64>,
}

/// Allocation input (`alloc` objects of `addAllocation` / the quota batch).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct AllocationInput {
    #[serde(default, deserialize_with = "crate::loose::opt_string")]
    pub at: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_string")]
    pub source: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_f64")]
    pub util_5h: Option<f64>,
    #[serde(default, deserialize_with = "crate::loose::opt_f64")]
    pub util_7d: Option<f64>,
    #[serde(default, deserialize_with = "crate::loose::opt_string")]
    pub status_5h: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_string")]
    pub status_7d: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_string")]
    pub claim: Option<String>,
    #[serde(default, deserialize_with = "crate::loose::opt_f64")]
    pub tokens_in: Option<f64>,
    #[serde(default, deserialize_with = "crate::loose::opt_f64")]
    pub tokens_out: Option<f64>,
}

/// `Math.trunc(Number(x) || 0)` for a present count (`null` stays `null`).
fn trunc_count(v: Option<f64>) -> Option<i64> {
    v.map(|n| if n.is_finite() { n.trunc() as i64 } else { 0 })
}

/// Session-window write-through (`_pendingWindows` entries).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct WindowUpdate {
    #[serde(rename = "accountId")]
    pub account_id: String,
    #[serde(rename = "vmId", default)]
    pub vm_id: Option<String>,
    #[serde(
        rename = "sessionWindowStart",
        default,
        deserialize_with = "crate::loose::opt_f64"
    )]
    pub session_window_start: Option<f64>,
    #[serde(
        rename = "sessionWindowEnd",
        default,
        deserialize_with = "crate::loose::opt_f64"
    )]
    pub session_window_end: Option<f64>,
    #[serde(rename = "sessionWindowStatus", default)]
    pub session_window_status: Option<String>,
    #[serde(rename = "updatedAt", default)]
    pub updated_at: Option<String>,
}

/// `toIsoMs(ms)`: ms epoch → ISO, clamped to the JS date range; `null` for ≤ 0 / NaN.
pub fn to_iso_ms(ms: Option<f64>) -> Option<String> {
    let n = ms?;
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    Some(iso_from_ms(n.min(8.64e15) as i64))
}

/// `acc.x ?? d` as a JS value coerced like the Node parameter.
fn acc_str(acc: &Map<String, Value>, k: &str) -> Option<String> {
    super::text_param(acc.get(k))
}

fn acc_int(acc: &Map<String, Value>, k: &str, d: f64) -> f64 {
    acc.get(k)
        .filter(|v| !v.is_null())
        .map(to_number)
        .unwrap_or(d)
}

/// (text columns, int4 columns, int8 columns) of an account row write.
type RowParams = (Vec<Option<String>>, Vec<i32>, Vec<i64>);

pub struct AccountsRepo {
    store: Store,
}

impl AccountsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get(&self, account_id: &str) -> Result<Option<AccountRecord>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query_opt("SELECT * FROM accounts WHERE id = $1", &[&account_id])
                .await?
                .as_ref()
                .map(AccountRecord::from_row),
        )
    }

    pub async fn list(&self) -> Result<Vec<AccountRecord>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query("SELECT * FROM accounts ORDER BY id", &[])
            .await?
            .iter()
            .map(AccountRecord::from_row)
            .collect())
    }

    fn row_params(&self, acc: &Map<String, Value>) -> Result<RowParams> {
        let id = acc_str(acc, "account_id");
        let name = acc_str(acc, "name")
            .or_else(|| acc_str(acc, "email"))
            .or_else(|| id.clone());
        let text = vec![
            id,
            acc_str(acc, "vm_id"),
            acc_str(acc, "email"),
            name,
            Some(acc_str(acc, "platform").unwrap_or_else(|| "claude".into())),
            Some(acc_str(acc, "type").unwrap_or_else(|| "oauth".into())),
            Some(acc_str(acc, "status").unwrap_or_else(|| "active".into())),
        ];
        let ints = vec![
            crate::loose::to_i32(acc_int(acc, "max_concurrency", 2.0))?,
            acc.get("concurrency_override").is_some_and(truthy) as i32,
            crate::loose::to_i32(acc_int(acc, "max_rpm", 0.0))?,
            acc.get("rpm_override").is_some_and(truthy) as i32,
        ];
        let bigs = vec![
            crate::loose::to_i64(acc_int(acc, "requests", 0.0))?,
            crate::loose::to_i64(acc_int(acc, "tokens_in", 0.0))?,
            crate::loose::to_i64(acc_int(acc, "tokens_out", 0.0))?,
            crate::loose::to_i64(acc_int(acc, "cache_read_tokens", 0.0))?,
            crate::loose::to_i64(acc_int(acc, "cache_creation_tokens", 0.0))?,
        ];
        Ok((text, ints, bigs))
    }

    /// `insertAsync(acc)`.
    pub async fn insert(
        &self,
        acc: &Map<String, Value>,
    ) -> Result<Committed<Option<AccountRecord>>> {
        let now = self.store.now_iso();
        let (t, i, b) = self.row_params(acc)?;
        let extra = build_extra(acc);
        let created = acc_str(acc, "created_at").unwrap_or_else(|| now.clone());
        let updated = acc_str(acc, "updated_at").unwrap_or_else(|| now.clone());
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "INSERT INTO accounts (id, vm_id, email, name, platform, type, status, concurrency, concurrency_override, \
                 max_rpm, rpm_override, requests, tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, \
                 extra, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, \
                 $15, $16, $17, $18, $19) RETURNING *",
                &[
                    &t[0], &t[1], &t[2], &t[3], &t[4], &t[5], &t[6], &i[0], &i[1], &i[2], &i[3], &b[0], &b[1], &b[2],
                    &b[3], &b[4], &extra, &created, &updated,
                ],
            )
            .await?;
        Ok(committed(
            row.as_ref().map(AccountRecord::from_row),
            &["accounts"],
        ))
    }

    /// `saveAsync(acc)`: full-row save of a mutated account object.
    pub async fn save(&self, acc: &Map<String, Value>) -> Result<Committed<Option<AccountRecord>>> {
        let (t, i, b) = self.row_params(acc)?;
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let Some(current) = tx
            .query_opt(
                "SELECT extra FROM accounts WHERE id = $1 FOR UPDATE",
                &[&t[0]],
            )
            .await?
        else {
            return Ok(committed(None, &["accounts"]));
        };
        let extra = merged_extra(acc, current.get(0));
        let row = tx
            .query_opt(
                "UPDATE accounts SET vm_id = $1, email = $2, name = $3, type = $4, concurrency = $5, \
                 concurrency_override = $6, max_rpm = $7, rpm_override = $8, requests = $9, tokens_in = $10, \
                 tokens_out = $11, cache_read_tokens = $12, cache_creation_tokens = $13, extra = $14, updated_at = GREATEST(updated_at, $15) \
                 WHERE id = $16 RETURNING *",
                &[
                    &t[1], &t[2], &t[3], &t[5], &i[0], &i[1], &i[2], &i[3], &b[0], &b[1], &b[2], &b[3], &b[4], &extra,
                    &self.store.now_iso(), &t[0],
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(committed(
            row.as_ref().map(AccountRecord::from_row),
            &["accounts"],
        ))
    }

    /// `removeAsync(accountId)` (allocations first, one transaction).
    pub async fn remove(&self, account_id: &str) -> Result<Committed<bool>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "DELETE FROM account_allocations WHERE account_id = $1",
            &[&account_id],
        )
        .await?;
        let n = tx
            .execute("DELETE FROM accounts WHERE id = $1", &[&account_id])
            .await?;
        tx.commit().await?;
        Ok(committed_if(n > 0, n > 0, &["accounts"]))
    }

    /// `addAllocationAsync(accountId, alloc, { max })`: insert, then keep the newest `max`.
    pub async fn add_allocation(
        &self,
        account_id: &str,
        alloc: &AllocationInput,
        max: Option<i64>,
    ) -> Result<()> {
        let max = max.unwrap_or(MAX_ALLOCATIONS_PER_ACCOUNT);
        let at = alloc
            .at
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.store.now_iso());
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO account_allocations (account_id, at, source, util_5h, util_7d, status_5h, status_7d, claim, tokens_in, tokens_out) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
            &[
                &account_id,
                &at,
                &alloc.source,
                &alloc.util_5h,
                &alloc.util_7d,
                &alloc.status_5h,
                &alloc.status_7d,
                &alloc.claim,
                &alloc.tokens_in.map(crate::loose::to_i64).transpose()?,
                &alloc.tokens_out.map(crate::loose::to_i64).transpose()?,
            ],
        )
        .await?;
        c.execute(
            "DELETE FROM account_allocations WHERE account_id = $1 AND id NOT IN (\
             SELECT id FROM account_allocations WHERE account_id = $1 ORDER BY id DESC LIMIT $2)",
            &[&account_id, &max],
        )
        .await?;
        Ok(())
    }

    /// `recentAllocationsAsync(accountId, limit = 5)`: oldest → newest.
    pub async fn recent_allocations(
        &self,
        account_id: &str,
        limit: i64,
    ) -> Result<Vec<Allocation>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT * FROM account_allocations WHERE account_id = $1 ORDER BY id DESC LIMIT $2",
                &[&account_id, &limit],
            )
            .await?;
        Ok(rows
            .iter()
            .rev()
            .map(|r| Allocation {
                at: r.get("at"),
                source: r.get("source"),
                util_5h: r.get("util_5h"),
                util_7d: r.get("util_7d"),
                status_5h: r.get("status_5h"),
                status_7d: r.get("status_7d"),
                claim: r.get("claim"),
                tokens_in: r.get("tokens_in"),
                tokens_out: r.get("tokens_out"),
            })
            .collect())
    }

    pub async fn allocation_count(&self, account_id: &str) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one(
            "SELECT COUNT(*)::int AS c FROM account_allocations WHERE account_id = $1",
            &[&account_id],
        )
        .await?
        .get::<_, i32>(0) as i64)
    }

    /// `_applyQuotaBatchToPg(accounts, windows, allocs)`: dirty accounts as one UNNEST upsert
    /// (counters never go backwards: `GREATEST`), session windows as one UNNEST update (+ runtime
    /// vm binding), allocations as one UNNEST insert and a lateral trim for `trim` accounts.
    pub async fn apply_quota_batch(
        &self,
        accounts: &[Map<String, Value>],
        windows: &[WindowUpdate],
        allocs: &[(String, AllocationInput)],
        trim: &[String],
    ) -> Result<()> {
        let now = self.store.now_iso();
        let mut c = self.store.db().write().await?;
        if !accounts.is_empty() {
            let mut cols_t: Vec<Vec<Option<String>>> = vec![Vec::new(); 7];
            let mut cols_i: Vec<Vec<i32>> = vec![Vec::new(); 4];
            let mut cols_b: Vec<Vec<i64>> = vec![Vec::new(); 5];
            let mut extras = Vec::new();
            let mut created = Vec::new();
            let mut updated = Vec::new();
            for acc in accounts {
                let id = acc
                    .get("account_id")
                    .map(to_js_string)
                    .unwrap_or_else(|| "undefined".into());
                let s = |k: &str, d: &str| acc_str(acc, k).unwrap_or_else(|| d.to_string());
                cols_t[0].push(Some(id.clone()));
                cols_t[1].push(acc_str(acc, "vm_id"));
                cols_t[2].push(acc_str(acc, "email"));
                cols_t[3].push(Some(
                    acc_str(acc, "name")
                        .or_else(|| acc_str(acc, "email"))
                        .unwrap_or(id),
                ));
                cols_t[4].push(Some(s("platform", "claude")));
                cols_t[5].push(Some(s("type", "oauth")));
                cols_t[6].push(Some(s("status", "active")));
                let t = |k: &str, d: f64| {
                    let n = acc_int(acc, k, d);
                    if n.is_finite() { n.trunc() } else { 0.0 }
                };
                cols_i[0].push(t("max_concurrency", 2.0) as i32);
                cols_i[1].push(acc.get("concurrency_override").is_some_and(truthy) as i32);
                cols_i[2].push(t("max_rpm", 0.0) as i32);
                cols_i[3].push(acc.get("rpm_override").is_some_and(truthy) as i32);
                for (j, k) in [
                    "requests",
                    "tokens_in",
                    "tokens_out",
                    "cache_read_tokens",
                    "cache_creation_tokens",
                ]
                .iter()
                .enumerate()
                {
                    cols_b[j].push(t(k, 0.0) as i64);
                }
                extras.push(build_extra(acc));
                created.push(acc_str(acc, "created_at").unwrap_or_else(|| now.clone()));
                updated.push(acc_str(acc, "updated_at").unwrap_or_else(|| now.clone()));
            }
            // UPSERT locks even a concurrently inserted account. On conflict leave extra in
            // place until we have reconciled the locked value with this process's hot copy.
            let tx = c.transaction().await?;
            let current = tx.query(
                "INSERT INTO accounts (id, vm_id, email, name, platform, type, status, concurrency, concurrency_override, \
                 max_rpm, rpm_override, requests, tokens_in, tokens_out, cache_read_tokens, cache_creation_tokens, extra, \
                 created_at, updated_at) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], \
                 $6::text[], $7::text[], $8::integer[], $9::integer[], $10::integer[], $11::integer[], $12::bigint[], \
                 $13::bigint[], $14::bigint[], $15::bigint[], $16::bigint[], $17::text[], $18::text[], $19::text[]) ORDER BY 1 \
                 ON CONFLICT (id) DO UPDATE SET vm_id = COALESCE(EXCLUDED.vm_id, accounts.vm_id), \
                 email = COALESCE(EXCLUDED.email, accounts.email), \
                 name = CASE WHEN EXCLUDED.name <> '' THEN EXCLUDED.name ELSE accounts.name END, type = EXCLUDED.type, \
                 concurrency = EXCLUDED.concurrency, concurrency_override = EXCLUDED.concurrency_override, \
                 max_rpm = EXCLUDED.max_rpm, rpm_override = EXCLUDED.rpm_override, \
                 requests = GREATEST(COALESCE(accounts.requests, 0), EXCLUDED.requests), \
                 tokens_in = GREATEST(COALESCE(accounts.tokens_in, 0), EXCLUDED.tokens_in), \
                 tokens_out = GREATEST(COALESCE(accounts.tokens_out, 0), EXCLUDED.tokens_out), \
                 cache_read_tokens = GREATEST(COALESCE(accounts.cache_read_tokens, 0), EXCLUDED.cache_read_tokens), \
                 cache_creation_tokens = GREATEST(COALESCE(accounts.cache_creation_tokens, 0), EXCLUDED.cache_creation_tokens), \
                 updated_at = GREATEST(accounts.updated_at, EXCLUDED.updated_at) RETURNING id, extra",
                &[
                    &cols_t[0], &cols_t[1], &cols_t[2], &cols_t[3], &cols_t[4], &cols_t[5], &cols_t[6], &cols_i[0],
                    &cols_i[1], &cols_i[2], &cols_i[3], &cols_b[0], &cols_b[1], &cols_b[2], &cols_b[3], &cols_b[4],
                    &extras, &created, &updated,
                ],
            )
            .await?;
            let by_id: HashMap<_, _> = cols_t[0]
                .iter()
                .flatten()
                .map(String::as_str)
                .zip(accounts)
                .collect();
            let mut ids = Vec::new();
            let mut merged = Vec::new();
            for row in &current {
                let id: &str = row.get("id");
                let before: &str = row.get("extra");
                let after = merged_extra(by_id[id], before);
                if after != before {
                    ids.push(id);
                    merged.push(after);
                }
            }
            if !ids.is_empty() {
                tx.execute(
                    "UPDATE accounts a SET extra = v.extra FROM UNNEST($1::text[], $2::text[]) AS v(id, extra) WHERE a.id = v.id",
                    &[&ids, &merged],
                ).await?;
            }
            tx.commit().await?;
        }
        if !windows.is_empty() {
            let mut ids = Vec::new();
            let mut vms: Vec<Option<String>> = Vec::new();
            let mut starts: Vec<Option<String>> = Vec::new();
            let mut ends: Vec<Option<String>> = Vec::new();
            let mut statuses: Vec<Option<String>> = Vec::new();
            let mut upd = Vec::new();
            let (mut rt_ids, mut rt_vms, mut rt_upd) = (Vec::new(), Vec::new(), Vec::new());
            for w in windows {
                let u = w
                    .updated_at
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| now.clone());
                ids.push(w.account_id.clone());
                vms.push(w.vm_id.clone());
                starts.push(to_iso_ms(w.session_window_start));
                ends.push(to_iso_ms(w.session_window_end));
                statuses.push(w.session_window_status.clone());
                upd.push(u.clone());
                if let Some(vm) = w.vm_id.as_ref().filter(|v| !v.is_empty()) {
                    rt_ids.push(w.account_id.clone());
                    rt_vms.push(vm.clone());
                    rt_upd.push(u);
                }
            }
            c.execute(
                "UPDATE accounts AS a SET vm_id = COALESCE(v.vm_id, a.vm_id), session_window_start = v.session_window_start, \
                 session_window_end = v.session_window_end, session_window_status = v.session_window_status, \
                 updated_at = GREATEST(a.updated_at, v.updated_at) FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[]) \
                 AS v(id, vm_id, session_window_start, session_window_end, session_window_status, updated_at) WHERE a.id = v.id",
                &[&ids, &vms, &starts, &ends, &statuses, &upd],
            )
            .await?;
            if !rt_ids.is_empty() {
                c.execute(
                    "INSERT INTO account_runtime (account_id, vm_id, status, model_states_json, credential_generation, updated_at) \
                     SELECT v.account_id, v.vm_id, 'unknown', '{}', 0, v.updated_at \
                     FROM UNNEST($1::text[], $2::text[], $3::text[]) AS v(account_id, vm_id, updated_at) \
                     ON CONFLICT (account_id) DO UPDATE SET vm_id = COALESCE(EXCLUDED.vm_id, account_runtime.vm_id), \
                     updated_at = EXCLUDED.updated_at",
                    &[&rt_ids, &rt_vms, &rt_upd],
                )
                .await?;
            }
        }
        if !allocs.is_empty() {
            let mut ids = Vec::new();
            let mut ats = Vec::new();
            let mut sources = Vec::new();
            let (mut u5, mut u7) = (Vec::new(), Vec::new());
            let (mut s5, mut s7) = (Vec::new(), Vec::new());
            let mut claims = Vec::new();
            let (mut tin, mut tout) = (Vec::new(), Vec::new());
            for (id, a) in allocs {
                ids.push(id.clone());
                ats.push(
                    a.at.clone()
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| now.clone()),
                );
                sources.push(a.source.clone());
                u5.push(a.util_5h);
                u7.push(a.util_7d);
                s5.push(a.status_5h.clone());
                s7.push(a.status_7d.clone());
                claims.push(a.claim.clone());
                tin.push(trunc_count(a.tokens_in));
                tout.push(trunc_count(a.tokens_out));
            }
            c.execute(
                "INSERT INTO account_allocations (account_id, at, source, util_5h, util_7d, status_5h, status_7d, claim, \
                 tokens_in, tokens_out) SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::double precision[], \
                 $5::double precision[], $6::text[], $7::text[], $8::text[], $9::bigint[], $10::bigint[])",
                &[&ids, &ats, &sources, &u5, &u7, &s5, &s7, &claims, &tin, &tout],
            )
            .await?;
        }
        if !trim.is_empty() {
            c.execute(
                "DELETE FROM account_allocations WHERE id IN (SELECT old.id FROM unnest($1::text[]) AS a(account_id) \
                 CROSS JOIN LATERAL (SELECT id FROM account_allocations WHERE account_id = a.account_id \
                 ORDER BY id DESC OFFSET $2::integer) old)",
                &[&trim.to_vec(), &(MAX_ALLOCATIONS_PER_ACCOUNT as i32)],
            )
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const OLD: &str = "2026-12-22T05:40:09.496Z";
    const PROBE: &str = "2026-12-22T06:49:48.776Z";
    const HEADER: &str = "2026-12-22T06:52:16.000Z";

    #[tokio::test]
    async fn quota_batch_preserves_concurrent_probe_and_accepts_newer_header() {
        let Ok(url) = std::env::var("TEST_PG_URL") else {
            return;
        };
        let pool = gateway_store::build_pg_pool(&url, 1).unwrap();
        // One connection, so the repository sees only this test's session-local table.
        let ddl = include_str!("../../../../../migrations/001_init.sql")
            .split_once("CREATE TABLE IF NOT EXISTS accounts (")
            .unwrap()
            .1
            .split_once(");")
            .unwrap()
            .0;
        pool.get()
            .await
            .unwrap()
            .batch_execute(&format!("CREATE TEMP TABLE accounts ({ddl})"))
            .await
            .unwrap();
        let store = Store::new(
            crate::pool::Db::from_pool(pool),
            Arc::new(crate::time::SystemClock),
            crate::config::CacheConfig {
                disabled: true,
                ..crate::config::CacheConfig::from_env()
            },
            crate::secure::SecretBox::new(None),
        );
        let repo = store.accounts();
        let snapshot = |at: &str| {
            json!({
                "account_id":"a", "updated_at":at,
                "unified": {
                    "updated_at":at, "last_probe":{"ok":true,"at":at},
                    "official":{"updated_at":at, "5h":{"utilization":0.25}, "7d":{"utilization":0.5}},
                    "headers":{"sampled_at":at, "5h":{"sampled_at":at}, "7d":{"sampled_at":at}},
                    "quota_observed_at":{"official":{"5h":at,"7d":at},"headers":{"5h":at,"7d":at}}
                }
            })
        };
        let mut stale = snapshot(OLD);
        stale["unified"]["official"]["7d"]["utilization"] = json!(0.1);
        let probe = snapshot(PROBE);
        repo.apply_quota_batch(&[probe.as_object().unwrap().clone()], &[], &[], &[])
            .await
            .unwrap();
        let flusher = crate::flushers::QuotaFlusher::new(store);
        for fresh_header in [false, true] {
            if fresh_header {
                let u = &mut stale["unified"];
                u["updated_at"] = json!(HEADER);
                u["headers"]["5h"] = json!({"sampled_at":HEADER,"utilization":0.75});
                u["headers"]["sampled_at"] = json!(HEADER);
                u["quota_observed_at"]["headers"]["5h"] = json!(HEADER);
            }
            flusher.account(stale.as_object().unwrap().clone());
            flusher.window(WindowUpdate {
                account_id: "a".into(),
                updated_at: Some(OLD.into()),
                ..Default::default()
            });
            flusher.flush().await.unwrap();
            let row = repo.get("a").await.unwrap().unwrap();
            assert_eq!(row.unified["last_probe"]["at"], PROBE);
            assert!(row.updated_at.as_deref() >= Some(PROBE));
            assert_eq!(row.unified["official"], probe["unified"]["official"]);
            assert_eq!(row.unified["headers"]["7d"]["sampled_at"], PROBE);
            let expected = if fresh_header { HEADER } else { PROBE };
            assert_eq!(row.unified["headers"]["5h"]["sampled_at"], expected);
            assert_eq!(row.unified["quota_observed_at"]["headers"]["5h"], expected);
        }
    }
}
