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

/// Called under the revision fence, before a first writer can discard evidence
/// of the old owner. Partial stores (including quota-only tools) may lack either
/// scheduler table. Keep the original penalty snapshot when completing a
/// versioned fallback, even if a legacy writer changed compatibility columns.
pub async fn adopt_legacy_state(tx: &Transaction<'_>, id: &str, owner: &str) -> Result<(), Error> {
    let tables = tx.query_one("SELECT
        EXISTS(SELECT FROM pg_attribute WHERE attrelid=to_regclass('scheduler_node_penalties') AND attname='codex_penalty' AND NOT attisdropped),
        EXISTS(SELECT FROM pg_attribute WHERE attrelid=to_regclass('scheduler_credential_health_states') AND attname='codex_grant' AND NOT attisdropped)", &[]).await?;
    if tables.get::<_, bool>(0) {
        tx.execute(
            "UPDATE scheduler_node_penalties SET codex_grant=$2,
            codex_penalty=COALESCE(codex_penalty,jsonb_build_object('reason',reason,'cooldown_until_ms',cooldown_until_ms,
                'ladder_step',ladder_step,'updated_at',updated_at))
            WHERE node_type='codex_vm' AND node_id=$1 AND (codex_grant IS NULL OR
              (codex_grant::jsonb->>'version'=$2::text::jsonb->>'version'
               AND codex_grant::jsonb->>'account_key' IN ('','codex_vm:' || node_id)))",
            &[&id, &owner],
        )
        .await?;
    }
    if tables.get::<_, bool>(1) {
        tx.execute(
            "UPDATE scheduler_credential_health_states SET codex_grant=$2
            WHERE node_type='codex_vm' AND node_id=$1 AND (codex_grant IS NULL OR
              (codex_grant::jsonb->>'version'=$2::text::jsonb->>'version'
               AND codex_grant::jsonb->>'account_key' IN ('','codex_vm:' || node_id)))",
            &[&id, &owner],
        )
        .await?;
    }
    Ok(())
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
                grant_account IS NOT DISTINCT FROM $3::text,
                json_build_object('account_key',COALESCE(grant_account,'codex_vm:' || vm_id),'version',grant_version)::text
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
    let mut previous = held.as_ref().map(|row| row.get::<_, String>(3));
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
        if previous.is_none()
            && let Some(extra) = &extra
            && let Some(key) = extra["codex_quota_account"]
                .as_str()
                .filter(|key| key.starts_with("openai:"))
            && (Some(key) != account || !adopt_legacy)
        {
            previous = Some(
                serde_json::json!(CodexGrant {
                    account_key: key.into(),
                    version: extra["codex_grant_version"].as_u64()
                })
                .to_string(),
            );
        }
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
    // With no contradictory owner, the first observed topology takes over the
    // slot-level restriction. A real replacement retires the old grant instead.
    let owner =
        previous.unwrap_or_else(|| serde_json::json!(grant.clone().for_slot(id)).to_string());
    adopt_legacy_state(tx, id, &owner).await?;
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
