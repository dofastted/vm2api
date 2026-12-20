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
        Err(vm2_store::StoreError::Rejected {
            code: "cursor_expired",
            message,
        }) => json(
            StatusCode::BAD_REQUEST,
            &crate::response::fail_body("cursor_expired", &message),
        ),
        Err(e) => store_failed(&e),
    }
}

pub(super) async fn session_context(
    d: &UsageDeps,
    view: &UsageLogsView,
    filters: &Filters,
    include_live: bool,
    now: i64,
) -> vm2_store::Result<(SessionFilter, Vec<Value>, HashSet<String>)> {
    let owner = filters
        .get("owner_user_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    // Resolve mappings before applying the cursor. Older pages can still contain live rows.
    let live = if include_live || SessionFilter::from_filters(filters).active() {
        d.live.list_live_and_recent(usize::MAX, true, now)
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
    Ok((sessions, if include_live { live } else { Vec::new() }, keys))
}

/// `UsageLogsView.listBatchAsync(filters)`: the PG page (F5 raw rows) hydrated with names and
/// merged with the live in-flight / recent entries at the same keyset boundary.
pub async fn list_batch(
    d: &UsageDeps,
    filters: &serde_json::Map<String, Value>,
) -> vm2_store::Result<Value> {
    use crate::live_logs::{PageKeys, in_page, page_key, resume_page};
    use vm2_store::jscompat_local::to_js_string;
    let limit = {
        let v = filters
            .get("limit")
            .filter(|v| !v.is_null() && v.as_str() != Some(""));
        match v.map(vm2_store::jscompat_local::to_number).map(f64::trunc) {
            Some(n) if n.is_finite() => (n as i64).clamp(1, 100) as usize,
            _ => 50,
        }
    };
    let now = d.store.now_ms();
    let view = d.store.usage_logs_view(Some(d.muted()));
    let mut query = filters.clone();
    let snapshot = resume_page(d, &mut query)?;
    let filters = &query;
    let (sessions, raw_live, owner_keys) = session_context(d, &view, filters, true, now).await?;
    let muted = d.muted();
    let owner = filters.get("owner_user_id").and_then(Value::as_str);
    let pending: Vec<_> = snapshot
        .iter()
        .flatten()
        .filter(|(_, (at, flight, id))| in_page((at, *flight, id), filters, None))
        .map(|(req, _)| req.clone())
        .collect();
    let mut unresolved: HashSet<_> = pending.iter().cloned().collect();
    let mut candidates = std::collections::HashMap::new();
    for entry in raw_live {
        let Some(id) = entry.get("request_id").and_then(Value::as_str) else {
            continue;
        };
        if snapshot.is_some()
            && (!crate::live_logs::entry_belongs_to_owner(&entry, owner, &owner_keys)
                || !unresolved.remove(id))
        {
            continue;
        }
        if let Some(row) = crate::live_logs::match_with_sessions(
            &entry,
            filters,
            &muted,
            now,
            &owner_keys,
            &sessions,
        ) {
            candidates.insert(id.to_owned(), (entry, row));
        }
    }
    let ids = if snapshot.is_some() {
        pending
    } else {
        candidates.keys().cloned().collect()
    };
    // Probe before reading history so a concurrent insert is either in PG or pinned
    // at the position seen in the live snapshot, never between the two reads.
    let persisted = view
        .persisted_live_rows(filters, ids, snapshot.is_some())
        .await?;
    let mut completed = HashSet::new();
    // Ownership was checked by SQL, including API keys when no live entries remain.
    let mut scoped = filters.clone();
    scoped.remove("owner_user_id");
    for entry in persisted {
        let Some(id) = entry.get("request_id").and_then(Value::as_str) else {
            continue;
        };
        candidates.remove(id);
        unresolved.remove(id);
        if snapshot.is_some() {
            if let Some(row) = crate::live_logs::match_with_sessions(
                &entry,
                &scoped,
                &muted,
                now,
                &owner_keys,
                &sessions,
            ) {
                completed.insert(id.to_owned());
                candidates.insert(id.to_owned(), (entry, row));
            }
        }
    }
    // Display filters can hide a resolved row. An absent row may still be in the
    // write-behind queue, so excluding its id from history would skip it forever.
    if !unresolved.is_empty() {
        return Err(crate::live_logs::cursor_expired());
    }
    let keys = snapshot.unwrap_or_else(|| {
        let mut keys = PageKeys::new();
        for (req, (_, row)) in &candidates {
            let (at, flight, id) = page_key(row, &keys);
            keys.insert(req.clone(), (at.to_owned(), flight, id.to_owned()));
        }
        keys
    });
    let pinned: Vec<_> = keys.keys().cloned().collect();
    let mut page = view
        .list_batch_excluding(filters, &sessions, &pinned)
        .await?;
    let mut filtered_live: Vec<_> = candidates
        .into_values()
        .filter(|(_, row)| in_page(page_key(row, &keys), filters, page.next_cursor.as_ref()))
        .collect();
    filtered_live.sort_by(|(_, a), (_, b)| page_key(b, &keys).cmp(&page_key(a, &keys)));
    filtered_live.truncate(limit + 1);
    let completed_rows: Vec<_> = filtered_live
        .extract_if(.., |(_, row)| {
            row["request_id"]
                .as_str()
                .is_some_and(|id| completed.contains(id))
        })
        .map(|(_, row)| row)
        .collect();
    if !completed_rows.is_empty() {
        let conn = d.store.db().heavy().await?;
        page.attempts
            .extend(UsageLogsView::page_attempts(&conn, &completed_rows).await?);
        page.rows.extend(completed_rows);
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
    logs.extend(
        filtered_live
            .iter()
            .map(|(entry, row)| crate::live_logs::live_entry_to_row(entry, &names, now, row)),
    );
    crate::live_logs::merge_page(d, logs, &keys, limit, cursor, page.has_more)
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
        let clock = vm2_store::time::ManualClock::new(1_800_000_000_000);
        let d = UsageDeps::new(vm2_store::Store::new(
            db,
            clock.clone(),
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
        sink.clear_inflight("L");
        // Two streams and a persisted row at the same instant. The unrefreshed
        // `pair` expires, and every remaining row must be reachable exactly once.
        d.store
            .db()
            .heavy()
            .await
            .unwrap()
            .execute(
                "UPDATE usage_logs SET created_at = $1 WHERE request_id = 'H'",
                &[&d.store.now_iso()],
            )
            .await
            .unwrap();
        for id in ["L1", "L2"] {
            let row = json!({"user_id":"A", "session_id":"C"});
            d.live
                .start(id, row.as_object().unwrap().clone(), d.store.now_ms());
        }
        clock.advance(290_000);
        for id in ["L1", "L2"] {
            d.live
                .update_phase_at(id, &Filters::new(), d.store.now_ms());
        }
        clock.advance(10_001);
        let mut filters = json!({"limit":1,"owner_user_id":"A","session_id":"S"});
        for id in ["L2", "L1", "H"] {
            let page = list_batch(&d, filters.as_object().unwrap()).await.unwrap();
            assert_eq!(page["logs"][0]["requestId"], id);
            assert_eq!(page["hasMore"], id != "H");
            filters["cursor_created_at"] = page["nextCursor"]["createdAt"].clone();
            filters["cursor_id"] = page["nextCursor"]["id"].clone();
            if id == "L2" {
                assert_eq!(page["logs"][0]["durationMs"], 300_001);
                // Both the emitted and the pending request move above the boundary.
                // Keep L2 in the gateway snapshot to simulate delayed removal.
                d.live.finish("L1", None, d.store.now_ms());
                assert!(matches!(
                    list_batch(&d, filters.as_object().unwrap()).await,
                    Err(vm2_store::StoreError::Rejected {
                        code: "cursor_expired",
                        ..
                    })
                ));
                d.store.db().heavy().await.unwrap().execute(
                    "INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, status) VALUES
                    ('done1','L1',$1,'A','C',200), ('done2','L2',$1,'A','C',200)",
                    &[&d.store.now_iso()],
                ).await.unwrap();
            } else {
                assert_eq!(page["logs"][0]["inFlight"], false);
            }
        }
        assert_eq!(
            list(json!({"owner_user_id":"A","session_id":"S"})).await,
            [
                json!(["L2", false]),
                json!(["L1", false]),
                json!(["H", false])
            ]
        );
        clock.advance(300_001);
        assert_eq!(d.live.inflight_count(d.store.now_ms()), 1); // only the gateway's foreign request
        conn.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}
