//! `POST /api/panel/pricing/reprice` (panel-routes.mjs:11008-11027): rewrite the official cost
//! columns of every `usage_logs` row in `[since, until]` with today's prices, then rewind the
//! dashboard watermark and re-aggregate.
//!
//! Ports usage-logs-repo.mjs `_usageForPrice` / `_imageForPrice` / `_computeRepriceBatch` /
//! `_applyPgRepriceUpdatesAsync` (write_actual_cost = false) / `repriceRangeAsync` /
//! `invalidateBillingCache` (:953-1300, :1479-1555, :2010-2017). Prices come from the shared
//! engine (`gateway_upstream::pricing::PriceCatalog::cost_columns_from_usage`, the Rust port of
//! pricing.mjs `costColumnsFromUsage`, loaded with the same settings rows Node reads).
//!
//! Load shaping (the reason this exists in Rust): pages of 2000 rows read on the heavy pool, one
//! `UNNEST` UPDATE per page in id order (no deadlocks with the log writer), and a pause between
//! pages (`REPRICE_PAGE_PAUSE`) so a year of history never saturates PostgreSQL. A second reprice
//! while one runs is refused with 409 (`reprice_busy`) instead of doubling the load.

use super::RequestMeta;
use crate::body::read_json_body_or_empty;
use crate::pgrow::rows_json;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::usage::{CostColumns, PriceEngine};
use crate::usage::{UsageDeps, unavailable};
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, post};
use http::StatusCode;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;
use vm2_store::jscompat_local::{iso_from_ms, parse_date_ms, to_js_string, to_number};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(Method::Post, "/api/panel/pricing/reprice", post(reprice))]
}

const PAGE_SIZE: i64 = 2000;
/// Pause between pages: bounds the write rate to ~2000 rows / (query time + 50 ms).
pub const REPRICE_PAGE_PAUSE: Duration = Duration::from_millis(50);

/// Aggregate of one reprice run (`{ rows, changed, still_unpriced, delta_usd }`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RepriceResult {
    pub rows: i64,
    pub changed: i64,
    pub still_unpriced: i64,
    pub delta_usd: f64,
}

const UNPRICED_MODEL: &str = "unpriced";

fn str_of(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str).map(str::to_owned)
}

/// One row's update tuple (`updates.push({...})`).
struct Update {
    id: String,
    input_cost: Option<f64>,
    output_cost: Option<f64>,
    cache_read_cost: Option<f64>,
    cache_creation_cost: Option<f64>,
    web_search_cost: Option<f64>,
    image_cost: Option<f64>,
    advisor_cost: Option<f64>,
    total_cost: Option<f64>,
    pricing_model: String,
    price_source: Option<String>,
    price_version: Option<String>,
    long_context: Option<i32>,
}

fn opt_f64(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| !v.is_null()).map(to_number)
}

/// `_computeRepriceBatch(rows, { writeActualCost: false })`.
fn compute_batch(engine: &dyn PriceEngine, rows: &[Value]) -> (RepriceResult, Vec<Update>) {
    let mut out = RepriceResult {
        rows: rows.len() as i64,
        ..Default::default()
    };
    let mut updates = Vec::new();
    for r in rows {
        let model = ["upstream_model", "model", "requested_model"]
            .iter()
            .find_map(|k| r.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
            .unwrap_or("");
        let at = r
            .get("created_at")
            .and_then(Value::as_str)
            .and_then(parse_date_ms)
            .unwrap_or(0);
        let p: CostColumns = engine.cost_columns(r, model, at);
        let lc = p.long_context.map(i32::from);
        let same = opt_f64(r.get("input_cost")) == p.input_cost
            && opt_f64(r.get("output_cost")) == p.output_cost
            && opt_f64(r.get("cache_read_cost")) == p.cache_read_cost
            && opt_f64(r.get("cache_creation_cost")) == p.cache_creation_cost
            && opt_f64(r.get("web_search_cost")) == p.web_search_cost
            && opt_f64(r.get("image_cost")) == p.image_cost
            && opt_f64(r.get("advisor_cost")) == p.advisor_cost
            && opt_f64(r.get("total_cost")) == p.total_cost
            && str_of(r.get("pricing_model")).as_deref() == Some(p.pricing_model.as_str())
            && str_of(r.get("price_source")) == p.price_source
            && str_of(r.get("price_version")) == p.price_version
            && opt_f64(r.get("long_context")).map(|v| v as i32) == lc;
        if p.pricing_model == UNPRICED_MODEL || p.total_cost.is_none() {
            out.still_unpriced += 1;
        }
        if !same {
            out.changed += 1;
            let prev = opt_f64(r.get("total_cost"))
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            out.delta_usd += p.total_cost.unwrap_or(0.0) - prev;
        }
        let needs_write =
            !same || str_of(r.get("pricing_model")).as_deref() != Some(p.pricing_model.as_str());
        if !needs_write {
            continue;
        }
        updates.push(Update {
            id: r.get("id").map(to_js_string).unwrap_or_default(),
            input_cost: p.input_cost,
            output_cost: p.output_cost,
            cache_read_cost: p.cache_read_cost,
            cache_creation_cost: p.cache_creation_cost,
            web_search_cost: p.web_search_cost,
            image_cost: p.image_cost,
            advisor_cost: p.advisor_cost,
            total_cost: p.total_cost,
            pricing_model: p.pricing_model,
            price_source: p.price_source,
            price_version: p.price_version,
            long_context: lc,
        });
    }
    (out, updates)
}

const UPDATE_SQL: &str = "
          UPDATE usage_logs AS u
             SET input_cost = v.input_cost,
                 output_cost = v.output_cost,
                 cache_read_cost = v.cache_read_cost,
                 cache_creation_cost = v.cache_creation_cost,
                 web_search_cost = v.web_search_cost,
                 image_cost = v.image_cost,
                 advisor_cost = v.advisor_cost,
                 total_cost = v.total_cost,
                 pricing_model = v.pricing_model,
                 price_source = v.price_source,
                 price_version = v.price_version,
                 long_context = v.long_context
            FROM UNNEST(
              $1::text[],
              $2::double precision[],
              $3::double precision[],
              $4::double precision[],
              $5::double precision[],
              $6::double precision[],
              $7::double precision[],
              $8::double precision[],
              $9::double precision[],
              $10::text[],
              $11::text[],
              $12::text[],
              $13::integer[]
            ) AS v(
              id,
              input_cost,
              output_cost,
              cache_read_cost,
              cache_creation_cost,
              web_search_cost,
              image_cost,
              advisor_cost,
              total_cost,
              pricing_model,
              price_source,
              price_version,
              long_context
            )
           WHERE u.id = v.id
        ";

/// `_applyPgRepriceUpdatesAsync(pool, updates)` (id-sorted, one statement).
async fn apply_updates(d: &UsageDeps, mut ups: Vec<Update>) -> Result<u64, String> {
    if ups.is_empty() {
        return Ok(0);
    }
    ups.sort_by(|a, b| a.id.cmp(&b.id));
    macro_rules! col {
        ($f:ident) => {
            ups.iter().map(|u| u.$f.clone()).collect::<Vec<_>>()
        };
    }
    let ids: Vec<String> = col!(id);
    let ic: Vec<Option<f64>> = col!(input_cost);
    let oc: Vec<Option<f64>> = col!(output_cost);
    let crc: Vec<Option<f64>> = col!(cache_read_cost);
    let ccc: Vec<Option<f64>> = col!(cache_creation_cost);
    let wsc: Vec<Option<f64>> = col!(web_search_cost);
    let imc: Vec<Option<f64>> = col!(image_cost);
    let adc: Vec<Option<f64>> = col!(advisor_cost);
    let tc: Vec<Option<f64>> = col!(total_cost);
    let pm: Vec<String> = col!(pricing_model);
    let ps: Vec<Option<String>> = col!(price_source);
    let pv: Vec<Option<String>> = col!(price_version);
    let lc: Vec<Option<i32>> = col!(long_context);
    let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
    c.execute(
        UPDATE_SQL,
        &[
            &ids, &ic, &oc, &crc, &ccc, &wsc, &imc, &adc, &tc, &pm, &ps, &pv, &lc,
        ],
    )
    .await
    .map_err(|e| e.to_string())
}

/// `repriceRangeAsync({ since, until })` on the heavy pool, paced.
pub async fn reprice_range(
    d: &std::sync::Arc<UsageDeps>,
    engine: &dyn PriceEngine,
    since_ms: i64,
    until_ms: i64,
    pause: Duration,
) -> Result<RepriceResult, String> {
    let since_iso = iso_from_ms(since_ms);
    let until_iso = iso_from_ms(until_ms);
    let mut out = RepriceResult::default();
    let mut cursor: Option<(String, String)> = None;
    loop {
        let mut params: Vec<String> = vec![since_iso.clone(), until_iso.clone()];
        let mut clauses = vec!["created_at >= $1".to_owned(), "created_at <= $2".to_owned()];
        if let Some((ts, id)) = &cursor {
            params.push(ts.clone());
            params.push(id.clone());
            clauses.push("(created_at, id) < ($3, $4)".into());
        }
        let sql = format!(
            "
        SELECT id, created_at, model, upstream_model, requested_model,
               input_tokens, output_tokens, cache_read_tokens, cache_creation_tokens,
               cache_creation_5m_tokens, cache_creation_1h_tokens, web_search_requests,
               rate_multiplier, service_tier, speed, protocol, via, image_model, image_usage,
               advisor_usage, input_cost, output_cost, cache_read_cost, cache_creation_cost,
               web_search_cost, image_cost, advisor_cost, total_cost, pricing_model,
               price_source, price_version, long_context
        FROM usage_logs
        WHERE {}
        ORDER BY created_at DESC, id DESC
        LIMIT {PAGE_SIZE}
      ",
            clauses.join(" AND ")
        );
        let rows = {
            let c = d.store.db().heavy().await.map_err(|e| e.to_string())?;
            let p: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params
                .iter()
                .map(|s| s as &(dyn tokio_postgres::types::ToSql + Sync))
                .collect();
            rows_json(&c.query(&sql, &p).await.map_err(|e| e.to_string())?)
        };
        if rows.is_empty() {
            break;
        }
        let (part, updates) = compute_batch(engine, &rows);
        apply_updates(d, updates).await?;
        out.rows += part.rows;
        out.changed += part.changed;
        out.still_unpriced += part.still_unpriced;
        out.delta_usd += part.delta_usd;
        if (rows.len() as i64) < PAGE_SIZE {
            break;
        }
        let last = rows.last().cloned().unwrap_or(Value::Null);
        cursor = Some((
            last.get("created_at").map(to_js_string).unwrap_or_default(),
            last.get("id").map(to_js_string).unwrap_or_default(),
        ));
        if !pause.is_zero() {
            tokio::time::sleep(pause).await;
        }
    }
    out.delta_usd = vm2_store::jscompat_local::math_round(out.delta_usd * 1e8) / 1e8;
    if out.changed > 0 || out.rows > 0 {
        let _ = crate::aggregator::reset_watermark_before(d, &d.agg, Some(since_ms)).await;
        // `invalidateBillingCache()`.
        for ns in [
            "billing-stats",
            "panel",
            "stats",
            "stats-filtered",
            "overview",
            "logs-summary",
        ] {
            d.cache.invalidate_namespace(ns);
            d.cache.invalidate_namespace(&format!("snap:{ns}"));
        }
        let d2 = d.clone();
        tokio::spawn(async move {
            let _ = crate::aggregator::run_aggregation(&d2, &d2.agg, Default::default()).await;
        });
    }
    Ok(out)
}

async fn reprice(
    State(state): State<PanelState>,
    Extension(_meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(d) = state.usage.clone() else {
        return unavailable();
    };
    // `readBody(req, 8192)`: an unreadable / oversize body throws in Node (500); treated as `{}` → 400 here.
    let b = read_json_body_or_empty(body, 8192).await;
    let since = b
        .get("since")
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .map(to_js_string)
        .and_then(|s| parse_date_ms(&s));
    let until = b
        .get("until")
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .map(to_js_string)
        .and_then(|s| parse_date_ms(&s));
    let (Some(since), Some(until)) = (since, until) else {
        return invalid_range();
    };
    if since >= until {
        return invalid_range();
    }
    if d.reprice_running.swap(true, Ordering::SeqCst) {
        return json(
            StatusCode::CONFLICT,
            &json!({ "ok": false, "error": { "code": "reprice_busy", "message": "a reprice is already running" } }),
        );
    }
    let Some(engine) = d.price_engine.clone() else {
        d.reprice_running.store(false, Ordering::SeqCst);
        return json(
            StatusCode::SERVICE_UNAVAILABLE,
            &json!({ "ok": false, "error": { "code": "pricing_unavailable", "message": "price engine unavailable" } }),
        );
    };
    let res = reprice_range(&d, engine.as_ref(), since, until, REPRICE_PAGE_PAUSE).await;
    d.reprice_running.store(false, Ordering::SeqCst);
    match res {
        Ok(r) => json(
            StatusCode::OK,
            &ok(json!({
                "rows": r.rows,
                "changed": r.changed,
                "still_unpriced": r.still_unpriced,
                "delta_usd": vm2_store::jscompat_local::number_value(r.delta_usd),
            })),
        ),
        Err(e) => {
            tracing::warn!(error = %e, "reprice failed");
            crate::response::internal_error()
        }
    }
}

fn invalid_range() -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &json!({ "ok": false, "error": { "code": "invalid_range", "message": "since/until must be ISO times with since < until" } }),
    )
}
