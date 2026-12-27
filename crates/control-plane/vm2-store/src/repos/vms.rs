//! `vms`: PostgreSQL mirror of `vms/<id>.json`.
//!
//! The vm.json files are the source of truth during the rollback window (architecture §8.8):
//! this table only mirrors identity / expiry / presence flags (`buildSafeVmRowParams` never stores
//! a token). Deleting a slot — including moving it to the slot trash (plan §6.2) — must call
//! [`VmsRepo::remove`], otherwise a Node rollback would resurrect the slot from `vm_json`.

use super::{Committed, committed_if};
use crate::Store;
use crate::error::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::Row;

const LIVE_VM_COLUMNS: &str = "id, name, status, schedulable, email, account_uuid, org_uuid, \
     oauth_expires_at, oauth_source, proxy_id, claude_code_version, timezone, locale, \
     owner_user_id, origin, vm_json, encrypted, file_mtime_ms, synced_at, created_at, updated_at, \
     prompt_mask_override";

/// Decoded mirror row (`_decode(row)`): metadata plus the parsed vm.json (`vm`, `null` when it
/// cannot be decrypted/parsed). Legacy token columns always read back as `null`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VmMirror {
    pub id: String,
    pub name: Option<String>,
    pub status: Option<String>,
    pub schedulable: bool,
    pub email: Option<String>,
    pub account_uuid: Option<String>,
    pub org_uuid: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub session_key: Option<String>,
    pub oauth_expires_at: Option<String>,
    pub oauth_source: Option<String>,
    pub proxy_id: Option<String>,
    pub claude_code_version: Option<String>,
    pub timezone: Option<String>,
    pub locale: Option<String>,
    pub owner_user_id: Option<String>,
    pub origin: Option<String>,
    pub encrypted: bool,
    pub file_mtime_ms: Option<i64>,
    pub synced_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub prompt_mask_override: Option<String>,
    pub vm: Option<Value>,
}

fn decode_json_column(store: &Store, raw: Option<&str>) -> Option<Value> {
    let plain = store.secret().maybe_decrypt(raw).ok()??;
    serde_json::from_str(&plain).ok()
}

impl VmMirror {
    fn from_row(store: &Store, r: &Row) -> Self {
        let vm = decode_json_column(store, r.get::<_, Option<&str>>("vm_json"));
        let prompt_mask_override = r
            .try_get::<_, Option<String>>("prompt_mask_override")
            .ok()
            .flatten()
            .or_else(|| {
                vm.as_ref()
                    .and_then(|v| v.get("prompt_mask_override"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        VmMirror {
            id: r.get("id"),
            name: r.get("name"),
            status: r.get("status"),
            schedulable: r.get::<_, Option<i32>>("schedulable").unwrap_or(0) != 0,
            email: r.get("email"),
            account_uuid: r.get("account_uuid"),
            org_uuid: r.get("org_uuid"),
            access_token: None,
            refresh_token: None,
            session_key: None,
            oauth_expires_at: r.get("oauth_expires_at"),
            oauth_source: r.get("oauth_source"),
            proxy_id: r.get("proxy_id"),
            claude_code_version: r.get("claude_code_version"),
            timezone: r.get("timezone"),
            locale: r.get("locale"),
            owner_user_id: r.get("owner_user_id"),
            origin: r.get("origin"),
            encrypted: r.get::<_, Option<i32>>("encrypted").unwrap_or(0) != 0,
            file_mtime_ms: r.get("file_mtime_ms"),
            synced_at: r.get("synced_at"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
            prompt_mask_override,
            vm,
        }
    }
}

pub struct VmsRepo {
    store: Store,
}

impl VmsRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    pub async fn get(&self, id: &str) -> Result<Option<VmMirror>> {
        let c = self.store.db().hot().await?;
        Ok(c.query_opt(
            &format!("SELECT {LIVE_VM_COLUMNS} FROM vms WHERE id = $1"),
            &[&id],
        )
        .await?
        .map(|r| VmMirror::from_row(&self.store, &r)))
    }

    pub async fn list(&self) -> Result<Vec<VmMirror>> {
        let c = self.store.db().heavy().await?;
        Ok(c.query(
            &format!("SELECT {LIVE_VM_COLUMNS} FROM vms ORDER BY id"),
            &[],
        )
        .await?
        .iter()
        .map(|r| VmMirror::from_row(&self.store, r))
        .collect())
    }

    /// Candidates only: the mirror can lag behind an ownership change on disk.
    pub async fn ids_by_owner(&self, owner: &str) -> Result<Vec<String>> {
        let c = self.store.db().hot().await?;
        Ok(
            c.query("SELECT id FROM vms WHERE owner_user_id = $1", &[&owner])
                .await?
                .iter()
                .map(|row| row.get(0))
                .collect(),
        )
    }

    pub async fn ids(&self) -> Result<Vec<String>> {
        let c = self.store.db().hot().await?;
        Ok(c.query("SELECT id FROM vms ORDER BY id", &[])
            .await?
            .iter()
            .map(|r| r.get(0))
            .collect())
    }

    /// `removeAsync(id)` + `deleteVmRowsPg`: atomically removes the slot's `vms` row AND every
    /// per-slot scheduler/runtime/plugin row (`vm_pool_members`, `account_runtime`,
    /// `sticky_sessions`, `plugin_slot_states`, `scheduler_node_penalties`,
    /// `scheduler_sticky_bindings`, `scheduler_pool_members`) and bumps
    /// `scheduler_pools.config_version` for affected pools
    /// (2.0.214-slot-lifecycle/vm/vm-db-sync.mjs).
    pub async fn remove(&self, id: &str) -> Result<Committed<bool>> {
        const SLOT_NODE_TYPES: &[&str] = &["claude_vm", "codex_vm"];
        const DELETE_VM_ROWS_SQL: &str = "WITH
  vms_gone AS (DELETE FROM vms WHERE id = $1 RETURNING 1),
  vm_pool_members_gone AS (DELETE FROM vm_pool_members WHERE vm_id = $1 RETURNING 1),
  account_runtime_gone AS (DELETE FROM account_runtime WHERE vm_id = $1 RETURNING 1),
  sticky_sessions_gone AS (DELETE FROM sticky_sessions WHERE vm_id = $1 RETURNING 1),
  plugin_slot_states_gone AS (DELETE FROM plugin_slot_states WHERE vm_id = $1 RETURNING 1),
  scheduler_node_penalties_gone AS (
    DELETE FROM scheduler_node_penalties WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_sticky_bindings_gone AS (
    DELETE FROM scheduler_sticky_bindings WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING 1),
  scheduler_pool_members_gone AS (
    DELETE FROM scheduler_pool_members WHERE node_type = ANY($2::text[]) AND node_id = $1 RETURNING pool_id),
  scheduler_pools_gone AS (
    UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $3
    WHERE id IN (SELECT pool_id FROM scheduler_pool_members_gone) RETURNING 1)
SELECT
  (SELECT count(*) FROM vms_gone)::int AS vms,
  (SELECT count(*) FROM vm_pool_members_gone)::int AS vm_pool_members,
  (SELECT count(*) FROM account_runtime_gone)::int AS account_runtime,
  (SELECT count(*) FROM sticky_sessions_gone)::int AS sticky_sessions,
  (SELECT count(*) FROM plugin_slot_states_gone)::int AS plugin_slot_states,
  (SELECT count(*) FROM scheduler_node_penalties_gone)::int AS scheduler_node_penalties,
  (SELECT count(*) FROM scheduler_sticky_bindings_gone)::int AS scheduler_sticky_bindings,
  (SELECT count(*) FROM scheduler_pool_members_gone)::int AS scheduler_pool_members,
  (SELECT count(*) FROM scheduler_pools_gone)::int AS scheduler_pools";
        let now_iso = crate::jscompat_local::iso_from_ms(self.store.now_ms());
        let c = self.store.db().write().await?;
        let row = c
            .query_one(DELETE_VM_ROWS_SQL, &[&id, &SLOT_NODE_TYPES, &now_iso])
            .await?;
        let vms_n: i32 = row.get("vms");
        let mut tables: Vec<&'static str> = Vec::new();
        for col in [
            "vms",
            "vm_pool_members",
            "account_runtime",
            "sticky_sessions",
            "plugin_slot_states",
            "scheduler_node_penalties",
            "scheduler_sticky_bindings",
            "scheduler_pool_members",
            "scheduler_pools",
        ] {
            if row.get::<_, i32>(col) > 0 {
                tables.push(col);
            }
        }
        let changed = !tables.is_empty();
        Ok(committed_if(vms_n > 0, changed, &tables))
    }

    /// Scan per-slot child tables (`vm_pool_members`, `account_runtime`, `sticky_sessions`,
    /// `plugin_slot_states`, `scheduler_node_penalties`, `scheduler_sticky_bindings`,
    /// `scheduler_pool_members`) for distinct `(table, slot_id, node_type)` entries so `D1`
    /// reconciliation can detect orphan child rows without ever touching `vms`, `accounts`, or
    /// `slot_identities`.
    pub async fn list_d1_child_refs(&self) -> Result<Vec<(String, String, Option<String>)>> {
        let c = self.store.db().heavy().await?;
        let rows = c
            .query(
                "SELECT 'vm_pool_members'::text AS tbl, vm_id AS slot_id, NULL::text AS node_type FROM vm_pool_members \
                 UNION \
                 SELECT 'account_runtime'::text, vm_id, NULL::text FROM account_runtime \
                 UNION \
                 SELECT 'sticky_sessions'::text, vm_id, NULL::text FROM sticky_sessions WHERE vm_id IS NOT NULL \
                 UNION \
                 SELECT 'plugin_slot_states'::text, vm_id, NULL::text FROM plugin_slot_states \
                 UNION \
                 SELECT 'scheduler_node_penalties'::text, node_id, node_type FROM scheduler_node_penalties WHERE node_type IN ('claude_vm', 'codex_vm') \
                 UNION \
                 SELECT 'scheduler_sticky_bindings'::text, node_id, node_type FROM scheduler_sticky_bindings WHERE node_type IN ('claude_vm', 'codex_vm') \
                 UNION \
                 SELECT 'scheduler_pool_members'::text, node_id, node_type FROM scheduler_pool_members WHERE node_type IN ('claude_vm', 'codex_vm')",
                &[],
            )
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let tbl: String = r.get("tbl");
            let slot_id: String = r.get("slot_id");
            let node_type: Option<String> = r.get("node_type");
            if !slot_id.is_empty() {
                out.push((tbl, slot_id, node_type));
            }
        }
        Ok(out)
    }

    /// Delete orphan child rows for `id` across per-slot child tables, atomically guarded by
    /// `NOT EXISTS (SELECT 1 FROM vms WHERE id = $1)` so an `E1` row in `vms` (or any row in
    /// `accounts`/`slot_identities`) is NEVER touched!
    pub async fn remove_orphan_child_rows(&self, id: &str) -> Result<Committed<usize>> {
        const SLOT_NODE_TYPES: &[&str] = &["claude_vm", "codex_vm"];
        const SQL: &str = "WITH
  guard AS (SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM vms WHERE id = $1)),
  vm_pool_members_gone AS (DELETE FROM vm_pool_members WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  account_runtime_gone AS (DELETE FROM account_runtime WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  sticky_sessions_gone AS (DELETE FROM sticky_sessions WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  plugin_slot_states_gone AS (DELETE FROM plugin_slot_states WHERE vm_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_node_penalties_gone AS (
    DELETE FROM scheduler_node_penalties WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_sticky_bindings_gone AS (
    DELETE FROM scheduler_sticky_bindings WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING 1),
  scheduler_pool_members_gone AS (
    DELETE FROM scheduler_pool_members WHERE node_type = ANY($2::text[]) AND node_id = $1 AND EXISTS (SELECT 1 FROM guard) RETURNING pool_id),
  scheduler_pools_gone AS (
    UPDATE scheduler_pools SET config_version = config_version + 1, updated_at = $3
    WHERE id IN (SELECT pool_id FROM scheduler_pool_members_gone) RETURNING 1)
SELECT
  (SELECT count(*) FROM vm_pool_members_gone)::int AS vm_pool_members,
  (SELECT count(*) FROM account_runtime_gone)::int AS account_runtime,
  (SELECT count(*) FROM sticky_sessions_gone)::int AS sticky_sessions,
  (SELECT count(*) FROM plugin_slot_states_gone)::int AS plugin_slot_states,
  (SELECT count(*) FROM scheduler_node_penalties_gone)::int AS scheduler_node_penalties,
  (SELECT count(*) FROM scheduler_sticky_bindings_gone)::int AS scheduler_sticky_bindings,
  (SELECT count(*) FROM scheduler_pool_members_gone)::int AS scheduler_pool_members,
  (SELECT count(*) FROM scheduler_pools_gone)::int AS scheduler_pools";
        let now_iso = crate::jscompat_local::iso_from_ms(self.store.now_ms());
        let c = self.store.db().write().await?;
        let row = c.query_one(SQL, &[&id, &SLOT_NODE_TYPES, &now_iso]).await?;
        let mut tables: Vec<&'static str> = Vec::new();
        let mut total = 0usize;
        for col in [
            "vm_pool_members",
            "account_runtime",
            "sticky_sessions",
            "plugin_slot_states",
            "scheduler_node_penalties",
            "scheduler_sticky_bindings",
            "scheduler_pool_members",
            "scheduler_pools",
        ] {
            let n = row.get::<_, i32>(col);
            if n > 0 {
                tables.push(col);
                if col != "scheduler_pools" {
                    total += n as usize;
                }
            }
        }
        Ok(committed_if(total, !tables.is_empty(), &tables))
    }

    pub async fn count(&self) -> Result<i64> {
        let c = self.store.db().hot().await?;
        Ok(c.query_one("SELECT COUNT(*)::int AS c FROM vms", &[])
            .await?
            .get::<_, i32>(0) as i64)
    }
}
