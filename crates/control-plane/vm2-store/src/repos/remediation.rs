//! `account_remediation_actions` + `afo_sync_outbox` + reconciliation / orphan / watermark queries.

use super::{Committed, committed_if};
use crate::Store;
use crate::error::Result;
use crate::jscompat_local::iso_from_ms;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio_postgres::Row;

/// Terminal reason codes handled by the remediation reconciler.
pub const CLASS_A_CODES: &[&str] = &["account_banned", "credential_revoked"];
pub const CLASS_B_CODES: &[&str] = &[
    "verify_account",
    "reauth",
    "location_unsupported",
    "client_unsupported",
    "account_ineligible",
];
const ALL_TERMINAL_CODES: &[&str] = &[
    "account_banned",
    "credential_revoked",
    "verify_account",
    "reauth",
    "location_unsupported",
    "client_unsupported",
    "account_ineligible",
];

/// `settings` key prefix of the time (Unix ms) a person last enabled a node:
/// `<prefix><node_type>:<node_id>`. The reconciler only acts on evidence newer than it.
const MANUAL_ENABLE_KEY: &str = "remediation_manual_enable:";

/// `accounts.id` of the Claude account that slot `v` runs now, NULL when unknown: SQL form of
/// `vm2_sched_helpers::claude::account_session_key_for_vm`. A slot not observed since accounts
/// were split by organization may still only have a row under the bare account uuid.
const SLOT_ACCOUNT_KEY: &str =
    "CASE WHEN COALESCE(v.account_uuid, '') <> '' AND COALESCE(v.org_uuid, '') <> ''
     THEN 'claude:' || v.account_uuid || ':' || v.org_uuid
     ELSE NULLIF(v.account_uuid, '') END";

/// Classify a `scheduler_credential_health_states.code` into severity class `'A'` or `'B'`.
pub fn classify_severity(code: &str) -> Option<&'static str> {
    if CLASS_A_CODES.contains(&code) {
        Some("A")
    } else if CLASS_B_CODES.contains(&code) {
        Some("B")
    } else {
        None
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewRemediationAction {
    pub idempotency_key: String,
    pub platform: String,
    pub pool: String,
    pub node_type: String,
    pub node_id: String,
    pub email_masked: String,
    pub ownership_type: String,
    pub supplier_id: Option<String>,
    pub supplier_name: Option<String>,
    pub severity_class: String,
    pub reason_code: String,
    pub evidence_summary: String,
    pub action_url: String,
    pub trigger_source: String,
    pub actions_taken_json: Value,
    pub reclaim_after_hours: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemediationActionRow {
    pub id: i64,
    pub idempotency_key: String,
    pub platform: String,
    pub pool: String,
    pub node_type: String,
    pub node_id: String,
    pub email_masked: String,
    pub ownership_type: String,
    pub supplier_id: Option<String>,
    pub supplier_name: Option<String>,
    pub severity_class: String,
    pub reason_code: String,
    pub evidence_summary: String,
    pub action_url: String,
    pub trigger_source: String,
    pub remediation_state: String,
    pub actions_taken_json: Value,
}

impl RemediationActionRow {
    fn from_row(r: &Row) -> Self {
        Self {
            id: r.get("id"),
            idempotency_key: r.get("idempotency_key"),
            platform: r.get("platform"),
            pool: r.get("pool"),
            node_type: r.get("node_type"),
            node_id: r.get("node_id"),
            email_masked: r.get("email_masked"),
            ownership_type: r.get("ownership_type"),
            supplier_id: r.get("supplier_id"),
            supplier_name: r.get("supplier_name"),
            severity_class: r.get("severity_class"),
            reason_code: r.get("reason_code"),
            evidence_summary: r.get("evidence_summary"),
            action_url: r.get("action_url"),
            trigger_source: r.get("trigger_source"),
            remediation_state: r.get("remediation_state"),
            actions_taken_json: r
                .try_get::<_, Value>("actions_taken_json")
                .unwrap_or_else(|_| json!([])),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OutboxRow {
    pub id: i64,
    pub event_id: String,
    pub event_type: String,
    pub payload_json: Value,
    pub status: String,
    pub attempts: i32,
    pub last_error: String,
}

impl OutboxRow {
    fn from_row(r: &Row) -> Self {
        Self {
            id: r.get("id"),
            event_id: r.get("event_id"),
            event_type: r.get("event_type"),
            payload_json: r
                .try_get::<_, Value>("payload_json")
                .unwrap_or_else(|_| json!({})),
            status: r.get("status"),
            attempts: r.get("attempts"),
            last_error: r.get("last_error"),
        }
    }
}

#[derive(Clone, Debug, Copy, PartialEq, Eq, Default)]
pub struct ClaudeRemediationOutcome {
    pub account_changed: bool,
    pub vm_changed: bool,
}

impl ClaudeRemediationOutcome {
    pub fn any_changed(self) -> bool {
        self.account_changed || self.vm_changed
    }
}

#[derive(Clone, Debug)]
pub struct ClaudeHealthCandidate {
    pub account_id: String,
    pub vm_id: Option<String>,
    pub email: Option<String>,
    pub status: String,
    pub schedulable: bool,
    pub vm_schedulable: bool,
    pub vm_origin: Option<String>,
    pub pool_name: String,
    pub health_node_id: String,
    pub code: String,
    pub source: String,
    pub observed_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct GeminiHealthCandidate {
    pub node_id: String,
    pub code: String,
    pub source: String,
    pub observed_at_ms: i64,
    pub pool_name: String,
}

#[derive(Clone, Debug)]
pub struct CodexHealthCandidate {
    pub vm_id: String,
    pub email: Option<String>,
    pub status: String,
    pub schedulable: bool,
    pub vm_origin: Option<String>,
    pub pool_name: String,
    pub code: String,
    pub source: String,
    pub observed_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct OrphanHealthRow {
    pub node_type: String,
    pub node_id: String,
    pub code: String,
}

#[derive(Clone, Debug, Copy, Serialize)]
pub struct PoolWatermark {
    pub active: i64,
    pub total: i64,
}

pub struct RemediationRepo {
    store: Store,
}

impl RemediationRepo {
    pub fn new(store: Store) -> Self {
        Self { store }
    }

    /// Idempotently insert a remediation action. Returns `Ok(Some(id))` if newly inserted,
    /// or `Ok(None)` if `idempotency_key` already existed.
    pub async fn insert_action_idempotent(&self, a: &NewRemediationAction) -> Result<Option<i64>> {
        let c = self.store.db().write().await?;
        let reclaim_secs = a.reclaim_after_hours.map(|h| h.max(1) as f64 * 3600.0);
        let row = c
            .query_opt(
                "INSERT INTO account_remediation_actions (
                    idempotency_key, platform, pool, node_type, node_id, email_masked,
                    ownership_type, supplier_id, supplier_name, severity_class, reason_code,
                    evidence_summary, action_url, trigger_source, remediation_state,
                    actions_taken_json, reclaim_after_at
                ) VALUES (
                    $1, $2, $3, $4, $5, $6,
                    $7, $8, $9, $10, $11,
                    $12, $13, $14, 'open',
                    $15,
                    CASE WHEN $16::double precision IS NOT NULL
                         THEN NOW() + ($16::double precision * INTERVAL '1 second')
                         ELSE NULL END
                )
                ON CONFLICT (idempotency_key) DO NOTHING
                RETURNING id",
                &[
                    &a.idempotency_key,
                    &a.platform,
                    &a.pool,
                    &a.node_type,
                    &a.node_id,
                    &a.email_masked,
                    &a.ownership_type,
                    &a.supplier_id,
                    &a.supplier_name,
                    &a.severity_class,
                    &a.reason_code,
                    &a.evidence_summary,
                    &a.action_url,
                    &a.trigger_source,
                    &a.actions_taken_json,
                    &reclaim_secs,
                ],
            )
            .await?;
        Ok(row.map(|r| r.get::<_, i64>(0)))
    }

    pub async fn list_open_for_node(
        &self,
        node_type: &str,
        node_id: &str,
    ) -> Result<Vec<RemediationActionRow>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, idempotency_key, platform, pool, node_type, node_id, email_masked,
                        ownership_type, supplier_id, supplier_name, severity_class, reason_code,
                        evidence_summary, action_url, trigger_source, remediation_state,
                        actions_taken_json
                 FROM account_remediation_actions
                 WHERE node_type = $1 AND node_id = $2
                   AND remediation_state IN ('open', 'reclaiming')
                 ORDER BY id DESC",
                &[&node_type, &node_id],
            )
            .await?;
        Ok(rows.iter().map(RemediationActionRow::from_row).collect())
    }

    /// List all open/reclaiming remediation actions across all platforms for out-of-band recovery reconciliation.
    pub async fn list_all_open_actions(&self) -> Result<Vec<RemediationActionRow>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, idempotency_key, platform, pool, node_type, node_id, email_masked,
                        ownership_type, supplier_id, supplier_name, severity_class, reason_code,
                        evidence_summary, action_url, trigger_source, remediation_state,
                        actions_taken_json
                 FROM account_remediation_actions
                 WHERE remediation_state IN ('open', 'reclaiming')
                 ORDER BY id ASC",
                &[],
            )
            .await?;
        Ok(rows.iter().map(RemediationActionRow::from_row).collect())
    }

    /// Resolve a specific open/reclaiming remediation action by primary key `id`.
    pub async fn resolve_action_by_id(&self, id: i64) -> Result<bool> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE account_remediation_actions
                 SET remediation_state = 'resolved',
                     resolved_at = NOW(),
                     updated_at = NOW()
                 WHERE id = $1
                   AND remediation_state IN ('open', 'reclaiming')",
                &[&id],
            )
            .await?;
        Ok(n > 0)
    }

    /// Return all `(node_type, node_id)` pairs that currently hold a terminal health state.
    pub async fn list_terminal_health_keys(&self) -> Result<HashSet<(String, String)>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT DISTINCT node_type, node_id
                 FROM scheduler_credential_health_states
                 WHERE code = ANY($1)",
                &[&ALL_TERMINAL_CODES],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, String>("node_type"),
                    r.get::<_, String>("node_id"),
                )
            })
            .collect())
    }

    /// Check whether a Claude account still exists (`deleted_at IS NULL`) and whether both the
    /// account row and its optional linked VM row are currently active and schedulable.
    pub async fn claude_account_live_schedulable(
        &self,
        id_or_vm_id: &str,
    ) -> Result<Option<(String, Option<String>, bool)>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT a.id,
                        a.vm_id,
                        (a.status = 'active' AND a.schedulable != 0
                         AND (a.vm_id IS NULL OR a.vm_id = '' OR COALESCE(v.schedulable, 1) != 0)) AS active_ok
                 FROM accounts a
                 LEFT JOIN vms v ON v.id = a.vm_id
                 WHERE (a.id = $1 OR a.vm_id = $1)
                   AND a.deleted_at IS NULL
                 LIMIT 1",
                &[&id_or_vm_id],
            )
            .await?;
        Ok(row.map(|r| {
            (
                r.get::<_, String>("id"),
                r.get::<_, Option<String>>("vm_id"),
                r.get::<_, bool>("active_ok"),
            )
        }))
    }

    /// Check whether a Codex VM row exists and is currently active and schedulable.
    pub async fn codex_vm_live_schedulable(&self, vm_id: &str) -> Result<Option<bool>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT (COALESCE(status, '') NOT IN ('disabled', 'deleted', 'stopped', 'error', 'dead')
                         AND COALESCE(schedulable, 1) != 0) AS active_ok
                 FROM vms
                 WHERE id = $1
                 LIMIT 1",
                &[&vm_id],
            )
            .await?;
        Ok(row.map(|r| r.get::<_, bool>("active_ok")))
    }

    /// Check if an open/reclaiming remediation action already exists for `(node_type, node_id, severity_class)`.
    pub async fn has_open_action_for_node(
        &self,
        node_type: &str,
        node_id: &str,
        severity_class: &str,
    ) -> Result<bool> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                "SELECT 1
                 FROM account_remediation_actions
                 WHERE node_type = $1 AND node_id = $2
                   AND severity_class = $3
                   AND remediation_state IN ('open', 'reclaiming')
                 LIMIT 1",
                &[&node_type, &node_id, &severity_class],
            )
            .await?;
        Ok(row.is_some())
    }

    /// Resolve a Claude account's canonical `(account_id, vm_id)` from either `id` or `vm_id`.
    pub async fn resolve_claude_account_ids(
        &self,
        id_or_vm_id: &str,
    ) -> Result<Option<(String, Option<String>)>> {
        let c = self.store.db().hot().await?;
        let row = c
            .query_opt(
                // A slot id can match earlier accounts too: the one the slot runs now comes first.
                &format!(
                    "SELECT a.id, a.vm_id
                 FROM accounts a
                 LEFT JOIN vms v ON v.id = a.vm_id
                 WHERE (a.id = $1 OR a.vm_id = $1)
                   AND a.deleted_at IS NULL
                 ORDER BY (a.id = $1) DESC,
                          COALESCE(a.id = {SLOT_ACCOUNT_KEY}, FALSE) DESC,
                          (a.id = COALESCE(v.account_uuid, '')) DESC
                 LIMIT 1"
                ),
                &[&id_or_vm_id],
            )
            .await?;
        Ok(row.map(|r| {
            (
                r.get::<_, String>("id"),
                r.get::<_, Option<String>>("vm_id"),
            )
        }))
    }

    /// Resolve all open/reclaiming remediation actions for a node.
    pub async fn resolve_open_for_node(&self, node_type: &str, node_id: &str) -> Result<u64> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "UPDATE account_remediation_actions
                 SET remediation_state = 'resolved',
                     resolved_at = NOW(),
                     updated_at = NOW()
                 WHERE node_type = $1 AND node_id = $2
                   AND remediation_state IN ('open', 'reclaiming')",
                &[&node_type, &node_id],
            )
            .await?;
        Ok(n)
    }

    /// A person is enabling this node: evidence up to now no longer stops it.
    pub async fn stamp_manual_enable(&self, node_type: &str, node_id: &str) -> Result<()> {
        let key = format!("{MANUAL_ENABLE_KEY}{node_type}:{node_id}");
        self.store
            .settings()
            .set(&key, &json!(self.store.now_ms()))
            .await?;
        Ok(())
    }

    /// A person enabled this node: stamp it, undo what the reconciler wrote and resolve its
    /// actions. `account_id` is the `accounts.id` of the Claude account when the slot mirror may
    /// still show the previous one. Returns whether the reconciler had stopped the node.
    pub async fn finish_manual_enable(
        &self,
        node_type: &str,
        node_id: &str,
        account_id: Option<&str>,
    ) -> Result<Committed<bool>> {
        self.stamp_manual_enable(node_type, node_id).await?;
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let now = self.store.now_iso();
        // Only the account the slot runs now, with its row from before accounts were split by
        // organization: an earlier account of the slot stays stopped.
        let accounts: Vec<String> = if node_type == "claude_vm" {
            tx.query(
                &format!(
                    "WITH cur AS (
                     SELECT COALESCE($2::text, (SELECT {SLOT_ACCOUNT_KEY} FROM vms v WHERE v.id = $1)) AS id
                 )
                 SELECT a.id FROM accounts a, cur
                 WHERE a.deleted_at IS NULL
                   AND (a.id = cur.id
                        OR (cur.id LIKE 'claude:%' AND a.vm_id = $1 AND a.id = split_part(cur.id, ':', 2))
                        OR (cur.id IS NULL AND (a.vm_id = $1 OR a.id = $1)))"
                ),
                &[&node_id, &account_id],
            )
            .await?
            .iter()
            .map(|r| r.get("id"))
            .collect()
        } else {
            Vec::new()
        };
        let enabled = tx
            .execute(
                "UPDATE accounts
                 SET status = 'active', schedulable = 1, updated_at = $2
                 WHERE id = ANY($1) AND (status = 'disabled' OR schedulable = 0)",
                &[&accounts, &now],
            )
            .await?;
        let resolved = tx
            .execute(
                "UPDATE account_remediation_actions
                 SET remediation_state = 'resolved', resolved_at = NOW(), updated_at = NOW()
                 WHERE remediation_state <> 'resolved'
                   AND ((node_type = $1 AND node_id = $2)
                        OR (node_type = 'account' AND node_id = ANY($3)))",
                &[&node_type, &node_id, &accounts],
            )
            .await?;
        tx.commit().await?;
        drop(c);
        if node_type == "codex_vm" && resolved > 0 {
            return self
                .recover_codex_vm(node_id)
                .await
                .map(|c| c.map(|_| true));
        }
        let stopped = enabled > 0 || resolved > 0;
        Ok(committed_if(stopped, enabled > 0, &["accounts"]))
    }

    /// List Class-A open remediation actions whose `reclaim_after_at <= NOW()`.
    pub async fn list_due_for_reclaim(&self, limit: i64) -> Result<Vec<RemediationActionRow>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, idempotency_key, platform, pool, node_type, node_id, email_masked,
                        ownership_type, supplier_id, supplier_name, severity_class, reason_code,
                        evidence_summary, action_url, trigger_source, remediation_state,
                        actions_taken_json
                 FROM account_remediation_actions
                 WHERE severity_class = 'A'
                   AND remediation_state = 'open'
                   AND reclaim_after_at IS NOT NULL
                   AND reclaim_after_at <= NOW()
                 ORDER BY reclaim_after_at ASC
                 LIMIT $1",
                &[&limit],
            )
            .await?;
        Ok(rows.iter().map(RemediationActionRow::from_row).collect())
    }

    /// Mark an open remediation action as `reclaimed` and append a note into `actions_taken_json`.
    pub async fn mark_reclaimed(&self, id: i64, action_entry: &str) -> Result<bool> {
        let c = self.store.db().write().await?;
        let patch = json!([action_entry]);
        let n = c
            .execute(
                "UPDATE account_remediation_actions
                 SET remediation_state = 'reclaimed',
                     actions_taken_json = COALESCE(actions_taken_json, '[]'::jsonb) || $2::jsonb,
                     updated_at = NOW()
                 WHERE id = $1 AND remediation_state = 'open'",
                &[&id, &patch],
            )
            .await?;
        Ok(n > 0)
    }

    /// Enqueue an AFO sync outbox event idempotently by `event_id`.
    pub async fn enqueue_outbox(
        &self,
        event_id: &str,
        event_type: &str,
        payload_json: &Value,
    ) -> Result<bool> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "INSERT INTO afo_sync_outbox (event_id, event_type, payload_json, status, attempts, next_attempt_at)
                 VALUES ($1, $2, $3, 'pending', 0, NOW())
                 ON CONFLICT (event_id) DO NOTHING",
                &[&event_id, &event_type, payload_json],
            )
            .await?;
        Ok(n > 0)
    }

    /// Fetch pending outbox rows whose `next_attempt_at <= NOW()`.
    pub async fn list_due_outbox(&self, limit: i64) -> Result<Vec<OutboxRow>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT id, event_id, event_type, payload_json, status, attempts, last_error
                 FROM afo_sync_outbox
                 WHERE status = 'pending' AND next_attempt_at <= NOW()
                 ORDER BY id ASC
                 LIMIT $1",
                &[&limit],
            )
            .await?;
        Ok(rows.iter().map(OutboxRow::from_row).collect())
    }

    pub async fn mark_outbox_delivered(&self, id: i64) -> Result<()> {
        let c = self.store.db().write().await?;
        c.execute(
            "UPDATE afo_sync_outbox
             SET status = 'delivered', delivered_at = NOW(), last_error = ''
             WHERE id = $1",
            &[&id],
        )
        .await?;
        Ok(())
    }

    pub async fn mark_outbox_failed(
        &self,
        id: i64,
        next_attempts: i32,
        backoff_secs: i64,
        last_error: &str,
        dead: bool,
    ) -> Result<()> {
        let c = self.store.db().write().await?;
        let err_short: String = last_error.chars().take(500).collect();
        if dead {
            c.execute(
                "UPDATE afo_sync_outbox
                 SET status = 'dead', attempts = $2, last_error = $3
                 WHERE id = $1",
                &[&id, &next_attempts, &err_short],
            )
            .await?;
        } else {
            let secs = backoff_secs.max(1) as f64;
            c.execute(
                "UPDATE afo_sync_outbox
                 SET attempts = $2,
                     next_attempt_at = NOW() + ($3::double precision * INTERVAL '1 second'),
                     last_error = $4
                 WHERE id = $1",
                &[&id, &next_attempts, &secs, &err_short],
            )
            .await?;
        }
        Ok(())
    }

    /// Query active/schedulable Claude accounts (or linked VMs that are still schedulable)
    /// that have Class-A or Class-B terminal health states.
    pub async fn list_claude_terminal_candidates(&self) -> Result<Vec<ClaudeHealthCandidate>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                &format!(
                    "SELECT DISTINCT ON (a.id)
                        a.id AS account_id,
                        a.vm_id,
                        a.email,
                        a.status,
                        a.schedulable,
                        COALESCE(v.schedulable, 0) AS vm_schedulable,
                        v.origin AS vm_origin,
                        COALESCE((
                            SELECT sp.name
                            FROM scheduler_pool_members spm
                            JOIN scheduler_pools sp ON sp.id = spm.pool_id
                            WHERE spm.enabled != 0
                              AND spm.node_type IN ('account', 'claude_vm')
                              AND (spm.node_id = a.id OR spm.node_id = a.vm_id)
                            ORDER BY sp.sort_order ASC
                            LIMIT 1
                        ), '') AS pool_name,
                        h.node_id AS health_node_id,
                        h.code,
                        h.source,
                        h.observed_at_ms
                 FROM scheduler_credential_health_states h
                 JOIN accounts a
                   ON h.node_type IN ('account', 'claude_vm')
                  AND (h.node_id = a.id OR h.node_id = a.vm_id)
                 LEFT JOIN vms v ON v.id = a.vm_id
                 LEFT JOIN settings m
                   ON m.key = $4::text || 'claude_vm:' || COALESCE(NULLIF(a.vm_id, ''), a.id)
                 WHERE a.deleted_at IS NULL
                   AND COALESCE(a.platform, 'claude') IN ('claude', 'anthropic')
                   AND h.code = ANY($1)
                   -- Evidence is kept per slot. It only speaks for the account the slot runs now,
                   -- and only since that account and that slot exist.
                   AND (COALESCE({SLOT_ACCOUNT_KEY}, a.id) = a.id
                        OR (a.id = v.account_uuid AND NOT EXISTS (
                            SELECT 1 FROM accounts s
                            WHERE s.id = {SLOT_ACCOUNT_KEY} AND s.deleted_at IS NULL)))
                   AND h.observed_at_ms > GREATEST(
                       COALESCE(m.value::bigint, 0),
                       CASE WHEN pg_input_is_valid(a.created_at, 'timestamptz')
                            THEN EXTRACT(EPOCH FROM a.created_at::timestamptz) * 1000 ELSE 0 END,
                       CASE WHEN pg_input_is_valid(v.created_at, 'timestamptz')
                            THEN EXTRACT(EPOCH FROM v.created_at::timestamptz) * 1000 ELSE 0 END
                   )
                   AND (
                       (h.code = ANY($2) AND (a.status != 'disabled' OR a.schedulable != 0 OR COALESCE(v.schedulable, 0) != 0))
                       OR
                       (h.code = ANY($3) AND (a.schedulable != 0 OR COALESCE(v.schedulable, 0) != 0))
                   )
                 ORDER BY a.id,
                          CASE WHEN h.code IN ('account_banned', 'credential_revoked') THEN 0 ELSE 1 END,
                          h.observed_at_ms DESC"
                ),
                &[
                    &ALL_TERMINAL_CODES,
                    &CLASS_A_CODES,
                    &CLASS_B_CODES,
                    &MANUAL_ENABLE_KEY,
                ],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| ClaudeHealthCandidate {
                account_id: r.get("account_id"),
                vm_id: r.get("vm_id"),
                email: r.get("email"),
                status: r.get("status"),
                schedulable: r.get::<_, i32>("schedulable") != 0,
                vm_schedulable: r.get::<_, i32>("vm_schedulable") != 0,
                vm_origin: r.get("vm_origin"),
                pool_name: r.get("pool_name"),
                health_node_id: r.get("health_node_id"),
                code: r.get("code"),
                source: r.get("source"),
                observed_at_ms: r.get("observed_at_ms"),
            })
            .collect())
    }

    /// Query Gemini environments with Class-A or Class-B terminal health states.
    pub async fn list_gemini_terminal_candidates(&self) -> Result<Vec<GeminiHealthCandidate>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT DISTINCT ON (h.node_id)
                        h.node_id,
                        h.code,
                        h.source,
                        h.observed_at_ms,
                        COALESCE((
                            SELECT sp.name
                            FROM scheduler_pool_members spm
                            JOIN scheduler_pools sp ON sp.id = spm.pool_id
                            WHERE spm.enabled != 0
                              AND spm.node_type = 'gemini_env'
                              AND spm.node_id = h.node_id
                            ORDER BY sp.sort_order ASC
                            LIMIT 1
                        ), '') AS pool_name
                 FROM scheduler_credential_health_states h
                 LEFT JOIN settings m ON m.key = $2::text || 'gemini_env:' || h.node_id
                 WHERE h.node_type = 'gemini_env'
                   AND h.code = ANY($1)
                   -- Host accounts in these states are tested again every hour. Such a row can
                   -- only be left over from an earlier build.
                   AND NOT (h.channel = 'gemini_host'
                            AND h.code IN ('verify_account', 'location_unsupported',
                                           'client_unsupported', 'account_ineligible'))
                   AND h.observed_at_ms > COALESCE(m.value::bigint, 0)
                 ORDER BY h.node_id,
                          CASE WHEN h.code IN ('account_banned', 'credential_revoked') THEN 0 ELSE 1 END,
                          h.observed_at_ms DESC",
                &[&ALL_TERMINAL_CODES, &MANUAL_ENABLE_KEY],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| GeminiHealthCandidate {
                node_id: r.get("node_id"),
                code: r.get("code"),
                source: r.get("source"),
                observed_at_ms: r.get("observed_at_ms"),
                pool_name: r.get("pool_name"),
            })
            .collect())
    }

    /// Query active/schedulable Codex VMs that have Class-A or Class-B terminal health states.
    pub async fn list_codex_terminal_candidates(&self) -> Result<Vec<CodexHealthCandidate>> {
        let c = self.store.db().hot().await?;
        let rows = c
            .query(
                "SELECT DISTINCT ON (v.id)
                        v.id AS vm_id,
                        v.email,
                        COALESCE(v.status, '') AS status,
                        COALESCE(v.schedulable, 1) AS schedulable,
                        v.origin AS vm_origin,
                        COALESCE((
                            SELECT sp.name
                            FROM scheduler_pool_members spm
                            JOIN scheduler_pools sp ON sp.id = spm.pool_id
                            WHERE spm.enabled != 0
                              AND spm.node_type = 'codex_vm'
                              AND spm.node_id = v.id
                            ORDER BY sp.sort_order ASC
                            LIMIT 1
                        ), '') AS pool_name,
                        h.code,
                        h.source,
                        h.observed_at_ms
                 FROM scheduler_credential_health_states h
                 JOIN vms v
                   ON h.node_type = 'codex_vm'
                  AND h.node_id = v.id
                 LEFT JOIN settings m ON m.key = $4::text || 'codex_vm:' || v.id
                 WHERE h.code = ANY($1)
                   AND h.observed_at_ms > GREATEST(
                       COALESCE(m.value::bigint, 0),
                       CASE WHEN pg_input_is_valid(v.created_at, 'timestamptz')
                            THEN EXTRACT(EPOCH FROM v.created_at::timestamptz) * 1000 ELSE 0 END
                   )
                   AND (
                       (h.code = ANY($2) AND (COALESCE(v.status, '') != 'disabled' OR COALESCE(v.schedulable, 1) != 0))
                       OR
                       (h.code = ANY($3) AND COALESCE(v.schedulable, 1) != 0)
                   )
                 ORDER BY v.id,
                          CASE WHEN h.code IN ('account_banned', 'credential_revoked') THEN 0 ELSE 1 END,
                          h.observed_at_ms DESC",
                &[
                    &ALL_TERMINAL_CODES,
                    &CLASS_A_CODES,
                    &CLASS_B_CODES,
                    &MANUAL_ENABLE_KEY,
                ],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|r| CodexHealthCandidate {
                vm_id: r.get("vm_id"),
                email: r.get("email"),
                status: r.get("status"),
                schedulable: r.get::<_, i32>("schedulable") != 0,
                vm_origin: r.get("vm_origin"),
                pool_name: r.get("pool_name"),
                code: r.get("code"),
                source: r.get("source"),
                observed_at_ms: r.get("observed_at_ms"),
            })
            .collect())
    }

    /// Reconcile a Codex `vms` row for Class A (`status='disabled', schedulable=0`)
    /// or Class B (`schedulable=0`, preserving credentials and status).
    pub async fn apply_codex_vm_remediation(
        &self,
        vm_id: &str,
        severity_class: &str,
    ) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let now = self.store.now_iso();
        let n = if severity_class == "A" {
            c.execute(
                "UPDATE vms
                 SET status = 'disabled', schedulable = 0, updated_at = $2
                 WHERE id = $1 AND (COALESCE(status, '') != 'disabled' OR COALESCE(schedulable, 1) != 0)",
                &[&vm_id, &now],
            )
            .await?
        } else {
            c.execute(
                "UPDATE vms
                 SET schedulable = 0, updated_at = $2
                 WHERE id = $1 AND COALESCE(schedulable, 1) != 0",
                &[&vm_id, &now],
            )
            .await?
        };
        Ok(committed_if(n > 0, n > 0, &["vms"]))
    }

    /// Re-enable a Codex VM (`status='running', schedulable=1`).
    pub async fn recover_codex_vm(&self, vm_id: &str) -> Result<Committed<bool>> {
        let c = self.store.db().write().await?;
        let now = self.store.now_iso();
        let n = c
            .execute(
                "UPDATE vms
                 SET status = CASE WHEN status = 'disabled' OR COALESCE(status, '') = '' THEN 'running' ELSE status END,
                     schedulable = 1,
                     updated_at = $2
                 WHERE id = $1",
                &[&vm_id, &now],
            )
            .await?;
        Ok(committed_if(n > 0, n > 0, &["vms"]))
    }

    /// Query pool watermark (`active / total`) for Codex VMs (scoped by pool name if non-empty).
    pub async fn codex_pool_watermark(&self, pool_name: &str) -> Result<PoolWatermark> {
        let c = self.store.db().hot().await?;
        let row = if pool_name.trim().is_empty() {
            c.query_one(
                "SELECT COUNT(*) FILTER (WHERE COALESCE(v.status, '') != 'disabled' AND COALESCE(v.schedulable, 1) != 0)::bigint AS active,
                        COUNT(*)::bigint AS total
                 FROM vms v
                 WHERE EXISTS (SELECT 1 FROM codex_slot_runtime csr WHERE csr.slot_id = v.id)
                    OR EXISTS (
                        SELECT 1 FROM scheduler_pool_members spm
                        WHERE spm.node_type = 'codex_vm' AND spm.node_id = v.id
                    )",
                &[],
            )
            .await?
        } else {
            c.query_one(
                "SELECT COUNT(DISTINCT v.id) FILTER (WHERE COALESCE(v.status, '') != 'disabled' AND COALESCE(v.schedulable, 1) != 0)::bigint AS active,
                        COUNT(DISTINCT v.id)::bigint AS total
                 FROM vms v
                 JOIN scheduler_pool_members spm
                   ON spm.enabled != 0
                  AND spm.node_type = 'codex_vm'
                  AND spm.node_id = v.id
                 JOIN scheduler_pools sp ON sp.id = spm.pool_id
                 WHERE sp.name = $1",
                &[&pool_name],
            )
            .await?
        };
        Ok(PoolWatermark {
            active: row.get("active"),
            total: row.get("total"),
        })
    }

    /// Reconcile a Claude `accounts` row (and its linked `vms` row, if any) for
    /// Class A (`status='disabled', schedulable=0`, `vms.schedulable=0`)
    /// or Class B (`schedulable=0`, `vms.schedulable=0`, preserving credentials and status).
    pub async fn apply_claude_account_remediation(
        &self,
        account_id: &str,
        vm_id: Option<&str>,
        severity_class: &str,
    ) -> Result<Committed<ClaudeRemediationOutcome>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let now = self.store.now_iso();
        let acc_rows = if severity_class == "A" {
            tx.execute(
                "UPDATE accounts
                 SET status = 'disabled', schedulable = 0, updated_at = $2
                 WHERE id = $1 AND (status != 'disabled' OR schedulable != 0)",
                &[&account_id, &now],
            )
            .await?
        } else {
            tx.execute(
                "UPDATE accounts
                 SET schedulable = 0, updated_at = $2
                 WHERE id = $1 AND schedulable != 0",
                &[&account_id, &now],
            )
            .await?
        };
        let vm_rows = if let Some(vid) = vm_id.map(str::trim).filter(|v| !v.is_empty()) {
            tx.execute(
                "UPDATE vms
                 SET schedulable = 0, updated_at = $2
                 WHERE id = $1 AND schedulable != 0",
                &[&vid, &now],
            )
            .await?
        } else {
            0
        };
        tx.commit().await?;
        let outcome = ClaudeRemediationOutcome {
            account_changed: acc_rows > 0,
            vm_changed: vm_rows > 0,
        };
        let tables: &[&str] = if outcome.vm_changed {
            &["accounts", "vms"]
        } else {
            &["accounts"]
        };
        Ok(committed_if(outcome, outcome.any_changed(), tables))
    }

    /// Re-enable a Claude account (`status='active', schedulable=1`) and its linked VM
    /// (`vms.schedulable=1`) by `id` or `vm_id`.
    pub async fn recover_claude_account(
        &self,
        node_id: &str,
    ) -> Result<Committed<ClaudeRemediationOutcome>> {
        let mut c = self.store.db().write().await?;
        let tx = c.transaction().await?;
        let now = self.store.now_iso();
        let acc_rows = tx
            .execute(
                "UPDATE accounts
                 SET status = 'active', schedulable = 1, updated_at = $2
                 WHERE (id = $1 OR vm_id = $1) AND deleted_at IS NULL",
                &[&node_id, &now],
            )
            .await?;
        let vm_rows = tx
            .execute(
                "UPDATE vms
                 SET schedulable = 1, updated_at = $2
                 WHERE (
                     id = $1
                     OR id IN (
                         SELECT vm_id
                         FROM accounts
                         WHERE id = $1
                           AND vm_id IS NOT NULL
                           AND vm_id != ''
                           AND deleted_at IS NULL
                     )
                 )
                   AND schedulable = 0",
                &[&node_id, &now],
            )
            .await?;
        tx.commit().await?;
        let outcome = ClaudeRemediationOutcome {
            account_changed: acc_rows > 0,
            vm_changed: vm_rows > 0,
        };
        let tables: &[&str] = if outcome.vm_changed {
            &["accounts", "vms"]
        } else {
            &["accounts"]
        };
        Ok(committed_if(outcome, outcome.any_changed(), tables))
    }

    /// Delete `scheduler_credential_health_states` rows for a node upon recovery.
    pub async fn clear_health_states_for_node(
        &self,
        node_type: &str,
        node_id: &str,
    ) -> Result<u64> {
        let c = self.store.db().write().await?;
        let n = c
            .execute(
                "DELETE FROM scheduler_credential_health_states
                 WHERE node_type = $1 AND node_id = $2",
                &[&node_type, &node_id],
            )
            .await?;
        Ok(n)
    }

    /// Query orphan `scheduler_credential_health_states` rows:
    /// - `node_type = 'account'` whose `node_id` is not in `accounts` (`id` or `vm_id`)
    /// - `node_type = 'gemini_env'` whose `node_id` is not in `live_gemini_env_ids`
    ///   (only evaluated when `live_gemini_env_ids` is `Some` so a host outage never triggers false orphans).
    pub async fn list_orphan_health_states(
        &self,
        live_gemini_env_ids: Option<&[String]>,
    ) -> Result<Vec<OrphanHealthRow>> {
        let c = self.store.db().hot().await?;
        let mut out = Vec::new();
        let account_rows = c
            .query(
                "SELECT DISTINCT h.node_type, h.node_id, h.code
                 FROM scheduler_credential_health_states h
                 WHERE h.node_type IN ('account', 'claude_vm')
                   AND NOT EXISTS (
                       SELECT 1 FROM accounts a
                       WHERE (a.id = h.node_id OR a.vm_id = h.node_id)
                         AND a.deleted_at IS NULL
                   )",
                &[],
            )
            .await?;
        for r in account_rows {
            out.push(OrphanHealthRow {
                node_type: r.get("node_type"),
                node_id: r.get("node_id"),
                code: r.get("code"),
            });
        }
        if let Some(live_ids) = live_gemini_env_ids {
            let gem_rows = c
                .query(
                    "SELECT DISTINCT h.node_type, h.node_id, h.code
                     FROM scheduler_credential_health_states h
                     WHERE h.node_type = 'gemini_env'
                       AND NOT (h.node_id = ANY($1))",
                    &[&live_ids],
                )
                .await?;
            for r in gem_rows {
                out.push(OrphanHealthRow {
                    node_type: r.get("node_type"),
                    node_id: r.get("node_id"),
                    code: r.get("code"),
                });
            }
        }
        Ok(out)
    }

    /// Delete orphan `scheduler_credential_health_states` rows.
    pub async fn delete_orphan_health_states(
        &self,
        live_gemini_env_ids: Option<&[String]>,
    ) -> Result<u64> {
        let c = self.store.db().write().await?;
        let mut total = c
            .execute(
                "DELETE FROM scheduler_credential_health_states h
                 WHERE h.node_type IN ('account', 'claude_vm')
                   AND NOT EXISTS (
                       SELECT 1 FROM accounts a
                       WHERE (a.id = h.node_id OR a.vm_id = h.node_id)
                         AND a.deleted_at IS NULL
                   )",
                &[],
            )
            .await?;
        if let Some(live_ids) = live_gemini_env_ids {
            total += c
                .execute(
                    "DELETE FROM scheduler_credential_health_states h
                     WHERE h.node_type = 'gemini_env'
                       AND NOT (h.node_id = ANY($1))",
                    &[&live_ids],
                )
                .await?;
        }
        Ok(total)
    }

    /// Count successful (2xx) requests in the last 24h for a given `node_id` (`account_id` or `vm_id`).
    pub async fn count_ok_requests_24h(&self, node_id: &str) -> Result<i64> {
        let c = self.store.db().hot().await?;
        let since = iso_from_ms(self.store.now_ms() - 86_400_000);
        let row = c
            .query_one(
                "SELECT COUNT(*)::bigint
                 FROM usage_logs
                 WHERE created_at >= $2
                   AND status >= 200 AND status < 300
                   AND (COALESCE(final_account_id, account_id) = $1 OR account_id = $1 OR vm_id = $1)",
                &[&node_id, &since],
            )
            .await?;
        Ok(row.get::<_, i64>(0))
    }

    /// Batch-count successful (2xx) requests in the last 24h for all given `node_ids` in a single query.
    pub async fn count_ok_requests_24h_batch(
        &self,
        node_ids: &[String],
    ) -> Result<HashMap<String, i64>> {
        if node_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let c = self.store.db().hot().await?;
        let since = iso_from_ms(self.store.now_ms() - 86_400_000);
        let rows = c
            .query(
                "SELECT COALESCE(final_account_id, account_id) AS eff_account_id,
                        account_id,
                        vm_id,
                        COUNT(*)::bigint AS cnt
                 FROM usage_logs
                 WHERE created_at >= $2
                   AND status BETWEEN 200 AND 299
                   AND (
                       COALESCE(final_account_id, account_id) = ANY($1)
                       OR account_id = ANY($1)
                       OR vm_id = ANY($1)
                   )
                 GROUP BY 1, 2, 3",
                &[&node_ids, &since],
            )
            .await?;
        let wanted: HashSet<&str> = node_ids.iter().map(String::as_str).collect();
        let mut counts: HashMap<String, i64> = HashMap::new();
        for row in rows {
            let eff: Option<String> = row.get("eff_account_id");
            let acc: Option<String> = row.get("account_id");
            let vm: Option<String> = row.get("vm_id");
            let cnt: i64 = row.get("cnt");
            let mut matched: HashSet<&str> = HashSet::new();
            for candidate in [eff.as_deref(), acc.as_deref(), vm.as_deref()]
                .into_iter()
                .flatten()
            {
                if wanted.contains(candidate) && matched.insert(candidate) {
                    *counts.entry(candidate.to_owned()).or_insert(0) += cnt;
                }
            }
        }
        Ok(counts)
    }

    /// Query pool watermark (`active / total`) for Claude accounts (scoped by pool name if non-empty).
    pub async fn claude_pool_watermark(&self, pool_name: &str) -> Result<PoolWatermark> {
        let c = self.store.db().hot().await?;
        let row = if pool_name.trim().is_empty() {
            c.query_one(
                "SELECT COUNT(*) FILTER (WHERE status = 'active' AND schedulable != 0)::bigint AS active,
                        COUNT(*)::bigint AS total
                 FROM accounts
                 WHERE deleted_at IS NULL
                   AND COALESCE(platform, 'claude') IN ('claude', 'anthropic')",
                &[],
            )
            .await?
        } else {
            c.query_one(
                "SELECT COUNT(DISTINCT a.id) FILTER (WHERE a.status = 'active' AND a.schedulable != 0)::bigint AS active,
                        COUNT(DISTINCT a.id)::bigint AS total
                 FROM accounts a
                 JOIN scheduler_pool_members spm
                   ON spm.enabled != 0
                  AND spm.node_type IN ('account', 'claude_vm')
                  AND (spm.node_id = a.id OR spm.node_id = a.vm_id)
                 JOIN scheduler_pools sp ON sp.id = spm.pool_id
                 WHERE sp.name = $1
                   AND a.deleted_at IS NULL",
                &[&pool_name],
            )
            .await?
        };
        Ok(PoolWatermark {
            active: row.get("active"),
            total: row.get("total"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_severity_maps_a_and_b_codes() {
        assert_eq!(classify_severity("account_banned"), Some("A"));
        assert_eq!(classify_severity("credential_revoked"), Some("A"));
        assert_eq!(classify_severity("verify_account"), Some("B"));
        assert_eq!(classify_severity("reauth"), Some("B"));
        assert_eq!(classify_severity("location_unsupported"), Some("B"));
        assert_eq!(classify_severity("client_unsupported"), Some("B"));
        assert_eq!(classify_severity("account_ineligible"), Some("B"));
        assert_eq!(classify_severity("rate_limited"), None);
        assert_eq!(classify_severity("unknown"), None);
    }

    #[test]
    fn claude_remediation_outcome_tracks_account_and_vm_changes() {
        assert!(!ClaudeRemediationOutcome::default().any_changed());
        assert!(
            ClaudeRemediationOutcome {
                account_changed: true,
                vm_changed: false,
            }
            .any_changed()
        );
        assert!(
            ClaudeRemediationOutcome {
                account_changed: false,
                vm_changed: true,
            }
            .any_changed()
        );
    }

    #[test]
    fn migration_065_is_embedded_and_valid_sql() {
        let files = crate::migrations::embedded_migrations().expect("embedded migrations");
        let m = files
            .iter()
            .find(|f| f.name == "065_account_remediation.sql")
            .expect("065_account_remediation.sql must be embedded");
        assert_eq!(m.version, "065");
        assert!(
            m.sql
                .contains("CREATE TABLE IF NOT EXISTS account_remediation_actions")
        );
        assert!(m.sql.contains("CREATE TABLE IF NOT EXISTS afo_sync_outbox"));
        let stmts = crate::sql_split::split_sql_statements(&m.sql);
        assert_eq!(stmts.len(), 5, "2 tables + 3 indexes");
    }
}
