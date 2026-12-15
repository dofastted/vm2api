//! Account runtime state: persistent scheduling fields on `accounts` (ISO TEXT) merged with the
//! worker transients of `account_runtime`, exposed in the historical ms-epoch shape. Port of
//! `src/lib/db/repos/account-runtime-repo.mjs`.
//!
//! Every Node mutation (`upsert`, `markCooldown`, `clear*Cooldown`, `rollbackCooldown`,
//! `updateWindow`, `clearExpired`) read the merged state, changed it in JS and wrote it back with
//! no lock — atomic only because Node had one thread. Here each runs in one transaction holding
//! `pg_advisory_xact_lock(hashtext('vm2store:account_runtime'), hashtext(account_id))`, re-reading
//! the state under the lock (DIFFERENCES.md #15).

use super::accounts::AccountRecord;
use super::{Committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::{iso_from_ms, json_stringify, parse_date_ms, to_number, truthy};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use tokio_postgres::Row;

const ACCOUNT_SNAPSHOT_COLS: &str = "id, vm_id, email, name, platform, type, status, schedulable, priority, \
     rate_multiplier, concurrency, concurrency_override, max_rpm, rpm_override, requests, tokens_in, tokens_out, \
     cache_read_tokens, cache_creation_tokens, extra, updated_at, load_factor, last_used_at, created_at, \
     temp_unschedulable_until, temp_unschedulable_reason, rate_limited_at, rate_limit_reset_at, overload_until, \
     session_window_start, session_window_end, session_window_status";
const RUNTIME_SNAPSHOT_COLS: &str = "account_id, vm_id, status, updated_at, model_states_json, credential_generation, \
     refresh_status, worker_heartbeat_at, worker_status_json";
const SNAPSHOT_SELECT: &str = "SELECT a.id, a.vm_id, a.email, a.name, a.platform, a.type, a.status, a.schedulable, \
     a.priority, a.rate_multiplier, a.concurrency, a.concurrency_override, a.max_rpm, a.rpm_override, a.requests, \
     a.tokens_in, a.tokens_out, a.cache_read_tokens, a.cache_creation_tokens, a.extra, a.updated_at, a.load_factor, \
     a.last_used_at, a.created_at, a.temp_unschedulable_until, a.temp_unschedulable_reason, a.rate_limited_at, \
     a.rate_limit_reset_at, a.overload_until, a.session_window_start, a.session_window_end, a.session_window_status, \
     r.account_id AS rt_account_id, r.vm_id AS rt_vm_id, r.status AS rt_status, r.updated_at AS rt_updated_at, \
     r.model_states_json, r.credential_generation, r.refresh_status, r.worker_heartbeat_at, r.worker_status_json";
const SNAPSHOT_BATCH_CHUNK: usize = 500;

fn filtered_snapshot_sql() -> String {
    format!(
        "{SNAPSHOT_SELECT} FROM (SELECT {ACCOUNT_SNAPSHOT_COLS} FROM accounts WHERE id = ANY($1::text[])) a \
         FULL JOIN (SELECT {RUNTIME_SNAPSHOT_COLS} FROM account_runtime WHERE account_id = ANY($1::text[])) r \
         ON r.account_id = a.id"
    )
}

/// `AUTH_COOLDOWN`: stale-access 401 / 403 permission.
fn is_auth_reason(s: &str) -> bool {
    let l = s.to_lowercase();
    l.contains("authentication_failed_after_refresh") || l.contains("permission_denied")
}

/// `GRANT_REVOKE_COOLDOWN`.
fn is_grant_revoke_reason(s: &str) -> bool {
    let l = s.to_lowercase();
    [
        "oauth_revoked",
        "oauth_invalid_grant",
        "invalid_grant",
        "token has been revoked",
        "token_revoked",
        "invalidated oauth token",
        "oauth_no_refresh",
    ]
    .iter()
    .any(|p| l.contains(p))
}

/// Merged runtime state (`mergeState`), ms-epoch numbers.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeState {
    pub account_id: Option<String>,
    pub vm_id: Option<String>,
    pub status: String,
    pub priority: i64,
    pub weight: i64,
    pub cooldown_until: Option<i64>,
    pub cooldown_reason: Option<String>,
    pub model_states: Value,
    pub last_used_at: Option<i64>,
    pub credential_generation: i64,
    pub refresh_status: Option<String>,
    pub worker_heartbeat_at: Option<i64>,
    pub worker_status: Value,
    pub rate_limited_at: Option<i64>,
    pub rate_limit_reset_at: Option<i64>,
    pub overload_until: Option<i64>,
    pub session_window_start: Option<i64>,
    pub session_window_end: Option<i64>,
    pub session_window_status: Option<String>,
    pub updated_at: Option<String>,
}

impl RuntimeState {
    pub fn is_auth_cooldown(&self) -> bool {
        is_auth_reason(self.cooldown_reason.as_deref().unwrap_or(""))
    }

    /// `isGrantRevokeCooldown(state)`.
    pub fn is_grant_revoke_cooldown(&self) -> bool {
        let reason = self.cooldown_reason.as_deref().unwrap_or("");
        is_grant_revoke_reason(reason)
            || (self.status == "disabled"
                && is_grant_revoke_reason(if reason.is_empty() {
                    &self.status
                } else {
                    reason
                }))
    }

    fn to_map(&self) -> Map<String, Value> {
        match serde_json::to_value(self) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        }
    }
}

/// One snapshot entry (`{ account, state }`; the full listing adds `runtime` = `state`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub account: Option<AccountRecord>,
    pub state: Option<RuntimeState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeState>,
}

fn to_ms(iso: Option<String>) -> Option<i64> {
    parse_date_ms(&iso?)
}

fn parse_json(raw: Option<String>, fallback: Value) -> Value {
    match raw {
        None => fallback,
        Some(s) => serde_json::from_str(&s).unwrap_or(fallback),
    }
}

/// `decodeSnapshotRow(row)`.
fn decode_snapshot_row(r: &Row) -> (Option<String>, Snapshot) {
    let acc_id: Option<String> = r.get("id");
    let rt_id: Option<String> = r.get("rt_account_id");
    let has_acc = acc_id.is_some();
    let has_rt = rt_id.is_some();
    let account = has_acc.then(|| AccountRecord::from_row(r));
    let state = if !has_acc && !has_rt {
        None
    } else {
        let a = |c: &str| -> Option<String> { if has_acc { r.get(c) } else { None } };
        let ai = |c: &str| -> Option<i32> { if has_acc { r.get(c) } else { None } };
        let rt = |c: &str| -> Option<String> { if has_rt { r.get(c) } else { None } };
        Some(RuntimeState {
            account_id: rt_id.clone().or_else(|| acc_id.clone()),
            vm_id: rt("rt_vm_id").or_else(|| a("vm_id")),
            status: rt("rt_status")
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "unknown".into()),
            priority: ai("priority").unwrap_or(0) as i64,
            weight: ai("load_factor").unwrap_or(0).max(0) as i64,
            cooldown_until: to_ms(a("temp_unschedulable_until")),
            cooldown_reason: a("temp_unschedulable_reason").filter(|s| !s.is_empty()),
            model_states: parse_json(rt("model_states_json"), Value::Object(Map::new())),
            last_used_at: to_ms(a("last_used_at")),
            credential_generation: if has_rt {
                r.get::<_, Option<i64>>("credential_generation")
                    .unwrap_or(0)
            } else {
                0
            },
            refresh_status: rt("refresh_status").filter(|s| !s.is_empty()),
            worker_heartbeat_at: if has_rt {
                r.get("worker_heartbeat_at")
            } else {
                None
            },
            worker_status: parse_json(rt("worker_status_json"), Value::Null),
            rate_limited_at: to_ms(a("rate_limited_at")),
            rate_limit_reset_at: to_ms(a("rate_limit_reset_at")),
            overload_until: to_ms(a("overload_until")),
            session_window_start: to_ms(a("session_window_start")),
            session_window_end: to_ms(a("session_window_end")),
            session_window_status: a("session_window_status").filter(|s| !s.is_empty()),
            updated_at: rt("rt_updated_at").or_else(|| a("updated_at")),
        })
    };
    (
        acc_id.or(rt_id),
        Snapshot {
            account,
            state,
            runtime: None,
        },
    )
}

/// `toIso(ms)`.
fn to_iso(v: Option<&Value>) -> Option<String> {
    let n = to_number(v.unwrap_or(&Value::Null));
    let n = match v {
        None => f64::NAN,
        Some(_) => n,
    };
    if !n.is_finite() || n <= 0.0 {
        return None;
    }
    Some(iso_from_ms(n.min(8.64e15).trunc() as i64))
}

fn nn<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k).filter(|v| !v.is_null())
}

fn text(v: Option<&Value>) -> Option<String> {
    super::text_param(v)
}

/// Heartbeat input (`writeHeartbeat`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct HeartbeatInput {
    pub account_id: String,
    pub vm_id: String,
    pub status: String,
    pub worker_heartbeat_at: i64,
    #[serde(default)]
    pub worker_status: Option<Value>,
    #[serde(default)]
    pub credential_generation: i64,
    #[serde(default)]
    pub refresh_status: Option<String>,
}

/// `markCooldown` options.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CooldownInput {
    #[serde(rename = "vmId", default)]
    pub vm_id: Option<String>,
    #[serde(default)]
    pub until: Value,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

/// `updateWindow` options: each `Some` field is written (`Some(Value::Null)` clears).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct WindowPatch {
    #[serde(rename = "vmId", default)]
    pub vm_id: Option<String>,
    #[serde(
        rename = "rateLimitedAt",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub rate_limited_at: crate::loose::Patch<Value>,
    #[serde(
        rename = "rateLimitResetAt",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub rate_limit_reset_at: crate::loose::Patch<Value>,
    #[serde(
        rename = "overloadUntil",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub overload_until: crate::loose::Patch<Value>,
    #[serde(
        rename = "sessionWindowStart",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub session_window_start: crate::loose::Patch<Value>,
    #[serde(
        rename = "sessionWindowEnd",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub session_window_end: crate::loose::Patch<Value>,
    #[serde(
        rename = "sessionWindowStatus",
        default,
        deserialize_with = "crate::loose::patch_value"
    )]
    pub session_window_status: crate::loose::Patch<Value>,
}

fn patch_into(m: &mut Map<String, Value>, k: &str, p: &crate::loose::Patch<Value>) {
    if let Some(v) = p {
        m.insert(k.into(), v.clone().unwrap_or(Value::Null));
    }
}

pub struct AccountRuntimeRepo {
    store: Store,
}

const TABLES: &[&str] = &["accounts", "account_runtime"];

impl AccountRuntimeRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    async fn snapshot_on(
        c: &impl tokio_postgres::GenericClient,
        ids: &[String],
    ) -> Result<BTreeMap<String, Snapshot>> {
        let mut out = BTreeMap::new();
        let sql = filtered_snapshot_sql();
        for chunk in ids.chunks(SNAPSHOT_BATCH_CHUNK) {
            for row in c.query(&sql, &[&chunk.to_vec()]).await? {
                let (key, snap) = decode_snapshot_row(&row);
                if let Some(k) = key {
                    out.insert(k, snap);
                }
            }
        }
        Ok(out)
    }

    /// `schedulingSnapshotAsync(accountIds)`: id → `{ account, state }`.
    pub async fn scheduling_snapshot(
        &self,
        account_ids: &[String],
    ) -> Result<BTreeMap<String, Snapshot>> {
        let mut uniq: Vec<String> = Vec::new();
        for id in account_ids {
            if !id.is_empty() && !uniq.contains(id) {
                uniq.push(id.clone());
            }
        }
        if uniq.is_empty() {
            return Ok(BTreeMap::new());
        }
        let c = self.store.db().hot().await?;
        Self::snapshot_on(&**c, &uniq).await
    }

    /// `listAllSnapshotsAsync()` (`accounts FULL JOIN account_runtime`).
    pub async fn list_all_snapshots(&self) -> Result<BTreeMap<String, Snapshot>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                &format!("{SNAPSHOT_SELECT} FROM accounts a FULL JOIN account_runtime r ON r.account_id = a.id"),
                &[],
            )
            .await?;
        let mut out = BTreeMap::new();
        for row in &rows {
            let (key, mut snap) = decode_snapshot_row(row);
            snap.runtime = snap.state.clone();
            if let Some(k) = key {
                out.insert(k, snap);
            }
        }
        Ok(out)
    }

    /// `get(accountId)`: merged state or `None`.
    pub async fn get(&self, account_id: &str) -> Result<Option<RuntimeState>> {
        Ok(self
            .scheduling_snapshot(&[account_id.to_string()])
            .await?
            .remove(account_id)
            .and_then(|s| s.state))
    }

    /// `getMany(accountIds)`.
    pub async fn get_many(&self, account_ids: &[String]) -> Result<BTreeMap<String, RuntimeState>> {
        Ok(self
            .scheduling_snapshot(account_ids)
            .await?
            .into_values()
            .filter_map(|s| {
                let st = s.state?;
                Some((st.account_id.clone()?, st))
            })
            .collect())
    }

    /// `list()`: every merged state.
    pub async fn list(&self) -> Result<Vec<RuntimeState>> {
        Ok(self
            .list_all_snapshots()
            .await?
            .into_values()
            .filter_map(|s| s.state)
            .collect())
    }

    /// `writeHeartbeat(input)`: never moves a heartbeat backwards; keeps sticky statuses
    /// (`disabled` / `cooldown` / `rate_limited`).
    pub async fn write_heartbeat(&self, h: &HeartbeatInput) -> Result<()> {
        let c = self.store.db().write().await?;
        c.execute(
            "INSERT INTO account_runtime (account_id, vm_id, status, worker_heartbeat_at, worker_status_json, \
             credential_generation, refresh_status, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT(account_id) DO UPDATE SET status = CASE WHEN account_runtime.status IN ('disabled','cooldown','rate_limited') \
             THEN account_runtime.status ELSE excluded.status END, worker_heartbeat_at = excluded.worker_heartbeat_at, \
             worker_status_json = excluded.worker_status_json, \
             credential_generation = GREATEST(account_runtime.credential_generation, excluded.credential_generation), \
             refresh_status = excluded.refresh_status, updated_at = excluded.updated_at \
             WHERE COALESCE(account_runtime.worker_heartbeat_at, 0) <= excluded.worker_heartbeat_at",
            &[
                &h.account_id,
                &h.vm_id,
                &h.status,
                &h.worker_heartbeat_at,
                &h.worker_status.as_ref().map(json_stringify),
                &h.credential_generation,
                &h.refresh_status,
                &self.store.now_iso(),
            ],
        )
        .await?;
        Ok(())
    }

    /// Run `f(current)` → input under the per-account lock and apply it like Node's `upsert`.
    async fn modify<F>(&self, account_id: &str, f: F) -> Result<Committed<Option<RuntimeState>>>
    where
        F: FnOnce(Option<RuntimeState>) -> Option<Map<String, Value>>,
    {
        let now_iso = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('vm2store:account_runtime'), hashtext($1))",
            &[&account_id],
        )
        .await?;
        let current = Self::snapshot_on(&*tx, &[account_id.to_string()])
            .await?
            .remove(account_id)
            .and_then(|s| s.state);
        let Some(input) = f(current.clone()) else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let out = Self::apply_upsert(&tx, current, &input, &now_iso).await?;
        tx.commit().await?;
        let changed = out.is_some();
        Ok(committed_if(out, changed, TABLES))
    }

    /// Body of `upsert(input)` on an open transaction.
    async fn apply_upsert(
        tx: &tokio_postgres::Transaction<'_>,
        current: Option<RuntimeState>,
        input: &Map<String, Value>,
        now_iso: &str,
    ) -> Result<Option<RuntimeState>> {
        if !input.get("account_id").is_some_and(truthy) || !input.get("vm_id").is_some_and(truthy) {
            return Ok(None);
        }
        let cur = current.map(|c| c.to_map()).unwrap_or_default();
        let mut next = cur.clone();
        for (k, v) in input {
            next.insert(k.clone(), v.clone());
        }
        let status = nn(input, "status")
            .or_else(|| nn(&cur, "status"))
            .cloned()
            .unwrap_or_else(|| Value::String("unknown".into()));
        let priority = to_number(
            nn(input, "priority")
                .or_else(|| nn(&cur, "priority"))
                .unwrap_or(&Value::from(0)),
        );
        let weight = to_number(
            nn(input, "weight")
                .or_else(|| nn(&cur, "weight"))
                .unwrap_or(&Value::from(1)),
        )
        .max(0.0);
        let model_states = nn(input, "model_states")
            .or_else(|| nn(&cur, "model_states"))
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let account_id = text(next.get("account_id")).unwrap_or_default();
        let vm_id = text(next.get("vm_id"));
        tx.execute(
            "INSERT INTO accounts (id, vm_id, name, extra, created_at, updated_at) VALUES ($1, $2, $3, '{}', $4, $5) \
             ON CONFLICT DO NOTHING",
            &[&account_id, &vm_id, &account_id, &now_iso, &now_iso],
        )
        .await?;
        tx.execute(
            "UPDATE accounts SET vm_id = $1, priority = $2, load_factor = $3, last_used_at = $4, \
             temp_unschedulable_until = $5, temp_unschedulable_reason = $6, rate_limited_at = $7, \
             rate_limit_reset_at = $8, overload_until = $9, session_window_start = $10, session_window_end = $11, \
             session_window_status = $12, updated_at = $13 WHERE id = $14",
            &[
                &vm_id,
                &crate::loose::to_i32(priority)?,
                &crate::loose::to_i32(weight)?,
                &to_iso(next.get("last_used_at")),
                &to_iso(next.get("cooldown_until")),
                &text(next.get("cooldown_reason")),
                &to_iso(next.get("rate_limited_at")),
                &to_iso(next.get("rate_limit_reset_at")),
                &to_iso(next.get("overload_until")),
                &to_iso(next.get("session_window_start")),
                &to_iso(next.get("session_window_end")),
                &text(next.get("session_window_status")),
                &now_iso,
                &account_id,
            ],
        )
        .await?;
        let cred_gen = match nn(&next, "credential_generation") {
            Some(v) => crate::loose::to_i64(to_number(v))?,
            None => 0,
        };
        let hb = nn(&next, "worker_heartbeat_at")
            .map(|v| crate::loose::to_i64(to_number(v)))
            .transpose()?;
        let ws = nn(&next, "worker_status").map(json_stringify);
        let ms_json = if truthy(&model_states) {
            json_stringify(&model_states)
        } else {
            "{}".to_string()
        };
        tx.execute(
            "INSERT INTO account_runtime (account_id, vm_id, status, model_states_json, credential_generation, \
             refresh_status, worker_heartbeat_at, worker_status_json, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT(account_id) DO UPDATE SET vm_id = excluded.vm_id, status = excluded.status, \
             model_states_json = excluded.model_states_json, \
             credential_generation = GREATEST(account_runtime.credential_generation, excluded.credential_generation), \
             refresh_status = CASE WHEN COALESCE(excluded.worker_heartbeat_at, 0) >= COALESCE(account_runtime.worker_heartbeat_at, 0) \
             THEN excluded.refresh_status ELSE account_runtime.refresh_status END, \
             worker_heartbeat_at = GREATEST(COALESCE(account_runtime.worker_heartbeat_at, 0), COALESCE(excluded.worker_heartbeat_at, 0)), \
             worker_status_json = CASE WHEN COALESCE(excluded.worker_heartbeat_at, 0) >= COALESCE(account_runtime.worker_heartbeat_at, 0) \
             THEN excluded.worker_status_json ELSE account_runtime.worker_status_json END, updated_at = excluded.updated_at",
            &[
                &account_id,
                &vm_id,
                &text(Some(&status)),
                &ms_json,
                &cred_gen,
                &text(next.get("refresh_status")),
                &hb,
                &ws,
                &now_iso,
            ],
        )
        .await?;
        Ok(Self::snapshot_on(tx, std::slice::from_ref(&account_id))
            .await?
            .remove(&account_id)
            .and_then(|s| s.state))
    }

    /// `upsert(input)`: merge `input` over the current state and write both tables.
    pub async fn upsert(
        &self,
        input: &Map<String, Value>,
    ) -> Result<Committed<Option<RuntimeState>>> {
        let Some(id) = input
            .get("account_id")
            .filter(|v| truthy(v))
            .map(crate::jscompat_local::to_js_string)
        else {
            return Ok(Committed::new(None, super::Invalidation::none()));
        };
        let input = input.clone();
        self.modify(&id, move |_| Some(input)).await
    }

    /// `updateWindow(accountId, { vmId, … })`: only the given fields change.
    pub async fn update_window(
        &self,
        account_id: &str,
        p: &WindowPatch,
    ) -> Result<Committed<Option<RuntimeState>>> {
        let id = account_id.to_string();
        self.modify(account_id, |current| {
            let mut m = match current {
                Some(c) => c.to_map(),
                None => {
                    let mut m = Map::new();
                    m.insert("account_id".into(), Value::String(id.clone()));
                    m.insert(
                        "vm_id".into(),
                        p.vm_id.clone().map(Value::String).unwrap_or(Value::Null),
                    );
                    m.insert("model_states".into(), Value::Object(Map::new()));
                    m
                }
            };
            if !m.get("vm_id").is_some_and(truthy) {
                if let Some(v) = p.vm_id.as_ref().filter(|v| !v.is_empty()) {
                    m.insert("vm_id".into(), Value::String(v.clone()));
                }
            }
            if !m.get("vm_id").is_some_and(truthy) {
                return None;
            }
            patch_into(&mut m, "rate_limited_at", &p.rate_limited_at);
            patch_into(&mut m, "rate_limit_reset_at", &p.rate_limit_reset_at);
            patch_into(&mut m, "overload_until", &p.overload_until);
            patch_into(&mut m, "session_window_start", &p.session_window_start);
            patch_into(&mut m, "session_window_end", &p.session_window_end);
            patch_into(&mut m, "session_window_status", &p.session_window_status);
            Some(m)
        })
        .await
    }

    /// `markCooldown(accountId, { vmId, until, reason, model, status })`.
    pub async fn mark_cooldown(
        &self,
        account_id: &str,
        o: &CooldownInput,
    ) -> Result<Committed<Option<RuntimeState>>> {
        let now_ms = self.store.now_ms();
        let now_iso = self.store.now_iso();
        let id = account_id.to_string();
        self.modify(account_id, |current| {
            let mut m = match current {
                Some(c) => c.to_map(),
                None => {
                    let mut m = Map::new();
                    m.insert("account_id".into(), Value::String(id.clone()));
                    m.insert(
                        "vm_id".into(),
                        o.vm_id.clone().map(Value::String).unwrap_or(Value::Null),
                    );
                    m.insert("model_states".into(), Value::Object(Map::new()));
                    m
                }
            };
            let status = o.status.clone().unwrap_or_else(|| "cooldown".into());
            let until = {
                let n = to_number(&o.until);
                if n.is_nan() || n == 0.0 {
                    Value::Null
                } else {
                    crate::jscompat_local::number_value(n)
                }
            };
            let reason = o.reason.clone().filter(|r| !r.is_empty());
            match o.model.as_deref().filter(|m| !m.is_empty()) {
                Some(model) => {
                    let mut ms = m
                        .get("model_states")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let mut e = Map::new();
                    e.insert("status".into(), Value::String(status));
                    e.insert("cooldown_until".into(), until);
                    e.insert(
                        "reason".into(),
                        reason.map(Value::String).unwrap_or(Value::Null),
                    );
                    e.insert("updated_at".into(), Value::String(now_iso.clone()));
                    ms.insert(model.to_string(), Value::Object(e));
                    m.insert("model_states".into(), Value::Object(ms));
                }
                None => {
                    m.insert("status".into(), Value::String(status));
                    m.insert("cooldown_until".into(), until.clone());
                    m.insert(
                        "cooldown_reason".into(),
                        reason.clone().map(Value::String).unwrap_or(Value::Null),
                    );
                    let r = reason.unwrap_or_default().to_lowercase();
                    if r.contains("rate_limited") || r.contains("quota_exhausted") {
                        m.insert("rate_limited_at".into(), Value::from(now_ms));
                        m.insert("rate_limit_reset_at".into(), until);
                    }
                }
            }
            Some(m)
        })
        .await
    }

    async fn reset_cooldown(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
        pred: impl FnOnce(&RuntimeState) -> bool,
        clear_all: bool,
    ) -> Result<Committed<bool>> {
        let out = self
            .modify(account_id, |current| {
                let cur = current?;
                if !pred(&cur) {
                    return None;
                }
                let mut m = cur.to_map();
                if !cur.vm_id.as_deref().is_some_and(|v| !v.is_empty()) {
                    m.insert(
                        "vm_id".into(),
                        vm_id
                            .map(|v| Value::String(v.into()))
                            .unwrap_or(Value::Null),
                    );
                }
                m.insert("status".into(), Value::String("ready".into()));
                m.insert("cooldown_until".into(), Value::Null);
                m.insert("cooldown_reason".into(), Value::Null);
                if clear_all {
                    m.insert("rate_limit_reset_at".into(), Value::Null);
                    m.insert("overload_until".into(), Value::Null);
                    m.insert("model_states".into(), Value::Object(Map::new()));
                }
                Some(m)
            })
            .await?;
        Ok(out.map(|s| s.is_some()))
    }

    /// `clearAuthCooldown(accountId, { vmId })`: drops only an auth leftover.
    pub async fn clear_auth_cooldown(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.reset_cooldown(account_id, vm_id, RuntimeState::is_auth_cooldown, false)
            .await
    }

    /// `clearGrantRevokeCooldown(accountId, { vmId })`.
    pub async fn clear_grant_revoke_cooldown(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.reset_cooldown(
            account_id,
            vm_id,
            RuntimeState::is_grant_revoke_cooldown,
            false,
        )
        .await
    }

    /// `clearAccountCooldown(accountId, { vmId })`: account + per-model leftovers.
    pub async fn clear_account_cooldown(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.reset_cooldown(account_id, vm_id, |_| true, true).await
    }

    /// `rollbackCooldown(accountId, { vmId, model, reason })`.
    pub async fn rollback_cooldown(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
        model: Option<&str>,
        reason: Option<&str>,
    ) -> Result<Committed<bool>> {
        let reason = reason.filter(|r| !r.is_empty());
        let out = self
            .modify(account_id, |current| {
                let cur = current?;
                let mut m = cur.to_map();
                if !cur.vm_id.as_deref().is_some_and(|v| !v.is_empty()) {
                    m.insert(
                        "vm_id".into(),
                        vm_id
                            .map(|v| Value::String(v.into()))
                            .unwrap_or(Value::Null),
                    );
                }
                if let Some(model) = model.filter(|m| !m.is_empty()) {
                    let mut models = cur.model_states.as_object().cloned().unwrap_or_default();
                    let entry = models.get(model).filter(|v| truthy(v))?;
                    let er = entry
                        .get("reason")
                        .filter(|v| truthy(v))
                        .and_then(Value::as_str);
                    if let (Some(r), Some(er)) = (reason, er) {
                        if r != er {
                            return None;
                        }
                    }
                    models.shift_remove(model);
                    m.insert("model_states".into(), Value::Object(models));
                    return Some(m);
                }
                if cur.is_grant_revoke_cooldown() {
                    return None;
                }
                if let (Some(r), Some(cr)) = (
                    reason,
                    cur.cooldown_reason.as_deref().filter(|s| !s.is_empty()),
                ) {
                    if r != cr {
                        return None;
                    }
                }
                m.insert("status".into(), Value::String("ready".into()));
                m.insert("cooldown_until".into(), Value::Null);
                m.insert("cooldown_reason".into(), Value::Null);
                Some(m)
            })
            .await?;
        Ok(out.map(|s| s.is_some()))
    }

    /// `clearExpired(now)`: release expired account / rate-limit / overload / model cooldowns.
    /// Each account is re-read under its lock (Node wrote back the listed state).
    pub async fn clear_expired(&self, now_ms: Option<i64>) -> Result<Committed<usize>> {
        let now = now_ms.unwrap_or_else(|| self.store.now_ms());
        let mut changed = 0usize;
        for st in self.list().await? {
            let Some(id) = st.account_id.clone() else {
                continue;
            };
            if !st.vm_id.as_deref().is_some_and(|v| !v.is_empty()) {
                continue;
            }
            let res = self
                .modify(&id, |current| {
                    let s = current?;
                    s.vm_id.as_deref().filter(|v| !v.is_empty())?;
                    let mut m = s.to_map();
                    let mut ch = false;
                    if s.cooldown_until.is_some_and(|c| c != 0 && c <= now) {
                        m.insert("status".into(), Value::String("ready".into()));
                        m.insert("cooldown_until".into(), Value::Null);
                        m.insert("cooldown_reason".into(), Value::Null);
                        ch = true;
                    }
                    if s.rate_limit_reset_at.is_some_and(|c| c != 0 && c <= now) {
                        m.insert("rate_limit_reset_at".into(), Value::Null);
                        ch = true;
                    }
                    if s.overload_until.is_some_and(|c| c != 0 && c <= now) {
                        m.insert("overload_until".into(), Value::Null);
                        ch = true;
                    }
                    let mut models = s.model_states.as_object().cloned().unwrap_or_default();
                    let expired: Vec<String> = models
                        .iter()
                        .filter(|(_, v)| {
                            v.get("cooldown_until")
                                .filter(|c| truthy(c))
                                .is_some_and(|c| to_number(c) <= now as f64)
                        })
                        .map(|(k, _)| k.clone())
                        .collect();
                    for k in expired {
                        models.shift_remove(&k);
                        ch = true;
                    }
                    m.insert("model_states".into(), Value::Object(models));
                    ch.then_some(m)
                })
                .await?;
            if res.value().is_some() {
                changed += 1;
            }
            let _ = res.into_parts();
        }
        Ok(committed_if(changed, changed > 0, TABLES))
    }

    /// `remove(accountId)`: drop the transient row.
    pub async fn remove(&self, account_id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM account_runtime WHERE account_id = $1",
                &[&account_id],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["account_runtime"]))
    }
}
