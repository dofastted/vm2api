//! 日志 group: the scrolling usage-log page (`/api/panel/usage-logs*`) and the older
//! `/api/panel/request-logs*` surface.
//!
//! Ports `src/lib/admin/panel-routes.mjs:4497-4884` on the PostgreSQL path Node takes in
//! production (`useNativePgView()`), with `UsageLogsView.listBatchAsync`
//! (usage-logs-view.mjs:1724-1895) on top of the F5 raw page (`vm2_store::usage_logs_view`).

use super::RequestMeta;
use crate::auth::AuthContext;
use crate::logview;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use crate::usage::{Query, UsageDeps, unavailable, usage_log_filters};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use vm2_store::usage_logs_view::{Filters, SessionFilter, UsageLogsView};

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(Method::Get, "/api/panel/usage-logs", get(usage_logs))]
}

fn deps(state: &PanelState) -> Option<Arc<UsageDeps>> {
    state.usage.clone()
}

/// Store failure inside a handler: Node lets the rejection reach the server's 500 handler.
pub(crate) fn store_failed(e: &vm2_store::StoreError) -> Response {
    tracing::warn!(error = %e, "panel usage query failed");
    crate::response::internal_error()
}

/// `GET /api/panel/usage-logs` (panel-routes.mjs:4797-4809).
async fn usage_logs(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    let q = Query::from_meta(&meta);
    let filters = usage_log_filters(&auth, &q);
    match list_batch(&d, &filters).await {
        Ok(data) => json(StatusCode::OK, &ok(data)),
        Err(e) => store_failed(&e),
    }
}

pub(super) async fn session_context(
    d: &UsageDeps,
    view: &UsageLogsView,
    filters: &Filters,
    fetch: usize,
    now: i64,
) -> vm2_store::Result<(SessionFilter, Vec<Value>, HashSet<String>)> {
    let owner = filters
        .get("owner_user_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    // A mapping can live outside the first page, including on cursor reads. Only
    // the first page displays live rows, but all pages need the same PG predicate.
    let live = if SessionFilter::from_filters(filters).active() {
        d.live.list_live_and_recent(usize::MAX, true, now)
    } else if fetch > 0 {
        d.live.list_live_and_recent(fetch, true, now)
    } else {
        Vec::new()
    };
    let (sessions, keys) = tokio::join!(view.resolve_sessions(filters), async {
        match owner {
            Some(o) if !live.is_empty() => crate::handlers::usage_logs::owner_key_ids(d, o)
                .await
                .into_iter()
                .collect(),
            _ => HashSet::new(),
        }
    });
    let mut sessions = sessions?;
    if sessions.active() {
        for row in &live {
            if crate::live_logs::entry_belongs_to_owner(row, owner, &keys) {
                sessions.learn(row);
            }
        }
    }
    Ok((sessions, if fetch == 0 { Vec::new() } else { live }, keys))
}

/// `UsageLogsView.listBatchAsync(filters)`: the PG page (F5 raw rows) hydrated with names and
/// merged with the live in-flight / recent entries on the first page.
pub async fn list_batch(
    d: &UsageDeps,
    filters: &serde_json::Map<String, Value>,
) -> vm2_store::Result<Value> {
    use vm2_store::jscompat_local::{to_js_string, truthy};
    let limit = {
        let v = filters
            .get("limit")
            .filter(|v| !v.is_null() && v.as_str() != Some(""));
        match v.map(vm2_store::jscompat_local::to_number).map(f64::trunc) {
            Some(n) if n.is_finite() => (n as i64).clamp(1, 100) as usize,
            _ => 50,
        }
    };
    let has_cursor = filters.get("cursor_created_at").is_some_and(truthy)
        && filters.get("cursor_id").is_some_and(truthy);
    let now = d.store.now_ms();
    let view = d.store.usage_logs_view(Some(d.muted()));
    let fetch = if has_cursor {
        0
    } else if filters.get("owner_user_id").is_some_and(truthy) {
        (limit * 4).clamp(200, 500)
    } else {
        (limit * 2).clamp(50, 500)
    };
    let (sessions, raw_live, owner_keys) = session_context(d, &view, filters, fetch, now).await?;
    let page = view.list_batch_with_sessions(filters, &sessions).await?;
    let pg_ids: std::collections::HashSet<String> = page
        .rows
        .iter()
        .filter_map(|r| r.get("request_id").filter(|v| truthy(v)).map(to_js_string))
        .collect();
    let mut filtered_live: Vec<(Value, Value)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let muted = d.muted();
    for e in &raw_live {
        let id = e
            .get("request_id")
            .filter(|v| truthy(v))
            .map(to_js_string)
            .unwrap_or_default();
        if id.is_empty() || pg_ids.contains(&id) || seen.contains(&id) {
            continue;
        }
        if let Some(row) =
            crate::live_logs::match_with_sessions(e, filters, &muted, now, &owner_keys, &sessions)
        {
            seen.insert(id);
            filtered_live.push((e.clone(), row));
        }
    }
    let mut ids = logview::page_name_ids(&page.rows, &page.attempts);
    for (e, _) in &filtered_live {
        let live = e.get("_live");
        let pick = |a: &str, b: &[&str]| -> Option<Value> {
            if let Some(v) = live.and_then(|l| l.get(a)).filter(|v| !v.is_null()) {
                return Some(v.clone());
            }
            b.iter()
                .find_map(|k| e.get(*k).filter(|v| !v.is_null()).cloned())
        };
        for (list, v) in [
            (&mut ids.user_ids, e.get("user_id").cloned()),
            (&mut ids.key_ids, e.get("api_key_id").cloned()),
            (&mut ids.vm_ids, pick("vm_id", &["vm_id"])),
            (
                &mut ids.account_ids,
                pick("account_id", &["final_account_id", "account_id"]),
            ),
        ] {
            if let Some(v) = v.filter(|v| !v.is_null() && v.as_str() != Some("")) {
                let s = to_js_string(&v);
                if !list.contains(&s) {
                    list.push(s);
                }
            }
        }
    }
    let (names, continuations) = tokio::join!(
        logview::lookup_names(&d.store, &ids),
        logview::load_tool_continuations(&d.store, &page.rows)
    );
    let names = names?;
    let mut logs = logview::hydrate_with_names(&page.rows, &page.attempts, &names, &continuations);
    for row in &mut logs {
        if let Some(o) = row.as_object_mut() {
            o.insert("in_flight".into(), Value::Bool(false));
            o.insert("inFlight".into(), Value::Bool(false));
        }
    }
    let cursor = page
        .next_cursor
        .map(|c| json!({ "createdAt": c.created_at, "id": c.id }))
        .unwrap_or(Value::Null);
    if filtered_live.is_empty() {
        return Ok(json!({ "logs": logs, "nextCursor": cursor, "hasMore": page.has_more }));
    }
    Ok(crate::live_logs::merge_first_page(
        logs,
        &filtered_live,
        &names,
        limit,
        cursor,
        page.has_more,
        now,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::{GatewayLogSink, InflightMeta, LogSink};

    #[tokio::test]
    async fn session_filter_joins_gateway_and_history_only_for_the_same_user() {
        let Ok(url) = std::env::var("VM2API_TEST_PG_URL") else {
            return;
        };
        let admin = gateway_store::build_pg_pool(&url, 1).unwrap();
        let schema = format!("session_logs_{}", std::process::id());
        let conn = admin.get().await.unwrap();
        conn.batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await
            .unwrap();
        let sep = if url.contains('?') { '&' } else { '?' };
        let url = format!("{url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let db = vm2_store::pool::Db::from_pool(gateway_store::build_pg_pool(&url, 4).unwrap());
        db.heavy().await.unwrap().batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status) VALUES
             ('1','H','2025-01-01T00:00:00.000Z','A','C','S',200),
             ('2','other','2025-01-01T00:00:00.000Z','B','C','private',200),
             ('3','partial','2025-01-02T00:00:00.000Z','A',NULL,'new',200)"
        ).await.unwrap();
        let sink = GatewayLogSink::new(db.store_database(), Default::default());
        let d = UsageDeps::new(vm2_store::Store::new(
            db,
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        ));
        let gateway = sink.clone();
        d.live
            .gateway_inflight
            .get_or_init(|| Box::new(move || gateway.panel_inflight()));
        for (id, owner) in [("L", "A"), ("foreign", "B")] {
            sink.mark_inflight(
                id,
                &InflightMeta {
                    request_id: id.into(),
                    owner_id: Some(owner.into()),
                    session_id: Some("C".into()),
                    started_at_ms: d.store.now_ms() as u64,
                    ..Default::default()
                },
            );
        }
        let list = async |filters: Value| {
            let page = list_batch(&d, filters.as_object().unwrap()).await.unwrap();
            page["logs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| json!([row["requestId"], row["inFlight"]]))
                .collect::<Vec<_>>()
        };
        for filters in [
            json!({"session_id":"S"}),
            json!({"session_id":"C","owner_user_id":"A"}),
        ] {
            assert_eq!(
                list(filters).await,
                [json!(["L", true]), json!(["H", false])]
            );
        }
        assert!(
            list(json!({"owner_user_id":"A","session_id":"private"}))
                .await
                .is_empty()
        );
        d.live.start(
            "pair",
            json!({"user_id":"A","session_id":"C","outbound_session_id":"new"})
                .as_object()
                .unwrap()
                .clone(),
            d.store.now_ms(),
        );
        assert_eq!(
            list(json!({"session_id":"C","status_code":"200","owner_user_id":"A"})).await,
            [json!(["partial", false]), json!(["H", false])]
        );
        conn.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}
