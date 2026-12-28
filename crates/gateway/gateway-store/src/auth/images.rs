//! Image holds are shared across gateways. Never keep a connection during inference.
//! Callers limit these calls by dropping them, which closes the connection.
use super::{WINDOW_1D_MS, WINDOW_5H_MS, WINDOW_7D_MS, active_window_usage, ms_to_iso, pg};
use crate::db::InUse;
use crate::{ApiKeyAuthRecord, KeyMode, PgPool, UsageLogRow};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum ImageHoldError {
    #[error("image_billing_unavailable")]
    Unavailable,
    #[error("image_key_policy_changed")]
    Changed,
    #[error("api_key_quota_exhausted")]
    Requests,
    #[error("quota_exhausted")]
    Budget,
    #[error("rate_limit_exceeded")]
    Window,
    #[error("image_billing_conflict")]
    Conflict,
    #[error("image_billing_unavailable")]
    Database(#[from] tokio_postgres::Error),
    #[error("image_billing_unavailable")]
    Pool(#[from] deadpool_postgres::PoolError),
}

use ImageHoldError::{Changed, Conflict, Unavailable};

fn scaled(amount: f64) -> Result<i64, ImageHoldError> {
    let n = (amount * 1e8).round();
    if !(0.0..=9_007_199_254_740_992.0).contains(&n) {
        return Err(Unavailable);
    }
    Ok(n as i64)
}

async fn lock_key(
    tx: &deadpool_postgres::Transaction<'_>,
    key_id: &str,
) -> Result<u64, ImageHoldError> {
    tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL lock_timeout='3s'")
        .await?;
    tx.query_opt("SELECT 1 FROM api_keys WHERE id=$1 AND deleted_at IS NULL AND key_mode='image_only' FOR UPDATE", &[&key_id]).await?.ok_or(Changed)?;
    Ok(tx
        .query_one(
            "SELECT (extract(epoch from clock_timestamp())*1000)::bigint",
            &[],
        )
        .await?
        .get::<_, i64>(0) as u64)
}

/// None for `maximum` means actual pricing without a hard upper bound. A returned
/// None means no dollar limits apply. All other values are in 10^-8 USD.
pub async fn reserve_image(
    pool: &PgPool,
    key: &ApiKeyAuthRecord,
    id: &str,
    quote: &Value,
    maximum: Option<i64>,
    ttl_ms: i64,
) -> Result<Option<i64>, ImageHoldError> {
    let client = pool.get().await?;
    reserve_image_with(client, key, id, quote, maximum, ttl_ms).await
}

/// [`reserve_image`] for a caller which has waited for the connection itself.
pub async fn reserve_image_with(
    client: deadpool_postgres::Client,
    key: &ApiKeyAuthRecord,
    id: &str,
    quote: &Value,
    maximum: Option<i64>,
    ttl_ms: i64,
) -> Result<Option<i64>, ImageHoldError> {
    let mut client = InUse::new(client);
    let reserved = reserve(&mut client, key, id, quote, maximum, ttl_ms).await;
    drop(client.release());
    reserved
}

async fn reserve(
    client: &mut deadpool_postgres::Client,
    key: &ApiKeyAuthRecord,
    id: &str,
    quote: &Value,
    maximum: Option<i64>,
    ttl_ms: i64,
) -> Result<Option<i64>, ImageHoldError> {
    let tx = client.transaction().await?;
    let now = lock_key(&tx, &key.id).await?;
    let fresh = pg::load_api_key_pg_with_client(&tx, &key.id, true)
        .await
        .map_err(|_| Unavailable)?
        .ok_or(Changed)?;
    if fresh.status == "quota_exhausted" {
        return Err(
            if fresh.quota_requests > 0 && fresh.quota_requests_used >= fresh.quota_requests {
                ImageHoldError::Requests
            } else {
                ImageHoldError::Budget
            },
        );
    }
    if fresh.status != "active"
        || fresh.is_expired(now)
        || fresh.key_mode != KeyMode::ImageOnly
        || key.key_hash != fresh.key_hash
        || key.owner_id != fresh.owner_id
        || key.allowed_pool_ids != fresh.allowed_pool_ids
        || key.allowed_models != fresh.allowed_models
        || key.image_billing != fresh.image_billing
        || key.rate_multiplier != fresh.rate_multiplier
        || [
            "default_pool_id",
            "owner_id",
            "group_type",
            "permission_tier",
            "category",
            "jev_profile",
        ]
        .iter()
        .any(|field| key.policy_str(field) != fresh.policy_str(field))
        || !fresh
            .allowed_models
            .iter()
            .any(|m| quote["model"] == m.as_str())
    {
        return Err(Changed);
    }
    let row = tx
        .query_one(
            "SELECT count(*), (COALESCE(sum(reserved_usd),0)*100000000)::bigint
           FROM image_billing_holds WHERE api_key_id=$1",
            &[&key.id.as_str()],
        )
        .await?;
    let count: i64 = row.get(0);
    let held: i64 = row.get(1);
    if fresh.quota_requests > 0
        && fresh.quota_requests_used.saturating_add(count) >= fresh.quota_requests
    {
        return Err(ImageHoldError::Requests);
    }
    let mut available = None;
    let mut check = |limit: Option<f64>, used: f64, error| -> Result<(), ImageHoldError> {
        if let Some(limit) = limit {
            let left = scaled(limit)?
                .saturating_sub(scaled(used)?)
                .saturating_sub(held);
            if left <= 0 || maximum.is_some_and(|v| v > left) {
                return Err(error);
            }
            available = Some(left.min(available.unwrap_or(left)));
        }
        Ok(())
    };
    check(fresh.quota_limit, fresh.quota_used, ImageHoldError::Budget)?;
    for (win, span) in [
        (&fresh.window_5h, WINDOW_5H_MS),
        (&fresh.window_1d, WINDOW_1D_MS),
        (&fresh.window_7d, WINDOW_7D_MS),
    ] {
        check(
            win.limit,
            active_window_usage(win, span, now).1,
            ImageHoldError::Window,
        )?;
    }
    let reserved = maximum.or(available);
    tx.execute("INSERT INTO image_billing_holds(request_id,api_key_id,reserved_usd,deadline_at,quote)
                VALUES($1,$2,$3::bigint/100000000::numeric,clock_timestamp()+$4::bigint*interval '1 millisecond',$5)",
        &[&id, &key.id.as_str(), &reserved.unwrap_or(0), &ttl_ms, quote]).await?;
    tx.commit().await?;
    Ok(reserved)
}

/// Freeze the terminal evidence separately so a crash before the debit can be replayed.
/// Evidence counts for as long as the hold exists, even past its deadline. Once it is
/// recorded, recovery need not wait for the rest of a long deadline.
pub async fn settle_image(pool: &PgPool, row: &UsageLogRow) -> Result<bool, ImageHoldError> {
    let key = row.api_key_id.as_deref().ok_or(Conflict)?;
    let evidence = serde_json::to_value(row).map_err(|_| Conflict)?;
    let client = InUse::new(pool.get().await?);
    let recorded = client
        .execute(
            "UPDATE image_billing_holds SET evidence=$3,
            deadline_at=LEAST(deadline_at,clock_timestamp()+interval '30 seconds')
          WHERE request_id=$1 AND api_key_id=$2 AND evidence IS NULL",
            &[&row.request_id, &key, &evidence],
        )
        .await;
    drop(client.release());
    recorded?;
    finish(pool, key, &row.request_id, Some(&evidence)).await
}

async fn finish(
    pool: &PgPool,
    key: &str,
    id: &str,
    expected: Option<&Value>,
) -> Result<bool, ImageHoldError> {
    let mut client = InUse::new(pool.get().await?);
    let finished = finish_with(&mut client, key, id, expected).await;
    drop(client.release());
    finished
}

async fn finish_with(
    client: &mut deadpool_postgres::Client,
    key: &str,
    id: &str,
    expected: Option<&Value>,
) -> Result<bool, ImageHoldError> {
    let tx = client.transaction().await?;
    let now = lock_key(&tx, key).await?;
    let hold = tx.query_opt("SELECT evidence,(reserved_usd*100000000)::bigint,deadline_at<=clock_timestamp(),quote
                               FROM image_billing_holds WHERE request_id=$1 AND api_key_id=$2 FOR UPDATE", &[&id,&key]).await?;
    let Some(hold) = hold else {
        if let Some(e) = expected {
            let prior=tx.query_opt("SELECT 1 FROM usage_logs WHERE request_id=$1 AND api_key_id=$2 AND image_billing_snapshot=$3",
                &[&id,&key,&e["image_billing_snapshot"]]).await?;
            if prior.is_none() {
                return Err(Conflict);
            }
        }
        return Ok(false);
    };
    if expected.is_none() && !hold.get::<_, bool>(2) {
        return Ok(false);
    }
    if let Some(value) = hold.get::<_, Option<Value>>(0) {
        if expected.is_some_and(|e| e != &value) {
            return Err(Conflict);
        }
        let row: UsageLogRow = serde_json::from_value(value).map_err(|_| Conflict)?;
        let snapshot = row.image_billing_snapshot.as_ref().ok_or(Conflict)?;
        let quote: Value = hold.get(3);
        let reserved: i64 = hold.get(1);
        let cost = row.actual_cost.unwrap_or(0.0);
        let requests = snapshot["charged_requests"]
            .as_i64()
            .filter(|r| (0..=1).contains(r))
            .ok_or(Conflict)?;
        if row.request_id != id
            || row.api_key_id.as_deref() != Some(key)
            || snapshot["mode"] != quote["mode"]
            || snapshot["model"] != quote["model"]
            || (scaled(cost)? > reserved && (reserved > 0 || quote["mode"] != "actual"))
        {
            return Err(Conflict);
        }
        if requests > 0 || cost > 0.0 {
            let now = ms_to_iso(now);
            let changed = tx
                .execute(
                    pg::APPLY_BILLING_OPS_PG_SQL,
                    &[
                        &now,
                        &vec![format!("img:{id}")],
                        &vec![key],
                        &vec![requests],
                        &vec![requests],
                        &vec![row.input_tokens],
                        &vec![row.output_tokens],
                        &vec![row.cache_read_tokens],
                        &vec![0_i64],
                        &vec![cost],
                        &vec![&now],
                    ],
                )
                .await?;
            if changed != 1 {
                return Err(Conflict);
            }
        }
        if crate::log_sink::exec_usage_unnest_pg(&tx, &[row]).await? != 1 {
            return Err(Conflict);
        }
    } else if expected.is_some() {
        return Err(Conflict);
    } else {
        tracing::warn!(
            request_id = id,
            "expired image hold without terminal evidence, releasing uncharged"
        );
    }
    if tx
        .execute(
            "DELETE FROM image_billing_holds WHERE request_id=$1 AND api_key_id=$2",
            &[&id, &key],
        )
        .await?
        != 1
    {
        return Err(Conflict);
    }
    tx.commit().await?;
    Ok(true)
}

pub async fn recover_image_holds(pool: &PgPool) -> Result<usize, ImageHoldError> {
    let client = InUse::new(pool.get().await?);
    let rows = client.query("SELECT api_key_id,request_id FROM image_billing_holds WHERE deadline_at<=clock_timestamp() ORDER BY deadline_at LIMIT 32", &[]).await;
    drop(client.release());
    let mut recovered = 0;
    for row in rows? {
        match finish(pool, row.get(0), row.get(1), None).await {
            Ok(done) => recovered += usize::from(done),
            Err(e) => {
                tracing::warn!(error=%e, request_id=row.get::<_, &str>(1), "image recovery failed")
            }
        }
    }
    Ok(recovered)
}
