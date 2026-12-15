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
use std::sync::Arc;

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

/// `UsageLogsView.listBatchAsync(filters)`: the PG page (F5 raw rows) hydrated with names and
/// merged with the live in-flight / recent entries on the first page.
pub async fn list_batch(
    d: &UsageDeps,
    filters: &serde_json::Map<String, Value>,
) -> vm2_store::Result<Value> {
    use vm2_store::jscompat_local::{js_trim, to_js_string, truthy};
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
    let owner = filters
        .get("owner_user_id")
        .filter(|v| truthy(v))
        .map(|v| js_trim(&to_js_string(v)).to_owned());
    let now = d.store.now_ms();
    let view = d.store.usage_logs_view(Some(d.muted()));
    let raw_live = if has_cursor {
        Vec::new()
    } else {
        let fetch = if owner.is_some() {
            (limit * 4).clamp(200, 500)
        } else {
            (limit * 2).clamp(50, 500)
        };
        d.live.list_live_and_recent(fetch, true, now)
    };
    let (page, owner_keys) = tokio::join!(view.list_batch(filters), async {
        match (&owner, has_cursor || raw_live.is_empty()) {
            (Some(o), false) => crate::handlers::usage_logs::owner_key_ids(d, o)
                .await
                .into_iter()
                .collect(),
            _ => std::collections::HashSet::new(),
        }
    });
    let page = page?;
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
            crate::live_logs::match_and_normalize(e, filters, &muted, now, &owner_keys)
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
