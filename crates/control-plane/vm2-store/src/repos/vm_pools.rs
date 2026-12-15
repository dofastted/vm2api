//! `vm_pools` (+ member ids) including the fork column `claude_client_policy`.
//! Port of the read / policy / enable parts of `src/lib/db/repos/vm-pools-repo.mjs`.
//! Node looked the policy up with a synchronous query on every pool-bound request
//! (`admin/key-scope.mjs:324`, uncached); here it is cached 15 s under `entity:pool:` and dropped
//! on every `vm_pools` write.

use super::{
    Committed, Invalidation, TxHook, committed, committed_if, committed_tables, with_extra_tables,
};
use crate::Store;
use crate::error::{Result, StoreError};
use crate::jscompat_local::{cmp_utf16, js_trim, to_js_string};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use tokio_postgres::Row;

/// Fork: a pool member may be a Gemini (Gemini) host account instead of a slot; their ids are
/// minted as `gemini-<24 hex>` (`isGeminiEnvId`, vm-pools-repo.mjs:19).
pub fn is_gemini_env_id(id: &str) -> bool {
    id.strip_prefix("gemini-").is_some_and(|h| {
        h.len() == 24
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// `dedupeVmIds`: `String(raw ?? '').trim()`, drop empties and repeats, keep first-seen order.
pub fn dedupe_vm_ids(vm_ids: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in vm_ids {
        let id = match raw {
            Value::Null => String::new(),
            v => js_trim(&to_js_string(v)).to_string(),
        };
        if !id.is_empty() && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn vm_in_other_pool(vm_id: &str) -> StoreError {
    StoreError::rejected("vm_in_other_pool", format!("槽位 {vm_id} 已在其他账号池"))
}

/// `mapConstraint` (vm-pools-repo.mjs:579).
fn map_constraint(e: StoreError) -> StoreError {
    let detail = e.constraint_detail().to_lowercase();
    if e.is_unique_violation() && (detail.contains("vm_pools") || detail.contains("name")) {
        return StoreError::rejected("vm_pool_name_taken", "账号池名称已存在");
    }
    e
}

fn is_member_unique_violation(e: &StoreError) -> bool {
    e.is_unique_violation()
        && format!("{} {}", e.constraint_detail(), e.table().unwrap_or(""))
            .to_lowercase()
            .contains("vm_pool_members")
}

const ACTIVE_POOL_KEY_COUNT_SQL: &str = "SELECT COUNT(DISTINCT k.id)::int AS n FROM api_keys k \
     LEFT JOIN api_key_pool_bindings b ON b.api_key_id = k.id AND b.pool_id = $1 \
     WHERE k.deleted_at IS NULL AND (k.vm_pool_id = $1 OR k.default_pool_id = $1 OR b.pool_id IS NOT NULL)";
const CONFLICT_SQL: &str = "SELECT pool_id, vm_id FROM vm_pool_members WHERE vm_id = ANY($1::text[]) AND pool_id != $2 LIMIT 1";
const MEMBERS_SQL: &str = "SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id";

/// `deleteIfUnused` outcome (`{ ok }`, `{ ok:false, error }`, `{ ok:false, error, keys }`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeleteOutcome {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<i64>,
}

fn sorted_utf16(list: &[String]) -> Vec<String> {
    let mut v = list.to_vec();
    v.sort_by(|a, b| cmp_utf16(a, b));
    v
}

/// Values allowed by the migration-900 CHECK constraint (`NULL` follows the panel default).
pub const CLIENT_POLICIES: &[&str] = &["off", "claude_code", "claude_code_or_omp"];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmPoolRecord {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub claude_client_policy: Option<String>,
    pub vm_ids: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl VmPoolRecord {
    fn from_row(r: &Row, vm_ids: Vec<String>) -> Self {
        VmPoolRecord {
            id: r.get("id"),
            name: r.get("name"),
            enabled: r.get::<_, i32>("enabled") != 0,
            claude_client_policy: r.get("claude_client_policy"),
            vm_ids,
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }
}

pub struct VmPoolsRepo {
    store: Store,
}

impl VmPoolsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    fn changed(&self) {
        self.store.cache().on_tables_mutated(&["vm_pools"]);
    }

    pub async fn list(&self) -> Result<Vec<VmPoolRecord>> {
        let c = self.store.db().heavy().await?;
        let pools = c
            .query("SELECT * FROM vm_pools ORDER BY created_at, id", &[])
            .await?;
        let members = c
            .query(
                "SELECT pool_id, vm_id FROM vm_pool_members ORDER BY vm_id",
                &[],
            )
            .await?;
        let mut grouped: HashMap<String, Vec<String>> = HashMap::new();
        for m in &members {
            grouped.entry(m.get(0)).or_default().push(m.get(1));
        }
        Ok(pools
            .iter()
            .map(|r| {
                let id: String = r.get("id");
                let ids = grouped.remove(&id).unwrap_or_default();
                VmPoolRecord::from_row(r, ids)
            })
            .collect())
    }

    pub async fn get(&self, id: &str) -> Result<Option<VmPoolRecord>> {
        let c = self.store.db().hot().await?;
        let Some(row) = c
            .query_opt("SELECT * FROM vm_pools WHERE id = $1", &[&id])
            .await?
        else {
            return Ok(None);
        };
        let members = c
            .query(
                "SELECT vm_id FROM vm_pool_members WHERE pool_id = $1 ORDER BY vm_id",
                &[&id],
            )
            .await?;
        Ok(Some(VmPoolRecord::from_row(
            &row,
            members.iter().map(|m| m.get(0)).collect(),
        )))
    }

    /// `SELECT claude_client_policy FROM vm_pools WHERE id = ?` (missing pool → `None`), cached.
    pub async fn client_policy(&self, id: &str) -> Result<Option<String>> {
        self.store
            .caches()
            .pool_policy
            .get_or_load(id, || async move {
                let c = self.store.db().hot().await?;
                let row = c
                    .query_opt(
                        "SELECT claude_client_policy FROM vm_pools WHERE id = $1",
                        &[&id],
                    )
                    .await?;
                Ok(row.and_then(|r| r.get::<_, Option<String>>(0)))
            })
            .await
    }

    /// `setClientPolicyAsync`: `None` follows the panel-wide policy. The CHECK constraint rejects
    /// unknown values (same error as Node).
    pub async fn set_client_policy(
        &self,
        id: &str,
        policy: Option<&str>,
    ) -> Result<Option<VmPoolRecord>> {
        let now = self.store.now_iso();
        let n = {
            let c = self.store.db().write().await?;
            c.execute(
                "UPDATE vm_pools SET claude_client_policy = $1, updated_at = $2 WHERE id = $3",
                &[&policy, &now, &id],
            )
            .await?
        };
        if n == 0 {
            return Ok(None);
        }
        self.changed();
        self.get(id).await
    }

    /// `countKeysAsync(id)`: keys referencing the pool (legacy `vm_pool_id`, `default_pool_id` or
    /// a binding).
    pub async fn count_keys(&self, id: &str) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one(ACTIVE_POOL_KEY_COUNT_SQL, &[&id])
            .await?
            .get::<_, i32>(0) as i64)
    }

    /// `insertAsync({ name, enabled, vmIds, afterTx })` with a fresh `pool_<8 hex>` id.
    pub async fn insert(
        &self,
        name: &str,
        enabled: bool,
        vm_ids: Option<&[Value]>,
        hook: Option<TxHook<'_, VmPoolRecord>>,
    ) -> Result<Committed<Option<VmPoolRecord>>> {
        let id = format!("pool_{}", super::random_hex(4));
        self.insert_with_id(&id, name, enabled, vm_ids, hook).await
    }

    /// [`VmPoolsRepo::insert`] with a caller-chosen id (tests, imports).
    pub async fn insert_with_id(
        &self,
        id: &str,
        name: &str,
        enabled: bool,
        vm_ids: Option<&[Value]>,
        hook: Option<TxHook<'_, VmPoolRecord>>,
    ) -> Result<Committed<Option<VmPoolRecord>>> {
        let now = self.store.now_iso();
        let list = vm_ids.map(dedupe_vm_ids);
        let sorted = list.as_deref().map(sorted_utf16).unwrap_or_default();
        let mut conn = self.store.db().write().await?;
        let res: Result<(VmPoolRecord, Vec<String>)> = async {
            let tx = conn.transaction().await?;
            let row = tx
                .query_one(
                    "INSERT INTO vm_pools (id, name, enabled, created_at, updated_at) VALUES ($1, $2, $3, $4, $5) RETURNING *",
                    &[&id, &name, &(enabled as i32), &now, &now],
                )
                .await?;
            if let Some(list) = list.as_ref().filter(|l| !l.is_empty()) {
                if let Some(other) = tx.query_opt(CONFLICT_SQL, &[list, &id]).await? {
                    return Err(vm_in_other_pool(other.get::<_, &str>(1)));
                }
                tx.execute(
                    "INSERT INTO vm_pool_members (pool_id, vm_id, created_at) SELECT $1, v, $2 FROM UNNEST($3::text[]) AS v",
                    &[&id, &now, list],
                )
                .await?;
            }
            let created = VmPoolRecord::from_row(&row, sorted.clone());
            let extra = match hook {
                Some(h) => h(&tx, &created).await?,
                None => Vec::new(),
            };
            tx.commit().await?;
            Ok((created, extra))
        }
        .await;
        drop(conn);
        let (pool, extra) = match res {
            Ok(v) => v,
            Err(e) => return Err(self.rethrow_write_error(id, list.as_deref(), e).await),
        };
        let base: &[&str] = if list.is_some() {
            &["vm_pools", "vm_pool_members"]
        } else {
            &["vm_pools"]
        };
        Ok(committed_tables(
            Some(pool),
            &with_extra_tables(base, &extra),
        ))
    }

    /// `_rethrowPgWriteError`: name / membership uniqueness → Node's business errors.
    async fn rethrow_write_error(
        &self,
        pool_id: &str,
        list: Option<&[String]>,
        e: StoreError,
    ) -> StoreError {
        if e.code() == Some("vm_in_other_pool") {
            return e;
        }
        if let Some(list) = list.filter(|l| !l.is_empty()) {
            if is_member_unique_violation(&e) {
                let list = list.to_vec();
                if let Ok(c) = self.store.db().hot().await {
                    if let Ok(Some(other)) = c.query_opt(CONFLICT_SQL, &[&list, &pool_id]).await {
                        return vm_in_other_pool(other.get::<_, &str>(1));
                    }
                }
                return vm_in_other_pool(&list[0]);
            }
        }
        map_constraint(e)
    }

    /// `renameAsync(id, name)`.
    pub async fn rename(&self, id: &str, name: &str) -> Result<Committed<Option<VmPoolRecord>>> {
        let now = self.store.now_iso();
        let c = self.store.db().write().await?;
        let row = c
            .query_opt(
                "UPDATE vm_pools SET name = $1, updated_at = $2 WHERE id = $3 RETURNING *",
                &[&name, &now, &id],
            )
            .await
            .map_err(|e| map_constraint(e.into()))?;
        let Some(row) = row else {
            return Ok(Committed::new(None, Invalidation::none()));
        };
        let members = c.query(MEMBERS_SQL, &[&id]).await?;
        Ok(committed(
            Some(VmPoolRecord::from_row(
                &row,
                members.iter().map(|m| m.get(0)).collect(),
            )),
            &["vm_pools"],
        ))
    }

    /// `updateAsync(id, { name, enabled, vmIds, afterTx })`: one transaction holding the pool row
    /// (`FOR UPDATE`); a member already in another pool rejects the whole update.
    pub async fn update(
        &self,
        id: &str,
        name: Option<&str>,
        enabled: Option<bool>,
        vm_ids: Option<&[Value]>,
        hook: Option<TxHook<'_, VmPoolRecord>>,
    ) -> Result<Committed<Option<VmPoolRecord>>> {
        let list = vm_ids.map(dedupe_vm_ids);
        if name.is_none() && enabled.is_none() && list.is_none() {
            return Ok(Committed::new(self.get(id).await?, Invalidation::none()));
        }
        let now = self.store.now_iso();
        let mut conn = self.store.db().write().await?;
        let res: Result<Option<(VmPoolRecord, Vec<String>)>> = async {
            let tx = conn.transaction().await?;
            let Some(current) = tx
                .query_opt("SELECT * FROM vm_pools WHERE id = $1 FOR UPDATE", &[&id])
                .await?
            else {
                return Ok(None);
            };
            if let Some(list) = list.as_ref() {
                if !list.is_empty() {
                    if let Some(other) = tx.query_opt(CONFLICT_SQL, &[list, &id]).await? {
                        return Err(vm_in_other_pool(other.get::<_, &str>(1)));
                    }
                }
                tx.execute("DELETE FROM vm_pool_members WHERE pool_id = $1", &[&id])
                    .await?;
                if !list.is_empty() {
                    tx.execute(
                        "INSERT INTO vm_pool_members (pool_id, vm_id, created_at) SELECT $1, v, $2 FROM UNNEST($3::text[]) AS v",
                        &[&id, &now, list],
                    )
                    .await?;
                }
            }
            let next_name: String = name.map(str::to_string).unwrap_or_else(|| current.get("name"));
            let next_enabled: i32 = enabled.map(i32::from).unwrap_or_else(|| current.get("enabled"));
            let row = tx
                .query_opt(
                    "UPDATE vm_pools SET name = $1, enabled = $2, updated_at = $3 WHERE id = $4 RETURNING *",
                    &[&next_name, &next_enabled, &now, &id],
                )
                .await?
                .unwrap_or(current);
            let final_ids = match list.as_ref() {
                Some(l) => sorted_utf16(l),
                None => tx
                    .query(MEMBERS_SQL, &[&id])
                    .await?
                    .iter()
                    .map(|m| m.get(0))
                    .collect(),
            };
            let updated = VmPoolRecord::from_row(&row, final_ids);
            let extra = match hook {
                Some(h) => h(&tx, &updated).await?,
                None => Vec::new(),
            };
            tx.commit().await?;
            Ok(Some((updated, extra)))
        }
        .await;
        drop(conn);
        let out = match res {
            Ok(v) => v,
            Err(e) => return Err(self.rethrow_write_error(id, list.as_deref(), e).await),
        };
        let Some((pool, extra)) = out else {
            return Ok(Committed::new(None, Invalidation::none()));
        };
        let base: &[&str] = if list.is_some() {
            &["vm_pools", "vm_pool_members"]
        } else {
            &["vm_pools"]
        };
        Ok(committed_tables(
            Some(pool),
            &with_extra_tables(base, &extra),
        ))
    }

    /// `setMembersAsync(id, vmIds)`.
    pub async fn set_members(
        &self,
        id: &str,
        vm_ids: &[Value],
    ) -> Result<Committed<Option<VmPoolRecord>>> {
        self.update(id, None, None, Some(vm_ids), None).await
    }

    /// `deleteIfUnusedAsync(id, { afterTx })`: under the `vm2api:vm_pool_ref` advisory lock (same
    /// key as Node), refuse while any key still references the pool.
    pub async fn delete_if_unused(
        &self,
        id: &str,
        hook: Option<TxHook<'_, DeleteOutcome>>,
    ) -> Result<Committed<DeleteOutcome>> {
        let mut conn = self.store.db().write().await?;
        let tx = conn.transaction().await?;
        tx.execute(
            "SELECT pg_advisory_xact_lock(hashtext('vm2api:vm_pool_ref'), hashtext($1))",
            &[&id],
        )
        .await?;
        if tx
            .query_opt("SELECT id FROM vm_pools WHERE id = $1 FOR UPDATE", &[&id])
            .await?
            .is_none()
        {
            return Ok(Committed::new(
                DeleteOutcome {
                    ok: false,
                    error: Some("vm_pool_not_found".into()),
                    keys: None,
                },
                Invalidation::none(),
            ));
        }
        let keys = tx
            .query_one(ACTIVE_POOL_KEY_COUNT_SQL, &[&id])
            .await?
            .get::<_, i32>(0) as i64;
        if keys > 0 {
            return Ok(Committed::new(
                DeleteOutcome {
                    ok: false,
                    error: Some("vm_pool_in_use".into()),
                    keys: Some(keys),
                },
                Invalidation::none(),
            ));
        }
        tx.execute("DELETE FROM vm_pools WHERE id = $1", &[&id])
            .await?;
        let out = DeleteOutcome {
            ok: true,
            error: None,
            keys: None,
        };
        let extra = match hook {
            Some(h) => h(&tx, &out).await?,
            None => Vec::new(),
        };
        tx.commit().await?;
        Ok(committed_tables(
            out,
            &with_extra_tables(&["vm_pools", "vm_pool_members"], &extra),
        ))
    }

    /// `removeAsync(id)`.
    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM vm_pools WHERE id = $1", &[&id])
            .await?;
        Ok(committed_if(n > 0, n > 0, &["vm_pools", "vm_pool_members"]))
    }

    /// `removeVmAsync(vmId)`: drop a deleted slot from every pool.
    pub async fn remove_vm(&self, vm_id: &str) -> Result<Committed<u64>> {
        let c = self.store.db().write().await?;
        let n = c
            .execute("DELETE FROM vm_pool_members WHERE vm_id = $1", &[&vm_id])
            .await?;
        Ok(committed_if(n, n > 0, &["vm_pool_members"]))
    }

    /// `pruneUnknown(knownIds)`: drop memberships of slots outside `known`. Gemini account members
    /// are left alone (the sync Node path did this; the Node PG path deleted them too — see
    /// DIFFERENCES.md #14). Returned ids are distinct, in deletion order.
    pub async fn prune_unknown(&self, known: &[String]) -> Result<Committed<Vec<String>>> {
        let mut uniq: Vec<String> = Vec::new();
        for k in known {
            if !uniq.contains(k) {
                uniq.push(k.clone());
            }
        }
        let c = self.store.db().write().await?;
        let rows = c
            .query(
                "DELETE FROM vm_pool_members WHERE NOT (vm_id = ANY($1::text[])) AND vm_id !~ '^gemini-[0-9a-f]{24}$' RETURNING vm_id",
                &[&uniq],
            )
            .await?;
        let mut stale: Vec<String> = Vec::new();
        for r in &rows {
            let v: String = r.get(0);
            if !stale.contains(&v) {
                stale.push(v);
            }
        }
        let changed = !stale.is_empty();
        Ok(committed_if(stale, changed, &["vm_pool_members"]))
    }

    /// `setEnabledAsync`.
    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<Option<VmPoolRecord>> {
        let now = self.store.now_iso();
        let n = {
            let c = self.store.db().write().await?;
            c.execute(
                "UPDATE vm_pools SET enabled = $1, updated_at = $2 WHERE id = $3",
                &[&(enabled as i32), &now, &id],
            )
            .await?
        };
        if n == 0 {
            return Ok(None);
        }
        self.changed();
        self.get(id).await
    }
}
