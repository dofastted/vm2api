use crate::error::StoreError;
use crate::models::{
    KeyRecentCursor, KeyRecentRequestRow, KeyRecentRequestsPage, KeyUsagePeriodBucket,
    KeyUsagePeriodModel, KeyUsagePeriodSpec,
};
use std::collections::{BTreeMap, HashMap};

const CLIENT_MODEL_SQL: &str =
    "COALESCE(NULLIF(model, ''), NULLIF(requested_model, ''), NULLIF(upstream_model, ''))";
const KEY_SELF_MODELS: usize = 50;
pub(super) const KEY_SELF_RECENT_MAX: usize = 100;

pub(super) struct RawKeyPeriodRow {
    model: Option<String>,
    band: usize,
    requests: i64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_creation_tokens: i64,
    cost: f64,
}

fn round_cost_8(v: f64) -> f64 {
    (v * 100_000_000.0).round() / 100_000_000.0
}

pub(super) fn fold_key_period_rows(
    sorted_periods: &[KeyUsagePeriodSpec],
    rows: &[RawKeyPeriodRow],
) -> BTreeMap<String, KeyUsagePeriodBucket> {
    let mut out = BTreeMap::new();
    for (idx, period) in sorted_periods.iter().enumerate() {
        let mut bucket = KeyUsagePeriodBucket {
            since: period.since.clone(),
            ..Default::default()
        };
        let mut by_model: HashMap<Option<String>, KeyUsagePeriodModel> = HashMap::new();
        for row in rows {
            if row.band > idx {
                continue;
            }
            bucket.requests += row.requests;
            bucket.input_tokens += row.input_tokens;
            bucket.output_tokens += row.output_tokens;
            bucket.cache_read_tokens += row.cache_read_tokens;
            bucket.cache_creation_tokens += row.cache_creation_tokens;
            bucket.total_tokens += row.input_tokens
                + row.output_tokens
                + row.cache_read_tokens
                + row.cache_creation_tokens;
            bucket.cost = round_cost_8(bucket.cost + row.cost);

            let entry = by_model
                .entry(row.model.clone())
                .or_insert_with(|| KeyUsagePeriodModel {
                    model: row.model.clone(),
                    ..Default::default()
                });
            entry.requests += row.requests;
            entry.input_tokens += row.input_tokens;
            entry.output_tokens += row.output_tokens;
            entry.cache_read_tokens += row.cache_read_tokens;
            entry.cache_creation_tokens += row.cache_creation_tokens;
            entry.total_tokens += row.input_tokens
                + row.output_tokens
                + row.cache_read_tokens
                + row.cache_creation_tokens;
            entry.cost = round_cost_8(entry.cost + row.cost);
        }
        let mut models: Vec<KeyUsagePeriodModel> = by_model.into_values().collect();
        models.sort_by(|a, b| {
            b.cost
                .total_cmp(&a.cost)
                .then_with(|| b.requests.cmp(&a.requests))
        });
        models.truncate(KEY_SELF_MODELS);
        bucket.models = models;
        out.insert(period.name.clone(), bucket);
    }
    out
}

async fn query_usage(
    pool: &deadpool_postgres::Pool,
    sql: &str,
    params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
) -> Result<Vec<tokio_postgres::Row>, StoreError> {
    let client = pool
        .get()
        .await
        .map_err(|e| StoreError::Database(format!("pg pool get failed: {e}")))?;
    let mut client = crate::db::InUse::new(client);
    let read = async {
        let tx = client.transaction().await?;
        tx.batch_execute(crate::db::LIMIT_STATEMENT_SQL).await?;
        let rows = tx.query(sql, params).await?;
        tx.commit().await?;
        Ok::<_, tokio_postgres::Error>(rows)
    };
    let rows = tokio::time::timeout(crate::db::LOCKED_QUERY_TIMEOUT, read)
        .await
        .map_err(|_| StoreError::Timeout("key usage query timed out".into()))?
        .map_err(|e| StoreError::Database(e.to_string()))?;
    drop(client.release());
    Ok(rows)
}

pub(super) async fn query_key_usage_periods_pg(
    pool: &deadpool_postgres::Pool,
    key_id: &str,
    sorted_periods: &[KeyUsagePeriodSpec],
) -> Result<Vec<RawKeyPeriodRow>, StoreError> {
    let mut params_str: Vec<String> = Vec::with_capacity(sorted_periods.len() + 2);
    let mut bands = String::new();
    for (i, p) in sorted_periods.iter().enumerate() {
        params_str.push(p.since.clone());
        if i > 0 {
            bands.push(' ');
        }
        bands.push_str(&format!(
            "WHEN created_at >= ${}::text THEN {i}",
            params_str.len()
        ));
    }
    params_str.push(key_id.to_owned());
    let key_idx = params_str.len();
    params_str.push(
        sorted_periods
            .last()
            .map(|p| p.since.clone())
            .unwrap_or_default(),
    );
    let earliest_idx = params_str.len();

    let sql = format!(
        "SELECT {CLIENT_MODEL_SQL} AS model,
                (CASE {bands} END)::bigint AS band,
                COUNT(*)::bigint AS requests,
                COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                COALESCE(SUM(actual_cost), 0.0)::double precision AS cost
         FROM usage_logs
         WHERE api_key_id = ${key_idx}::text AND created_at >= ${earliest_idx}::text
         GROUP BY 1, 2"
    );
    let param_refs: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params_str
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    let rows = query_usage(pool, &sql, &param_refs).await?;
    Ok(rows
        .into_iter()
        .map(|r| RawKeyPeriodRow {
            model: r.get(0),
            band: r.get::<_, Option<i64>>(1).unwrap_or(i64::MAX).max(0) as usize,
            requests: r.get(2),
            input_tokens: r.get(3),
            output_tokens: r.get(4),
            cache_read_tokens: r.get(5),
            cache_creation_tokens: r.get(6),
            cost: r.get(7),
        })
        .collect())
}

pub(super) async fn query_key_recent_requests_pg(
    pool: &deadpool_postgres::Pool,
    key_id: &str,
    limit: usize,
    before: Option<&KeyRecentCursor>,
) -> Result<KeyRecentRequestsPage, StoreError> {
    let mut str_params = vec![key_id.to_owned()];
    let mut where_parts = vec!["api_key_id = $1::text".to_owned()];
    if let Some(cur) = before {
        if let Some(id) = cur.id.as_ref().filter(|s| !s.is_empty()) {
            str_params.push(cur.created_at.clone());
            let ts_idx = str_params.len();
            str_params.push(id.clone());
            let id_idx = str_params.len();
            where_parts.push(format!("created_at <= ${ts_idx}::text"));
            where_parts.push(format!(
                "(created_at < ${ts_idx}::text OR (created_at = ${ts_idx}::text AND id < ${id_idx}::text))"
            ));
        } else {
            str_params.push(cur.created_at.clone());
            let ts_idx = str_params.len();
            where_parts.push(format!("created_at < ${ts_idx}::text"));
        }
    }
    let limit_i64 = (limit + 1) as i64;
    let limit_idx = str_params.len() + 1;
    let sql = format!(
        "SELECT id, request_id, created_at, {CLIENT_MODEL_SQL} AS model,
                status::bigint, error_code,
                COALESCE(input_tokens, 0)::bigint, COALESCE(output_tokens, 0)::bigint,
                COALESCE(cache_read_tokens, 0)::bigint, COALESCE(cache_creation_tokens, 0)::bigint,
                actual_cost::double precision, duration_ms::bigint
         FROM usage_logs
         WHERE {}
         ORDER BY created_at DESC, id DESC
         LIMIT ${limit_idx}::bigint",
        where_parts.join(" AND ")
    );
    let mut params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = str_params
        .iter()
        .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
        .collect();
    params.push(&limit_i64);

    let rows = query_usage(pool, &sql, &params).await?;
    let mut all: Vec<KeyRecentRequestRow> = rows
        .into_iter()
        .map(|r| KeyRecentRequestRow {
            id: r.get(0),
            request_id: r.get(1),
            created_at: r.get(2),
            model: r.get(3),
            status: r.get(4),
            error_code: r.get(5),
            input_tokens: r.get(6),
            output_tokens: r.get(7),
            cache_read_tokens: r.get(8),
            cache_creation_tokens: r.get(9),
            actual_cost: r.get(10),
            duration_ms: r.get(11),
        })
        .collect();
    let has_more = all.len() > limit;
    all.truncate(limit);
    let next = if has_more {
        all.last().map(|last| KeyRecentCursor {
            created_at: last.created_at.clone(),
            id: Some(last.id.clone()),
        })
    } else {
        None
    };
    Ok(KeyRecentRequestsPage {
        items: all,
        has_more,
        next,
    })
}
