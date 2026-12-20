use deadpool_postgres::Transaction;
pub use scheduler_proto::CodexGrant;
use tokio_postgres::Error;

/// Keep the reason and deadline inseparable from their grant even after a
/// seven-column writer has updated the compatibility fields during rollout.
pub const ACTIVE_PENALTIES: &str = "SELECT node_type,node_id,model_scope,
    COALESCE(codex_penalty->>'reason',reason) AS reason,
    COALESCE((codex_penalty->>'cooldown_until_ms')::bigint,cooldown_until_ms) AS cooldown_until_ms,
    COALESCE((codex_penalty->>'ladder_step')::integer,ladder_step) AS ladder_step,
    codex_grant,COALESCE(codex_penalty->>'updated_at',updated_at) AS updated_at
    FROM scheduler_node_penalties
    WHERE COALESCE((codex_penalty->>'cooldown_until_ms')::bigint,cooldown_until_ms)>$1";

/// Serialize even an absent row. Quota, authorization errors, and penalties share
/// the fence, so a waiter with an old topology cannot resurrect a retired grant.
pub async fn claim_codex_grant(
    tx: &Transaction<'_>,
    id: &str,
    grant: &CodexGrant,
) -> Result<bool, Error> {
    claim(tx, id, grant, true).await
}

/// An explicit replacement retires even an unversioned row for the same account.
pub async fn replace_codex_grant(
    tx: &Transaction<'_>,
    id: &str,
    grant: &CodexGrant,
) -> Result<bool, Error> {
    claim(tx, id, grant, false).await
}

async fn claim(
    tx: &Transaction<'_>,
    id: &str,
    grant: &CodexGrant,
    adopt_legacy: bool,
) -> Result<bool, Error> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext('codex_slot_runtime'), hashtext($1))",
        &[&id],
    )
    .await?;
    let account = scheduler_proto::codex_quota::quota_account(&grant.account_key);
    let version = grant.version.map(|v| v.to_string());
    let held = tx
        .query_opt(
            "SELECT grant_version > $2::text::numeric, grant_version = $2::text::numeric,
                grant_account IS NOT DISTINCT FROM $3::text
         FROM codex_slot_revision WHERE vm_id=$1 AND grant_version IS NOT NULL FOR UPDATE",
            &[&id, &version, &account],
        )
        .await?;
    if let Some(row) = &held {
        if version.is_none() || row.get::<_, bool>(0) {
            return Ok(false);
        }
        if row.get::<_, bool>(1) {
            return Ok(row.get(2));
        }
    }
    let Some(version) = version else {
        return Ok(true);
    };
    // This is the first writer for this generation. A later replacement notification
    // for the same generation must preserve any row already committed by this writer.
    let mut revision = 0_i64;
    if let Some(runtime) = tx
        .query_opt(
            "SELECT extra_json FROM codex_slot_runtime WHERE vm_id=$1 FOR UPDATE",
            &[&id],
        )
        .await?
    {
        let extra = runtime
            .get::<_, Option<String>>(0)
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        if adopt_legacy
            && held.is_none()
            && extra
                .as_ref()
                .is_some_and(|e| scheduler_proto::codex_quota::legacy_quota_owned(e, account))
        {
            tx.execute(
                "UPDATE codex_slot_runtime SET extra_json=jsonb_set(extra_json::jsonb,
                '{codex_grant_version}', to_jsonb($2::text::numeric))::text WHERE vm_id=$1",
                &[&id, &version],
            )
            .await?;
        } else {
            revision = extra.and_then(|e| e["codex_row_rev"].as_i64()).unwrap_or(0);
            tx.execute("DELETE FROM codex_slot_runtime WHERE vm_id=$1", &[&id])
                .await?;
        }
    }
    tx.execute(
        "INSERT INTO codex_slot_revision AS held(vm_id,last_deleted,grant_version,grant_account)
        VALUES ($1,$2,$3::text::numeric,$4) ON CONFLICT(vm_id) DO UPDATE SET
        last_deleted=GREATEST(held.last_deleted,EXCLUDED.last_deleted),
        grant_version=EXCLUDED.grant_version,grant_account=EXCLUDED.grant_account",
        &[&id, &revision, &version, &account],
    )
    .await?;
    Ok(true)
}
