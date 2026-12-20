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
    // This is the first writer for this generation. A later replacement notification
    // for the same generation must preserve any row already committed by this writer.
    let mut revision = 0_i64;
    let mut previous = held.as_ref().map(|row| row.get::<_, String>(3));
    if let Some(runtime) = tx
        .query_opt(
            "SELECT extra_json,chatgpt_account_id,used_5h_pct,used_7d_pct,reset_5h_at,reset_7d_at,
                    usage_updated_at,updated_at FROM codex_slot_runtime WHERE vm_id=$1 FOR UPDATE",
            &[&id],
        )
        .await?
    {
        let extra = runtime
            .get::<_, Option<String>>(0)
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        // 013 may have only the dedicated column. Contradictory metadata
        // fences unassigned P/H, but cannot disown a marked quota window.
        let column = runtime
            .get::<_, Option<&str>>(1)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(|id| {
                use sha2::{Digest, Sha256};
                format!("openai:{:x}", Sha256::digest(id.as_bytes()))
            });
        let marker = extra
            .as_ref()
            .and_then(|e| e["codex_quota_account"].as_str())
            .filter(|key| key.starts_with("openai:"));
        if previous.is_none()
            && let Some(key) = [column.as_deref(), marker]
                .into_iter()
                .flatten()
                .find(|key| Some(*key) != account || !adopt_legacy)
        {
            previous = Some(
                serde_json::json!(CodexGrant {
                    account_key: key.into(),
                    version: extra
                        .as_ref()
                        .and_then(|e| e["codex_grant_version"].as_u64())
                })
                .to_string(),
            );
        }
        let Some(version) = &version else {
            if let Some(owner) = previous {
                adopt_legacy_state(tx, id, &owner).await?;
            }
            return Ok(true);
        };
        if adopt_legacy
            && held.is_none()
            && let Some(legacy) = extra.as_ref()
            && scheduler_proto::codex_quota::legacy_quota_owned(legacy, column.as_deref(), account)
        {
            let windows = vm2_schedcfg::codex::materialize_runtime_windows(
                legacy.clone(),
                [runtime.get(2), runtime.get(3)],
                [runtime.get(4), runtime.get(5)],
                runtime.get(6),
                runtime.get(7),
            );
            tx.execute(
                "UPDATE codex_slot_runtime SET extra_json=($4::text::jsonb || jsonb_build_object(
                'codex_grant_version',$2::text::numeric,'codex_quota_account',$3::text))::text WHERE vm_id=$1",
                &[&id, &version, &account, &windows.to_string()],
            )
            .await?;
        } else {
            revision = extra.and_then(|e| e["codex_row_rev"].as_i64()).unwrap_or(0);
            tx.execute("DELETE FROM codex_slot_runtime WHERE vm_id=$1", &[&id])
                .await?;
        }
    }
    let Some(version) = version else {
        return Ok(true);
    };
    // With no contradictory owner, the first observed topology takes over the
    // slot-level restriction. A real replacement retires the old grant instead.
    let owner = previous.unwrap_or_else(|| {
        if !adopt_legacy && !grant.account_key.is_empty() {
            // Both credential and package replacements carry a slot key even
            // before account discovery. Only legacy unscoped DTOs lack a key.
            return serde_json::json!({"account_key": format!("codex_vm:{id}"), "version": null})
                .to_string();
        }
        serde_json::json!(grant.clone().for_slot(id)).to_string()
    });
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
