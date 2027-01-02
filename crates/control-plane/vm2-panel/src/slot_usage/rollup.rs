use super::*;

const ROLLUP_HOUR_MS: i64 = 3_600_000;

fn floor_hour_ms(ms: i64) -> i64 {
    ms.div_euclid(ROLLUP_HOUR_MS) * ROLLUP_HOUR_MS
}

fn ceil_hour_ms(ms: i64) -> i64 {
    let f = floor_hour_ms(ms);
    if f == ms { ms } else { f + ROLLUP_HOUR_MS }
}

/// Partitions `[since_ms, until_ms]` across pruned rollups and raw logs without overcounting sub-hour edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RollupPartition {
    rollup_range: Option<(i64, i64)>,
    raw_start_ms: Option<i64>,
    coverage_complete: bool,
}

fn plan_rollup_partition(since_ms: i64, until_ms: i64, pruned_ms: i64) -> RollupPartition {
    let window_end_excl = until_ms.saturating_add(1);
    if pruned_ms <= since_ms {
        return RollupPartition {
            rollup_range: None,
            raw_start_ms: Some(since_ms),
            coverage_complete: true,
        };
    }
    let pruned_window_end = pruned_ms.min(window_end_excl);
    let rollup_start = ceil_hour_ms(since_ms);
    let rollup_end = floor_hour_ms(pruned_window_end);
    let rollup_range = (rollup_start < rollup_end).then_some((rollup_start, rollup_end));
    let raw_start = match rollup_range {
        Some((_, re)) => re,
        None => since_ms,
    };
    let raw_start_ms = (raw_start <= until_ms && pruned_ms < window_end_excl).then_some(raw_start);
    let coverage_complete = rollup_start == since_ms && rollup_end >= pruned_window_end;
    RollupPartition {
        rollup_range,
        raw_start_ms,
        coverage_complete,
    }
}

async fn hourly_rollup_between(
    store: &Store,
    since_iso: &str,
    until_iso: &str,
    vm_id: Option<&str>,
    account_id: Option<&str>,
) -> Option<Value> {
    let mut parts: Vec<String> = vec![
        "bucket_start >= ($1::text)::timestamptz".to_owned(),
        "bucket_start < ($2::text)::timestamptz".to_owned(),
    ];
    let mut params: Vec<String> = vec![since_iso.to_owned(), until_iso.to_owned()];
    if let Some(v) = vm_id.filter(|v| !v.is_empty()) {
        params.push(v.to_owned());
        parts.push(format!("vm_id = ${}", params.len()));
    }
    if let Some(a) = account_id.filter(|v| !v.is_empty()) {
        params.push(a.to_owned());
        parts.push(format!("account_id = ${}", params.len()));
    }
    let sql = format!(
        "SELECT
            COALESCE(SUM(total_requests), 0) AS requests,
            COALESCE(SUM(sla_success), 0) AS success,
            COALESCE(SUM(sla_errors), 0) AS errors,
            COALESCE(SUM(input_tokens), 0) AS input_tokens,
            COALESCE(SUM(output_tokens), 0) AS output_tokens,
            COALESCE(SUM(cache_read_tokens), 0) AS cache_read_tokens,
            COALESCE(SUM(cache_creation_tokens), 0) AS cache_creation_tokens,
            COALESCE(SUM(prompt_tokens), 0) AS prompt_tokens,
            COALESCE(SUM(input_cost), 0) AS input_cost,
            COALESCE(SUM(output_cost), 0) AS output_cost,
            COALESCE(SUM(cache_read_cost), 0) AS cache_read_cost,
            COALESCE(SUM(cache_creation_cost), 0) AS cache_creation_cost,
            COALESCE(SUM(total_cost), 0) AS total_cost,
            COALESCE(SUM(unpriced), 0) AS unpriced
         FROM usage_dashboard_hourly_accounts
         WHERE {}",
        parts.join(" AND ")
    );
    let rows = query(store, &sql, &params).await.ok()?;
    let row = rows.into_iter().next()?;
    if to_number(row.get("requests").unwrap_or(&Value::Null)) <= 0.0
        && to_number(row.get("total_cost").unwrap_or(&Value::Null)) <= 0.0
    {
        return None;
    }
    Some(row)
}

fn sum_cost_rows(a: &Value, b: &Value) -> Value {
    let mut out = Map::new();
    for k in [
        "requests",
        "success",
        "errors",
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
        "prompt_tokens",
        "input_cost",
        "output_cost",
        "cache_read_cost",
        "cache_creation_cost",
        "total_cost",
        "unpriced",
    ] {
        let av = a
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        let bv = b
            .get(k)
            .map(to_number)
            .filter(|v| v.is_finite())
            .unwrap_or(0.0);
        out.insert(k.into(), number_value(av + bv));
    }
    let hit = crate::p10::dashboard::cache_hit_stats(&Value::Object(out.clone()));
    for (k, v) in hit {
        out.insert(k, v);
    }
    Value::Object(out)
}

pub(super) async fn cost_between_with_rollups(
    store: &Store,
    since: Option<&Value>,
    until: Option<&Value>,
    vm_id: Option<&str>,
    account_id: Option<&str>,
    owner_since_ms: Option<i64>,
    pruned_through: Option<&str>,
) -> Result<(Value, bool), ReadFailed> {
    let pruned_ms = pruned_through
        .filter(|s| !s.is_empty())
        .and_then(vm2_core::jscompat_local::time::date_parse)
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);
    let since_ms = since
        .and_then(iso_of)
        .and_then(|s| vm2_core::jscompat_local::time::date_parse(&s))
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);
    let until_ms = until
        .and_then(iso_of)
        .and_then(|s| vm2_core::jscompat_local::time::date_parse(&s))
        .filter(|f| f.is_finite())
        .map(|f| f.trunc() as i64);

    // Only bypass rollups when `owner_since_ms` is within 1h of `since_ms` (max request duration)
    // so an earlier tenant's in-flight request cannot leak into sealed hourly buckets.
    let owner_blocks_rollups = match (owner_since_ms, since_ms) {
        (Some(oms), Some(sms)) => oms > sms.saturating_sub(ROLLUP_HOUR_MS),
        (Some(_), None) => true,
        (None, _) => false,
    };
    if owner_blocks_rollups {
        let row = cost_between(store, since, until, vm_id, account_id, owner_since_ms).await?;
        let eff_start = since_ms.into_iter().chain(owner_since_ms).max();
        let cov_ok = match (pruned_ms, eff_start) {
            (Some(p), Some(s)) => p <= s,
            _ => true,
        };
        return Ok((row, cov_ok));
    }

    let (Some(pruned_ms), Some(since_ms), Some(until_ms)) = (pruned_ms, since_ms, until_ms) else {
        let row = cost_between(store, since, until, vm_id, account_id, owner_since_ms).await?;
        return Ok((row, true));
    };

    let plan = plan_rollup_partition(since_ms, until_ms, pruned_ms);
    let pre = match plan.rollup_range {
        Some((rs, re)) => {
            hourly_rollup_between(store, &iso_from_ms(rs), &iso_from_ms(re), vm_id, account_id)
                .await
        }
        None => None,
    };
    let post = match plan.raw_start_ms {
        Some(raw_start) => {
            cost_between(
                store,
                Some(&Value::String(iso_from_ms(raw_start))),
                until,
                vm_id,
                account_id,
                owner_since_ms,
            )
            .await?
        }
        None => json!({}),
    };
    let row = match pre {
        Some(pre_row) => sum_cost_rows(&pre_row, &post),
        None => post,
    };
    Ok((row, plan.coverage_complete))
}

#[cfg(test)]
mod tests;
