use deadpool_postgres::Transaction;
pub use scheduler_proto::CodexGrant;
use tokio_postgres::Error;

/// Serialize even an absent row. Quota, authorization errors, and penalties share
/// the fence, so a waiter with an old topology cannot resurrect a retired grant.
pub async fn claim_codex_grant(
    tx: &Transaction<'_>,
    id: &str,
    grant: &CodexGrant,
) -> Result<bool, Error> {
    tx.query_one(
        "SELECT pg_advisory_xact_lock(hashtext('codex_slot_runtime'), hashtext($1))",
        &[&id],
    )
    .await?;
    let account = scheduler_proto::codex_quota::quota_account(&grant.account_key);
    let version = grant.version.map(|v| v.to_string());
    if let Some(row) = tx
        .query_opt(
            "SELECT grant_version > $2::text::numeric, grant_version = $2::text::numeric,
                grant_account IS NOT DISTINCT FROM $3::text
         FROM codex_slot_revision WHERE vm_id=$1 AND grant_version IS NOT NULL FOR UPDATE",
            &[&id, &version, &account],
        )
        .await?
    {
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
    let removed = tx
        .query_opt(
            "DELETE FROM codex_slot_runtime WHERE vm_id=$1 RETURNING extra_json",
            &[&id],
        )
        .await?;
    let revision = removed
        .and_then(|row| row.get::<_, Option<String>>(0))
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|extra| extra["codex_row_rev"].as_i64())
        .unwrap_or(0);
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
