//! `GET /api/panel/database/metrics` (panel-routes.mjs:3392-3407) → `snapshotDatabaseMetricsAsync`
//! (db/database-metrics.mjs:119-334): PostgreSQL system views, migrations, the dashboard watermark,
//! table sizes, pool counters and cache metrics; SWR 10 s fresh / 25 s hard.
//!
//! Differences (DIFFERENCES.md P4-08): the Codex-only fields (`codex_runtime`,
//! `codex_kernel_supervisor`, `codex_kernel_shared`) are dropped; there is no Redis, so the cache
//! block reports the in-process tier only; `pg_pool.async` / `.sync` become the heavy / hot pools
//! (vm2d has four role pools instead of Node's async + sync-worker pools).

use super::RequestMeta;
use crate::pgrow::rows_json;
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::swr::{Loader, send_cached_json};
use crate::usage::{UsageDeps, unavailable};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use futures_util::FutureExt;
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Instant;
use vm2_store::jscompat_local::{
    iso_from_ms, number_value, parse_date_ms, to_js_string, to_number,
};
use vm2_store::pool::PoolRole;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(Method::Get, "/api/panel/database/metrics", get(metrics))]
}

fn num_or_null(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(Value::String(s)) if s.is_empty() => Value::Null,
        Some(v) => {
            let n = to_number(v);
            if n.is_finite() {
                number_value(n)
            } else {
                Value::Null
            }
        }
    }
}

fn str_or_null(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => Value::Null,
        Some(v) => Value::String(to_js_string(v)),
    }
}

async fn query(d: &UsageDeps, sql: &str) -> Option<Vec<Value>> {
    let c = d.store.db().heavy().await.ok()?;
    c.query(sql, &[]).await.ok().map(|r| rows_json(&r))
}

fn pool_stats(d: &UsageDeps, _role: PoolRole) -> Value {
    let s = d.store.db().stats();
    json!({ "total": s.total, "idle": s.idle, "waiting": s.waiting, "active": s.active, "max": s.max })
}

/// `snapshotDatabaseMetricsAsync(...)` compute step.
pub async fn snapshot(d: &UsageDeps) -> Value {
    let started = Instant::now();
    let health = d.store.db().probe().await;
    let latency = health
        .ok
        .then(|| (started.elapsed().as_secs_f64() * 1e6).round() / 1e3);
    let (mut sys, mut meta, mut sizes, mut retention_settings, mut retention_tables) =
        (None, None, None, None, None);
    if health.ok {
        let (a, b, c, r_settings, r_tables) = tokio::join!(
            query(
                d,
                "SELECT
               current_setting('server_version') AS server_version,
               current_database() AS db_name,
               pg_database_size(current_database())::bigint AS db_size_bytes,
               current_setting('max_connections')::int AS max_connections,
               st.blks_hit,
               st.blks_read,
               st.deadlocks,
               act.total AS conn_total,
               act.active AS conn_active,
               act.idle AS conn_idle
             FROM pg_stat_database st
             CROSS JOIN (
               SELECT
                 COUNT(*)::int AS total,
                 COUNT(*) FILTER (WHERE state = 'active')::int AS active,
                 COUNT(*) FILTER (WHERE state = 'idle')::int AS idle
               FROM pg_stat_activity
               WHERE datname = current_database()
             ) act
             WHERE st.datname = current_database()"
            ),
            query(
                d,
                "SELECT
               (SELECT COUNT(*)::int FROM schema_migrations) AS migration_count,
               lm.version AS latest_migration,
               lm.applied_at AS latest_migration_at,
               wm.last_aggregated_at,
               wm.last_aggregated_id,
               wm.updated_at AS watermark_updated_at
             FROM (SELECT 1) AS _one
             LEFT JOIN (
               SELECT version, applied_at
               FROM schema_migrations
               ORDER BY applied_at DESC, version DESC
               LIMIT 1
             ) lm ON TRUE
             LEFT JOIN (
               SELECT last_aggregated_at, last_aggregated_id, updated_at
               FROM usage_dashboard_aggregation_watermark
               WHERE id = 1
             ) wm ON TRUE"
            ),
            query(
                d,
                "SELECT table_name, total_bytes, table_bytes, index_bytes, est_rows FROM vm2api_table_sizes() LIMIT 12"
            ),
            query(
                d,
                "SELECT key, value, updated_at FROM settings WHERE key IN ('usage_logs_pruned_through', 'usage_logs_compacted_through', 'retention_last_run_summary')"
            ),
            query(
                d,
                "SELECT table_name, total_bytes, table_bytes, index_bytes, est_rows
                 FROM vm2api_table_sizes()
                 WHERE table_name IN (
                   'usage_logs', 'usage_logs_archive', 'usage_logs_archive_scopes',
                   'request_attempts', 'request_log_debug', 'credential_lifecycles',
                   'billing_applied_ops', 'account_lifetime_usage_archive'
                 )
                 ORDER BY total_bytes DESC"
            ),
        );
        sys = a.and_then(|r| r.into_iter().next());
        meta = b.and_then(|r| r.into_iter().next());
        sizes = c;
        retention_settings = r_settings;
        retention_tables = r_tables;
    }
    let g = |row: &Option<Value>, k: &str| row.as_ref().and_then(|r| r.get(k)).cloned();
    let db_size = num_or_null(g(&sys, "db_size_bytes").as_ref());
    let hit = num_or_null(g(&sys, "blks_hit").as_ref())
        .as_f64()
        .unwrap_or(0.0);
    let read = num_or_null(g(&sys, "blks_read").as_ref())
        .as_f64()
        .unwrap_or(0.0);
    let ratio = if sys.is_some() && hit + read > 0.0 {
        number_value(
            vm2_store::jscompat_local::math_round(hit / (hit + read) * 10_000.0) / 10_000.0,
        )
    } else {
        Value::Null
    };
    let watermark = meta.as_ref().and_then(|m| {
        let (a, i, u) = (m.get("last_aggregated_at"), m.get("last_aggregated_id"), m.get("watermark_updated_at"));
        if [a, i, u].iter().all(|v| v.is_none_or(Value::is_null)) {
            return None;
        }
        let s = |v: Option<&Value>| match v {
            Some(x) if vm2_store::jscompat_local::truthy(x) => Value::String(to_js_string(x)),
            _ => Value::Null,
        };
        let updated = match u {
            Some(x) if vm2_store::jscompat_local::truthy(x) => parse_date_ms(&to_js_string(x)).map(|ms| Value::String(iso_from_ms(ms))).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        Some(json!({ "last_aggregated_at": s(a), "last_aggregated_id": s(i), "updated_at": updated }))
    });
    let top: Value = match &sizes {
        Some(rows) => Value::Array(
            rows.iter()
                .map(|r| {
                    json!({
                        "table_name": to_js_string(r.get("table_name").unwrap_or(&Value::Null)),
                        "total_bytes": num_or_null(r.get("total_bytes")),
                        "table_bytes": num_or_null(r.get("table_bytes")),
                        "index_bytes": num_or_null(r.get("index_bytes")),
                        "est_rows": num_or_null(r.get("est_rows")),
                    })
                })
                .collect(),
        ),
        None => Value::Null,
    };
    let page_count = db_size
        .as_f64()
        .map(|b| number_value((b / 8192.0).ceil()))
        .unwrap_or(Value::Null);
    let cache_metrics = d.cache.metrics_async().await;
    let parse_setting = |rows: &Option<Vec<Value>>, key: &str| -> Value {
        let Some(raw) = rows.as_ref().and_then(|list| {
            list.iter()
                .find(|r| r.get("key").and_then(Value::as_str) == Some(key))
                .and_then(|r| r.get("value"))
                .and_then(Value::as_str)
        }) else {
            return Value::Null;
        };
        serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_owned()))
    };
    let retention_tier_tables: Value = match &retention_tables {
        Some(rows) => Value::Array(
            rows.iter()
                .map(|r| {
                    json!({
                        "table_name": to_js_string(r.get("table_name").unwrap_or(&Value::Null)),
                        "total_bytes": num_or_null(r.get("total_bytes")),
                        "table_bytes": num_or_null(r.get("table_bytes")),
                        "index_bytes": num_or_null(r.get("index_bytes")),
                        "est_rows": num_or_null(r.get("est_rows")),
                    })
                })
                .collect(),
        ),
        None => Value::Null,
    };
    let retention_info = json!({
        "pruned_through": parse_setting(&retention_settings, "usage_logs_pruned_through"),
        "compacted_through": parse_setting(&retention_settings, "usage_logs_compacted_through"),
        "last_run": parse_setting(&retention_settings, "retention_last_run_summary"),
        "tables": retention_tier_tables,
    });
    let mut out = json!({
        "sampled_at": iso_from_ms(d.store.now_ms()),
        "database": {
            "ok": health.ok,
            "engine": "postgres",
            "probe_latency_ms": latency,
            "journal_mode": "wal",
            "synchronous": 2,
            "foreign_keys": true,
            "busy_timeout_ms": null,
            "file_size_bytes": db_size,
            "wal_size_bytes": null,
            "shm_size_bytes": null,
            "page_size_bytes": 8192,
            "page_count": page_count,
            "freelist_pages": null,
            "used_pages": null,
            "used_bytes": db_size,
            "free_ratio": null,
            "migration_count": num_or_null(g(&meta, "migration_count").as_ref()),
            "latest_migration": str_or_null(g(&meta, "latest_migration").as_ref()),
            "latest_migration_at": str_or_null(g(&meta, "latest_migration_at").as_ref()),
            "pg_version": str_or_null(g(&sys, "server_version").as_ref()),
            "pg_database": str_or_null(g(&sys, "db_name").as_ref()),
            "pg_cache_hit_ratio": ratio,
            "pg_connections_total": num_or_null(g(&sys, "conn_total").as_ref()),
            "pg_connections_active": num_or_null(g(&sys, "conn_active").as_ref()),
            "pg_connections_idle": num_or_null(g(&sys, "conn_idle").as_ref()),
            "pg_max_connections": num_or_null(g(&sys, "max_connections").as_ref()),
            "pg_deadlocks": num_or_null(g(&sys, "deadlocks").as_ref()),
            "pg_top_tables": top,
            "pg_dashboard_watermark": watermark,
            "pg_pool": { "async": pool_stats(d, PoolRole::Heavy), "sync": pool_stats(d, PoolRole::Hot) },
        },
        "retention": retention_info,
        "usage_cache": d.usage_cache_stats.read().as_ref().map(|f| f()).unwrap_or(Value::Null),
        "cache": cache_metrics,
        "usage_logs_stream": d.log_stream.metrics_snapshot(),
    });
    if let Some(bundle) = d.codex_metrics.read().as_ref().map(|f| f()) {
        if let (Some(dst), Some(src)) = (out.as_object_mut(), bundle.as_object()) {
            for key in [
                "codex_runtime",
                "codex_kernel_supervisor",
                "codex_kernel_shared",
            ] {
                if let Some(val) = src.get(key) {
                    dst.insert(key.to_owned(), val.clone());
                }
            }
        }
    }
    out
}

async fn metrics(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = state.usage.clone() else {
        return unavailable();
    };
    let bypass = crate::usage::Query::from_meta(&meta).flag("refresh");
    let d2 = d.clone();
    let load: Loader = Arc::new(move || {
        let d = d2.clone();
        async move { Ok(snapshot(&d).await) }.boxed()
    });
    let key = json!({ "ep": "database-metrics", "engine": "postgres", "scope": "pg" });
    match d
        .cache
        .swr("metrics", &key, load, 10_000, 25_000, bypass)
        .await
    {
        Ok(e) => send_cached_json(
            &meta,
            StatusCode::OK,
            &json!({ "ok": true, "data": *e.value }),
            Some(&e.etag),
            Some(e.cache_status),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "database metrics failed");
            crate::response::internal_error()
        }
    }
}
