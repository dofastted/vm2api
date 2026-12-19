//! 日志 group: the scrolling usage-log page (`/api/panel/usage-logs*`) and the older
//! `/api/panel/request-logs*` surface.
//!
//! Ports `src/lib/admin/panel-routes.mjs:4497-4884` on the PostgreSQL path Node takes in
//! production (`useNativePgView()`), with `UsageLogsView.listBatchAsync`
//! (usage-logs-view.mjs:1724-1895) on top of the F5 raw page (`vm2_store::usage_logs_view`).

use super::RequestMeta;
use crate::acl::normalize_panel_role;
use crate::auth::{AuthContext, AuthKind, SubjectRecord, resolve_active_subject};
use crate::logview;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::sse::{SseFrame, SseOptions, sse_response};
use crate::state::PanelState;
use crate::usage::{Query, UsageDeps, unavailable, usage_log_filters};
use crate::usage_log_stream::{
    BroadcastItem, CompiledStreamFilter, snapshot_required_409_body, snapshot_required_sse_frame,
    usage_logs_stream_after,
};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/usage-logs", get(usage_logs)),
        (
            Method::Get,
            "/api/panel/usage-logs/stream",
            get(usage_logs_stream),
        ),
    ]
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

async fn session_still_valid(state: &PanelState, auth: &AuthContext) -> bool {
    if auth.kind != AuthKind::Session {
        return true;
    }
    let now = state.now();
    let Some(session) = state.sessions.verify(&auth.token, now).await else {
        return false;
    };
    let Ok(rec) = state.users.get_by_username(&session.user).await else {
        return false;
    };
    let bound = session.bound_user_id();
    let Some(subject) = resolve_active_subject(
        &session.user,
        session.role.as_deref(),
        bound.as_deref(),
        rec.as_ref().map(SubjectRecord::from).as_ref(),
        &state.config.admin,
    ) else {
        return false;
    };
    let expected_role = auth.identity().role;
    let current_role = normalize_panel_role(Some(&subject.role));
    current_role == expected_role && subject.user_id == auth.user_id
}

/// `GET /api/panel/usage-logs/stream` (audit §4): real-time SSE stream of in-flight and
/// PG-committed usage log rows with `<epoch>:<seq>` resume, tenant isolation, and bounded rings.
async fn usage_logs_stream(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(d) = deps(&state) else {
        return unavailable();
    };
    d.log_stream
        .ensure_worker_started(d.store.clone(), d.live.clone());

    let q = Query::from_meta(&meta);
    let mut filters = usage_log_filters(&auth, &q);
    // Stream ignores list pagination parameters.
    filters.insert("limit".into(), Value::Null);
    filters.insert("cursor_created_at".into(), Value::Null);
    filters.insert("cursor_id".into(), Value::Null);
    let muted = d.muted();
    let filter = CompiledStreamFilter::compile(&filters, &muted);

    let after = usage_logs_stream_after(&meta.search, meta.headers.get_or_empty("last-event-id"));
    let now = state.now();
    let sub = match d.log_stream.subscribe(after.as_deref(), now) {
        Ok(s) => s,
        Err(snapshot) => {
            return json(StatusCode::CONFLICT, &snapshot_required_409_body(&snapshot));
        }
    };

    // Re-evaluate authoritative api_key ownership against PG for tenant replay so key transfers
    // or revocations take effect immediately even on resumed streams.
    let replay_owners = if filter.owner_user_id.is_some() && !sub.replay.is_empty() {
        let mut key_ids: Vec<String> = Vec::new();
        for ev in &sub.replay {
            if let Some(kid) = ev.event.api_key_id() {
                if !key_ids.contains(&kid) {
                    key_ids.push(kid);
                }
            }
        }
        if key_ids.is_empty() {
            None
        } else {
            d.store
                .usage_logs_view(None)
                .lookup_api_key_owners(&key_ids)
                .await
                .ok()
        }
    } else {
        None
    };

    let mut replay_frames: VecDeque<SseFrame> = VecDeque::new();
    let mut last_sent_seq: u64 = 0;
    for ev in sub.replay {
        last_sent_seq = last_sent_seq.max(ev.seq);
        if filter.matches(&ev.event, replay_owners.as_ref()) {
            replay_frames.push_back(ev.to_sse_frame());
        }
    }

    let metrics = Arc::clone(d.log_stream.metrics());
    let timeout_metrics = Arc::clone(&metrics);
    let send_timeout = d.log_stream.send_timeout();
    let auth_interval = d.log_stream.auth_recheck_interval();
    let is_session = auth.kind == AuthKind::Session;
    let ticket = state.streams.register();
    let heartbeat = Duration::from_millis(state.stream_ping_ms);
    let stream_state = StreamLoopState {
        state,
        auth,
        filter,
        replay: replay_frames,
        rx: sub.rx,
        auth_rev_rx: sub.auth_rev_rx,
        auth_tick: tokio::time::interval_at(
            tokio::time::Instant::now() + auth_interval,
            auth_interval,
        ),
        is_session,
        last_sent_seq,
        done: false,
        metrics,
        _guard: sub.guard,
    };

    let frames = futures_util::stream::unfold(stream_state, |mut st| async move {
        if st.done {
            return None;
        }
        if let Some(frame) = st.replay.pop_front() {
            return Some((frame, st));
        }
        loop {
            if st.is_session {
                tokio::select! {
                    changed = st.auth_rev_rx.changed() => {
                        if changed.is_err() || !session_still_valid(&st.state, &st.auth).await {
                            return None;
                        }
                    }
                    _ = st.auth_tick.tick() => {
                        if !session_still_valid(&st.state, &st.auth).await {
                            return None;
                        }
                    }
                    msg = st.rx.recv() => {
                        match msg {
                            Ok(BroadcastItem::Event(ev)) => {
                                if ev.seq <= st.last_sent_seq {
                                    continue;
                                }
                                st.last_sent_seq = ev.seq;
                                if st.filter.matches(&ev.event, None) {
                                    return Some((ev.to_sse_frame(), st));
                                }
                            }
                            Ok(BroadcastItem::SnapshotRequired) => {
                                st.done = true;
                                return Some((snapshot_required_sse_frame(), st));
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => {
                                st.metrics.lagged_disconnects.fetch_add(1, Ordering::Relaxed);
                                st.metrics.dropped_slow_consumers.fetch_add(1, Ordering::Relaxed);
                                st.done = true;
                                return Some((snapshot_required_sse_frame(), st));
                            }
                            Err(broadcast::error::RecvError::Closed) => {
                                return None;
                            }
                        }
                    }
                }
            } else {
                match st.rx.recv().await {
                    Ok(BroadcastItem::Event(ev)) => {
                        if ev.seq <= st.last_sent_seq {
                            continue;
                        }
                        st.last_sent_seq = ev.seq;
                        if st.filter.matches(&ev.event, None) {
                            return Some((ev.to_sse_frame(), st));
                        }
                    }
                    Ok(BroadcastItem::SnapshotRequired) => {
                        st.done = true;
                        return Some((snapshot_required_sse_frame(), st));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        st.metrics
                            .lagged_disconnects
                            .fetch_add(1, Ordering::Relaxed);
                        st.metrics
                            .dropped_slow_consumers
                            .fetch_add(1, Ordering::Relaxed);
                        st.done = true;
                        return Some((snapshot_required_sse_frame(), st));
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        return None;
                    }
                }
            }
        }
    });

    sse_response(
        ticket,
        frames,
        SseOptions {
            preamble: Some("connected".to_owned()),
            heartbeat,
            heartbeat_comment: "ping".to_owned(),
            send_timeout: Some(send_timeout),
            timeout_frame: Some(snapshot_required_sse_frame()),
            on_send_timeout: Some(Arc::new(move || {
                timeout_metrics
                    .send_timeout_disconnects
                    .fetch_add(1, Ordering::Relaxed);
                timeout_metrics
                    .dropped_slow_consumers
                    .fetch_add(1, Ordering::Relaxed);
            })),
        },
    )
}

struct StreamLoopState {
    state: PanelState,
    auth: AuthContext,
    filter: CompiledStreamFilter,
    replay: VecDeque<SseFrame>,
    rx: broadcast::Receiver<BroadcastItem>,
    auth_rev_rx: tokio::sync::watch::Receiver<u64>,
    auth_tick: tokio::time::Interval,
    is_session: bool,
    last_sent_seq: u64,
    done: bool,
    metrics: Arc<crate::usage_log_stream::UsageLogStreamMetrics>,
    _guard: crate::usage_log_stream::SubscriberGuard,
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

#[cfg(test)]
mod stream_tests {
    use crate::config::{Env, PanelConfig};
    use crate::logview;
    use crate::session::NewSession;
    use crate::state::{PanelState, PanelStateBuilder};
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers, PanelUserRecord};
    use crate::usage::UsageDeps;
    use crate::usage_log_stream::{PublishSource, UsageLogStreamConfig};
    use axum::body::Body;
    use http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tower::ServiceExt as _;
    use vm2_core::errors::class as ec;

    struct TestHarness {
        state: PanelState,
        users: Arc<MemoryUsers>,
        usage: Arc<UsageDeps>,
    }

    fn make_harness(stream_cfg: UsageLogStreamConfig) -> TestHarness {
        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let users = Arc::new(MemoryUsers::new());
        users.upsert(PanelUserRecord {
            id: "u-a".to_owned(),
            username: "alice".to_owned(),
            password_hash: crate::password::hash_password("pass-a"),
            role: "user".to_owned(),
            enabled: true,
            vm_create_quota: 0.0,
        });
        users.upsert(PanelUserRecord {
            id: "u-b".to_owned(),
            username: "bob".to_owned(),
            password_hash: crate::password::hash_password("pass-b"),
            role: "user".to_owned(),
            enabled: true,
            vm_create_quota: 0.0,
        });
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let usage = Arc::new(UsageDeps::with_stream_config(store, stream_cfg));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users.clone(),
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        TestHarness {
            state,
            users,
            usage,
        }
    }

    fn test_panel_state() -> PanelState {
        make_harness(UsageLogStreamConfig::default()).state
    }

    #[derive(Debug, Clone)]
    struct ParsedSse {
        id: Option<String>,
        event: Option<String>,
        data: Option<String>,
        raw: String,
    }

    async fn read_sse_frame(body: &mut Body) -> Option<ParsedSse> {
        let frame = tokio::time::timeout(Duration::from_secs(3), body.frame())
            .await
            .expect("sse frame timed out")?;
        let bytes = frame.expect("ok frame").into_data().expect("data bytes");
        let raw = std::str::from_utf8(&bytes).expect("utf8").to_owned();
        let mut id = None;
        let mut event = None;
        let mut data_lines = Vec::new();
        for line in raw.lines() {
            if let Some(v) = line.strip_prefix("id: ") {
                id = Some(v.to_owned());
            } else if let Some(v) = line.strip_prefix("event: ") {
                event = Some(v.to_owned());
            } else if let Some(v) = line.strip_prefix("data: ") {
                data_lines.push(v);
            }
        }
        let data = (!data_lines.is_empty()).then(|| data_lines.join("\n"));
        Some(ParsedSse {
            id,
            event,
            data,
            raw,
        })
    }

    async fn open_stream(
        state: &PanelState,
        uri: &str,
        token: Option<&str>,
        last_event_id: Option<&str>,
    ) -> axum::response::Response {
        let mut req = Request::builder()
            .method("GET")
            .uri(uri)
            .header("accept", "text/event-stream");
        if let Some(tok) = token {
            req = req.header("authorization", format!("Bearer {tok}"));
        } else {
            req = req.header("x-api-key", "test-master-key");
        }
        if let Some(lei) = last_event_id {
            req = req.header("last-event-id", lei);
        }
        crate::app::panel_app(state.clone())
            .oneshot(req.body(Body::empty()).expect("req"))
            .await
            .expect("response")
    }

    fn publish_committed_row(
        usage: &UsageDeps,
        raw_row: Value,
        attempts: &[Value],
        api_key_owner: Option<&str>,
        now_ms: i64,
    ) -> Option<crate::usage_log_stream::PublishedLogEvent> {
        let enriched = ec::enrich_log_row(&raw_row);
        let names = logview::Names::default();
        let mut hydrated = logview::hydrate_with_names(
            std::slice::from_ref(&enriched),
            attempts,
            &names,
            &HashMap::new(),
        );
        let mut projected = hydrated.pop().unwrap();
        if let Some(o) = projected.as_object_mut() {
            o.insert("in_flight".into(), Value::Bool(false));
            o.insert("inFlight".into(), Value::Bool(false));
        }
        let req_id = enriched["request_id"].as_str().unwrap().to_owned();
        let row_id = enriched["id"].as_str().unwrap().to_owned();
        usage.log_stream.publish_event(
            req_id,
            false,
            now_ms,
            row_id,
            enriched,
            api_key_owner.map(str::to_owned),
            &projected,
            now_ms,
            PublishSource::Committed,
        )
    }

    #[tokio::test]
    async fn usage_logs_stream_endpoint_connected_preamble_and_headers() {
        let state = test_panel_state();
        let res = open_stream(&state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK, "stream route must return 200");
        assert_eq!(
            res.headers()
                .get(http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream; charset=utf-8")
        );
        assert_eq!(
            res.headers()
                .get(http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache, no-transform")
        );
        assert_eq!(
            res.headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no")
        );
        let mut body = res.into_body();
        let first = read_sse_frame(&mut body).await.expect("first frame");
        assert_eq!(first.raw, ": connected\n\n");
    }

    #[tokio::test]
    async fn usage_logs_stream_after_invalid_cursor_returns_409_snapshot_required() {
        let state = test_panel_state();
        let res = open_stream(
            &state,
            "/api/panel/usage-logs/stream?after=invalid-cursor",
            None,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["ok"], false);
        assert_eq!(v["code"], "snapshot_required");
    }

    #[tokio::test]
    async fn usage_logs_stream_tenant_isolation_user_a_cannot_see_user_b() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();
        let tok_a = h
            .state
            .sessions
            .create(
                "alice",
                None,
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-a")),
                    ..Default::default()
                },
                now,
            )
            .await;
        let tok_b = h
            .state
            .sessions
            .create(
                "bob",
                None,
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-b")),
                    ..Default::default()
                },
                now,
            )
            .await;

        // Even if tenant A passes `?user_id=u-b`, server MUST ignore it and scope to u-a.
        let res_a = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?user_id=u-b",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_a.status(), StatusCode::OK);
        let mut body_a = res_a.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a).await.unwrap().raw,
            ": connected\n\n"
        );

        let res_b = open_stream(&h.state, "/api/panel/usage-logs/stream", Some(&tok_b), None).await;
        assert_eq!(res_b.status(), StatusCode::OK);
        let mut body_b = res_b.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b).await.unwrap().raw,
            ": connected\n\n"
        );

        // Row 1: belongs to user B directly.
        publish_committed_row(
            &h.usage,
            json!({
                "id": "log-b1",
                "request_id": "req-b1",
                "created_at": "2026-12-19T08:00:01.000Z",
                "user_id": "u-b",
                "api_key_id": "key-b",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-b"),
            now,
        );
        // Row 2: belongs to user A via api_key ownership (user_id null, api_key owned by u-a).
        publish_committed_row(
            &h.usage,
            json!({
                "id": "log-a1",
                "request_id": "req-a1",
                "created_at": "2026-12-19T08:00:02.000Z",
                "user_id": null,
                "api_key_id": "key-a",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-a"),
            now + 1,
        );

        let frame_a = read_sse_frame(&mut body_a).await.expect("a frame");
        assert_eq!(frame_a.event.as_deref(), Some("log"));
        let data_a: Value = serde_json::from_str(frame_a.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            data_a["requestId"], "req-a1",
            "user A must NOT see user B's row"
        );

        let frame_b = read_sse_frame(&mut body_b).await.expect("b frame");
        assert_eq!(frame_b.event.as_deref(), Some("log"));
        let data_b: Value = serde_json::from_str(frame_b.data.as_deref().unwrap()).unwrap();
        assert_eq!(data_b["requestId"], "req-b1", "user B must see own row");

        // Verify user B does not receive user A's row.
        assert!(
            tokio::time::timeout(Duration::from_millis(120), body_b.frame())
                .await
                .is_err(),
            "user B must not receive user A's row"
        );
    }

    #[tokio::test]
    async fn usage_logs_stream_filters_effective_and_ignores_pagination() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();
        let res = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?model=claude-sonnet-4-6&status_code=500&q=timeout&limit=1&cursor_created_at=2026-01-01T00:00:00.000Z&cursor_id=old",
            None,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Non-matching model
        publish_committed_row(
            &h.usage,
            json!({
                "id": "f1", "request_id": "req-f1", "created_at": "2026-12-19T08:01:00.000Z",
                "model": "gpt-5.4", "status": 500, "error_message": "upstream timeout"
            }),
            &[],
            None,
            now,
        );
        // Non-matching status
        publish_committed_row(
            &h.usage,
            json!({
                "id": "f2", "request_id": "req-f2", "created_at": "2026-12-19T08:01:01.000Z",
                "model": "claude-sonnet-4-6", "status": 200, "error_message": "upstream timeout"
            }),
            &[],
            None,
            now + 1,
        );
        // Matching #1 (via requested_model)
        publish_committed_row(
            &h.usage,
            json!({
                "id": "f3", "request_id": "req-f3", "created_at": "2026-12-19T08:01:02.000Z",
                "model": "claude-sonnet-4-6-20260101", "requested_model": "claude-sonnet-4-6",
                "status": 500, "error_message": "upstream timeout 1"
            }),
            &[],
            None,
            now + 2,
        );
        // Matching #2 (must still arrive even though `limit=1` was passed!)
        publish_committed_row(
            &h.usage,
            json!({
                "id": "f4", "request_id": "req-f4", "created_at": "2026-12-19T08:01:03.000Z",
                "model": "claude-sonnet-4-6", "status": 500, "error_message": "upstream timeout 2"
            }),
            &[],
            None,
            now + 3,
        );

        let ev1 = read_sse_frame(&mut body).await.unwrap();
        let d1: Value = serde_json::from_str(ev1.data.as_deref().unwrap()).unwrap();
        assert_eq!(d1["requestId"], "req-f3");
        // Verify id is in SSE `id:` field and NOT duplicated inside data.
        assert!(ev1.id.as_deref().unwrap().contains(':'));
        assert!(d1.get("cursor").is_none());

        let ev2 = read_sse_frame(&mut body).await.unwrap();
        let d2: Value = serde_json::from_str(ev2.data.as_deref().unwrap()).unwrap();
        assert_eq!(d2["requestId"], "req-f4");
    }

    #[tokio::test]
    async fn usage_logs_stream_same_ms_ordering_and_inflight_to_completed_upsert() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // 1. In-flight event -> emits `event: log` with `inFlight: true`.
        let inflight_raw = json!({
            "request_id": "req-upsert",
            "created_at": "2026-12-19T08:02:00.000Z",
            "started_at": now,
            "model": "claude-sonnet-4-6",
            "protocol": "anthropic",
            "path": "/v1/messages",
            "in_flight": true,
            "_live": { "phase": "streaming", "attempt_count": 1, "started_at": now }
        });
        let norm = crate::live_logs::normalize_live_raw_entry(&inflight_raw, now);
        let proj_inflight = crate::live_logs::live_entry_to_row(
            &inflight_raw,
            &logview::Names::default(),
            now,
            &norm,
        );
        h.usage.log_stream.publish_event(
            "req-upsert".into(),
            true,
            now,
            "live_req-upsert".into(),
            norm,
            None,
            &proj_inflight,
            now,
            PublishSource::Inflight,
        );

        let f_inf = read_sse_frame(&mut body).await.unwrap();
        let d_inf: Value = serde_json::from_str(f_inf.data.as_deref().unwrap()).unwrap();
        assert_eq!(d_inf["requestId"], "req-upsert");
        assert_eq!(d_inf["inFlight"], true);
        assert_eq!(d_inf["in_flight"], true);

        // 2. Completed PG row for the same request_id -> emits upsert with `inFlight: false`.
        publish_committed_row(
            &h.usage,
            json!({
                "id": "row-upsert",
                "request_id": "req-upsert",
                "created_at": "2026-12-19T08:02:00.000Z",
                "model": "claude-sonnet-4-6",
                "protocol": "anthropic",
                "path": "/v1/messages",
                "status": 200,
                "input_tokens": 120,
                "output_tokens": 45
            }),
            &[],
            None,
            now + 5,
        );

        let f_done = read_sse_frame(&mut body).await.unwrap();
        let d_done: Value = serde_json::from_str(f_done.data.as_deref().unwrap()).unwrap();
        assert_eq!(d_done["requestId"], "req-upsert");
        assert_eq!(d_done["inFlight"], false);
        assert_eq!(d_done["in_flight"], false);
        assert_eq!(d_done["statusCode"], 200);
        assert_eq!(d_done["outputTokens"], 45);

        // 3. Stale late in-flight event for already-completed request MUST be suppressed!
        let stale = h.usage.log_stream.publish_event(
            "req-upsert".into(),
            true,
            now,
            "live_req-upsert".into(),
            inflight_raw,
            None,
            &proj_inflight,
            now + 10,
            PublishSource::Inflight,
        );
        assert!(
            stale.is_none(),
            "completed row must never regress to in-flight"
        );

        // 4. Same-millisecond deterministic ordering.
        for id in ["row-001", "row-002", "row-003"] {
            publish_committed_row(
                &h.usage,
                json!({
                    "id": id,
                    "request_id": format!("req-{id}"),
                    "created_at": "2026-12-19T08:02:01.500Z",
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + 20,
            );
        }
        let mut got_ids = Vec::new();
        for _ in 0..3 {
            let f = read_sse_frame(&mut body).await.unwrap();
            let d: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
            got_ids.push(d["id"].as_str().unwrap().to_owned());
        }
        assert_eq!(got_ids, vec!["row-001", "row-002", "row-003"]);
    }

    #[tokio::test]
    async fn usage_logs_stream_late_attempt_and_duplicate_dedup() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        let base_row = json!({
            "id": "row-att",
            "request_id": "req-att",
            "created_at": "2026-12-19T08:03:00.000Z",
            "model": "claude-sonnet-4-6",
            "status": 200,
            "attempt_count": 2
        });
        let att1 = json!({
            "request_id": "req-att",
            "attempt_no": 1,
            "vm_id": "vm-1",
            "started_at": "2026-12-19T08:02:58.000Z",
            "completed_at": "2026-12-19T08:02:59.000Z",
            "upstream_status": 503,
            "action": "retry"
        });
        let att2 = json!({
            "request_id": "req-att",
            "attempt_no": 2,
            "vm_id": "vm-2",
            "started_at": "2026-12-19T08:02:59.100Z",
            "completed_at": "2026-12-19T08:03:00.000Z",
            "upstream_status": 200,
            "action": "ok"
        });

        // First commit with attempt 1.
        assert!(
            publish_committed_row(
                &h.usage,
                base_row.clone(),
                std::slice::from_ref(&att1),
                None,
                now
            )
            .is_some()
        );
        // Exact duplicate notification -> MUST be deduplicated!
        assert!(
            publish_committed_row(
                &h.usage,
                base_row.clone(),
                std::slice::from_ref(&att1),
                None,
                now + 1
            )
            .is_none()
        );
        assert_eq!(h.usage.log_stream.metrics_snapshot()["deduped_events"], 1);

        // Late attempt 2 arrives -> providerChain changes -> MUST emit updated event!
        assert!(publish_committed_row(&h.usage, base_row, &[att1, att2], None, now + 2).is_some());

        let f1 = read_sse_frame(&mut body).await.unwrap();
        let d1: Value = serde_json::from_str(f1.data.as_deref().unwrap()).unwrap();
        assert_eq!(d1["providerChain"].as_array().unwrap().len(), 1);

        let f2 = read_sse_frame(&mut body).await.unwrap();
        let d2: Value = serde_json::from_str(f2.data.as_deref().unwrap()).unwrap();
        assert_eq!(d2["requestId"], "req-att");
        assert_eq!(d2["providerChain"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn usage_logs_stream_after_resume_and_409_snapshot_required() {
        let cfg = UsageLogStreamConfig {
            ring_capacity: 5,
            ..UsageLogStreamConfig::default()
        };
        let h = make_harness(cfg);
        let now = h.state.now();
        let mut cursors = Vec::new();
        for i in 1..=5 {
            let ev = publish_committed_row(
                &h.usage,
                json!({
                    "id": format!("r-{i}"),
                    "request_id": format!("req-{i}"),
                    "created_at": format!("2026-12-19T08:04:0{i}.000Z"),
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + i,
            )
            .unwrap();
            cursors.push(ev.cursor);
        }

        // 1. Resume with `?after=<epoch>:2` (while also passing a different Last-Event-ID to verify `after` wins).
        let res = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={}", cursors[1]),
            None,
            Some(&cursors[3]),
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );
        for expected in 3..=5 {
            let f = read_sse_frame(&mut body).await.unwrap();
            let d: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
            assert_eq!(d["requestId"], format!("req-{expected}"));
            assert_eq!(f.id.as_deref(), Some(cursors[expected - 1].as_str()));
        }

        // 2. Resume via `Last-Event-ID` when `after` is absent.
        let res_hdr = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream",
            None,
            Some(&cursors[3]),
        )
        .await;
        assert_eq!(res_hdr.status(), StatusCode::OK);
        let mut body_hdr = res_hdr.into_body();
        assert_eq!(
            read_sse_frame(&mut body_hdr).await.unwrap().raw,
            ": connected\n\n"
        );
        let f5 = read_sse_frame(&mut body_hdr).await.unwrap();
        let d5: Value = serde_json::from_str(f5.data.as_deref().unwrap()).unwrap();
        assert_eq!(d5["requestId"], "req-5");

        // 3. All 409 pre-header error cases:
        let epoch = h.usage.log_stream.current_epoch();
        // (a) syntax error
        let r_syn = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?after=bad",
            None,
            None,
        )
        .await;
        assert_eq!(r_syn.status(), StatusCode::CONFLICT);
        // (b) foreign/old epoch
        let r_ep = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?after=ul-old-epoch:1",
            None,
            None,
        )
        .await;
        assert_eq!(r_ep.status(), StatusCode::CONFLICT);
        // (c) ahead of latest seq
        let r_ahead = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:99"),
            None,
            None,
        )
        .await;
        assert_eq!(r_ahead.status(), StatusCode::CONFLICT);
        // (d) evicted from bounded ring (push 3 more -> oldest becomes seq 4, so seq 1 is evicted!)
        for i in 6..=8 {
            publish_committed_row(
                &h.usage,
                json!({
                    "id": format!("r-{i}"),
                    "request_id": format!("req-{i}"),
                    "created_at": format!("2026-12-19T08:04:0{i}.000Z"),
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + i,
            );
        }
        let r_evicted = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={}", cursors[0]),
            None,
            None,
        )
        .await;
        assert_eq!(r_evicted.status(), StatusCode::CONFLICT);
        let evicted_body: Value =
            serde_json::from_slice(&r_evicted.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(evicted_body["ok"], false);
        assert_eq!(evicted_body["code"], "snapshot_required");
        assert!(
            h.usage.log_stream.metrics_snapshot()["conflict_409"]
                .as_u64()
                .unwrap()
                >= 4
        );
    }

    #[tokio::test]
    async fn usage_logs_stream_redis_unavailable_fallback_and_epoch_reset() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();
        // Redis is NOT configured (single-process fallback): local published events still deliver.
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        let ev = publish_committed_row(
            &h.usage,
            json!({
                "id": "local-1",
                "request_id": "req-local-1",
                "created_at": "2026-12-19T08:05:00.000Z",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            None,
            now,
        )
        .unwrap();
        let f1 = read_sse_frame(&mut body).await.unwrap();
        let d1: Value = serde_json::from_str(f1.data.as_deref().unwrap()).unwrap();
        assert_eq!(d1["requestId"], "req-local-1");

        // Cross-process Redis reconnect with uncovered gap -> resets epoch, emits `snapshot_required`
        // (no `id:`), closes stream, and old cursor now gets HTTP 409!
        h.usage.log_stream.on_redis_reconnect(true);
        let f_reset = read_sse_frame(&mut body)
            .await
            .expect("snapshot_required frame");
        assert_eq!(f_reset.event.as_deref(), Some("snapshot_required"));
        assert!(f_reset.id.is_none(), "snapshot_required must have no id");
        assert_eq!(
            f_reset.data.as_deref(),
            Some(r#"{"code":"snapshot_required"}"#)
        );
        assert!(
            body.frame().await.is_none(),
            "stream must close after snapshot_required"
        );

        let r_old = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={}", ev.cursor),
            None,
            None,
        )
        .await;
        assert_eq!(r_old.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn usage_logs_stream_slow_consumer_does_not_block_flush_and_disconnects() {
        let cfg = UsageLogStreamConfig {
            broadcast_capacity: 16,
            ring_capacity: 256,
            send_timeout: Duration::from_millis(80),
            ..UsageLogStreamConfig::default()
        };
        let h = make_harness(cfg);
        let now = h.state.now();

        // Slow subscriber: opens stream and does NOT read frames!
        let slow_res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(slow_res.status(), StatusCode::OK);
        let mut slow_body = slow_res.into_body();
        // Fast subscriber: actively drains.
        let fast_res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(fast_res.status(), StatusCode::OK);
        let mut fast_body = fast_res.into_body();
        assert_eq!(
            read_sse_frame(&mut fast_body).await.unwrap().raw,
            ": connected\n\n"
        );

        let fast_task = tokio::spawn(async move {
            let mut count = 0usize;
            while count < 120 {
                if let Some(f) = read_sse_frame(&mut fast_body).await {
                    if f.event.as_deref() == Some("log") {
                        count += 1;
                    }
                } else {
                    break;
                }
            }
            count
        });

        // Flood 120 events (> 64-frame output queue AND > 16-slot broadcast buffer).
        // Publishing MUST finish almost instantaneously and NEVER block on the slow subscriber.
        let t0 = Instant::now();
        for i in 1..=120 {
            publish_committed_row(
                &h.usage,
                json!({
                    "id": format!("slow-{i}"),
                    "request_id": format!("req-slow-{i}"),
                    "created_at": format!("2026-12-19T08:06:{:02}.{:03}Z", i / 1000, i % 1000),
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + i as i64,
            );
            if i % 8 == 0 {
                tokio::task::yield_now().await;
            }
        }
        let publish_elapsed = t0.elapsed();
        assert!(
            publish_elapsed < Duration::from_millis(500),
            "publishing 120 events must never be blocked by slow consumer, took {publish_elapsed:?}"
        );

        let fast_count = fast_task.await.unwrap();
        assert!(
            fast_count >= 100,
            "fast subscriber should keep receiving events, got {fast_count}"
        );

        // Wait past slow consumer send deadline; draining whatever was buffered in the 64-frame
        // channel MUST terminate with EOF (and/or snapshot_required), never hang!
        tokio::time::sleep(Duration::from_millis(180)).await;
        let mut saw_eof = false;
        let mut saw_snapshot_required = false;
        for _ in 0..100 {
            match tokio::time::timeout(Duration::from_millis(300), slow_body.frame()).await {
                Ok(None) => {
                    saw_eof = true;
                    break;
                }
                Ok(Some(Ok(frame))) => {
                    if let Ok(bytes) = frame.into_data() {
                        if std::str::from_utf8(&bytes)
                            .unwrap_or("")
                            .contains("event: snapshot_required")
                        {
                            saw_snapshot_required = true;
                        }
                    }
                }
                Ok(Some(Err(_))) => {
                    saw_eof = true;
                    break;
                }
                Err(_) => break,
            }
        }
        assert!(saw_eof, "slow consumer connection must close cleanly");
        let snap = h.usage.log_stream.metrics_snapshot();
        assert!(
            saw_snapshot_required || snap["dropped_slow_consumers"].as_u64().unwrap() > 0,
            "slow consumer lag or send-timeout must be detected & counted: {snap}"
        );
    }

    #[tokio::test]
    async fn usage_logs_stream_logout_and_role_change_ends_subscription() {
        let cfg = UsageLogStreamConfig {
            auth_recheck_interval: Duration::from_millis(50),
            ..UsageLogStreamConfig::default()
        };
        let h = make_harness(cfg);
        let now = h.state.now();

        // 1. Logout terminates active session stream.
        let tok_a = h
            .state
            .sessions
            .create(
                "alice",
                None,
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-a")),
                    ..Default::default()
                },
                now,
            )
            .await;
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", Some(&tok_a), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        h.state.sessions.revoke(&tok_a).await;
        h.usage.log_stream.bump_auth_revision();
        let next = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("stream must end promptly on logout");
        assert!(next.is_none(), "revoked session stream must close with EOF");

        // 2. Role change terminates active session stream.
        let tok_b = h
            .state
            .sessions
            .create(
                "bob",
                None,
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-b")),
                    ..Default::default()
                },
                now,
            )
            .await;
        let res_b = open_stream(&h.state, "/api/panel/usage-logs/stream", Some(&tok_b), None).await;
        assert_eq!(res_b.status(), StatusCode::OK);
        let mut body_b = res_b.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b).await.unwrap().raw,
            ": connected\n\n"
        );

        h.users.upsert(PanelUserRecord {
            id: "u-b".to_owned(),
            username: "bob".to_owned(),
            password_hash: crate::password::hash_password("pass-b"),
            role: "admin".to_owned(),
            enabled: true,
            vm_create_quota: 0.0,
        });
        h.usage.log_stream.bump_auth_revision();
        let next_b = tokio::time::timeout(Duration::from_secs(2), body_b.frame())
            .await
            .expect("stream must end promptly on role change");
        assert!(next_b.is_none(), "role-changed session stream must close");
    }

    /// Real PG18 end-to-end parity test: `GatewayLogSink` commits `usage_logs` + `request_attempts`
    /// -> `UsageLogStreamHub` hydrates in batch -> SSE `event: log` row MUST match
    /// `GET /api/panel/usage-logs` `data.logs[0]` field-for-field, including late attempts!
    /// Needs `VM2API_TEST_PG_URL` or `TEST_PG_URL` (skips when unset).
    #[tokio::test]
    async fn usage_logs_stream_pg_row_matches_list_json_field_for_field() {
        let Some(base_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };

        let schema = format!(
            "usage_logs_sse_test_{}_{}",
            std::process::id(),
            crate::jscompat_local::now_ms()
        );
        let (admin_client, admin_conn) = tokio_postgres::connect(&base_url, tokio_postgres::NoTls)
            .await
            .expect("connect pg");
        tokio::spawn(async move {
            let _ = admin_conn.await;
        });
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");

        let sep = if base_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{base_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(scoped_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("run migrations");
        let pool = gateway_store::build_pg_pool(&scoped_url, 4).expect("pg pool");
        let db = vm2_store::pool::Db::from_pool(pool.clone());
        let store = vm2_store::Store::new(
            db,
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        // Seed entity names so `lookup_names` exercises user/key/vm/account hydration.
        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at)
             VALUES ('u-sse-1', 'sse-alice@example.com', 'sse-alice', 'x', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO api_keys (id, name, key, user_id, created_at)
             VALUES ('k-sse-1', 'SSE Test Key', 'sk-sse-test-key-1', 'u-sse-1', '2026-12-19T00:00:00.000Z');
             INSERT INTO accounts (id, email, updated_at)
             VALUES ('acct-sse-1', 'sse-acct@example.com', '2026-12-19T00:00:00.000Z');",
        )
        .await
        .expect("seed entities");

        let usage = Arc::new(UsageDeps::new(store.clone()));
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            Arc::new(MemoryUsers::new()),
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();

        let sink = gateway_store::GatewayLogSink::new(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );
        let stream_for_obs = Arc::clone(&usage.log_stream);
        sink.attach_commit_observer(Arc::new(move |batch| {
            stream_for_obs.notify_committed_ids(batch.request_ids, false, HashMap::new());
        }));

        // Open SSE stream BEFORE committing so we receive the live committed event.
        let res = open_stream(&state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Enqueue usage row + attempt 1 via GatewayLogSink and flush to PG.
        use gateway_store::LogSink as _;
        sink.enqueue_usage(gateway_store::UsageLogRow {
            id: "ul-pg-parity-1".into(),
            request_id: "req-pg-parity-1".into(),
            created_at: "2026-12-19T08:10:00.123Z".into(),
            log_mode: Some("normal".into()),
            method: Some("POST".into()),
            path: Some("/v1/messages".into()),
            protocol: Some("anthropic".into()),
            model: Some("claude-sonnet-4-6".into()),
            requested_model: Some("claude-sonnet-4-6".into()),
            stream: Some(1),
            status: Some(200),
            duration_ms: Some(420),
            api_key_id: Some("k-sse-1".into()),
            user_id: Some("u-sse-1".into()),
            account_id: Some("acct-sse-1".into()),
            final_account_id: Some("acct-sse-1".into()),
            input_tokens: 100,
            output_tokens: 55,
            attempt_count: Some(1),
            final_state: Some("ok".into()),
            total_cost: Some(0.0123),
            actual_cost: Some(0.0123),
            ..gateway_store::UsageLogRow::default()
        });
        sink.enqueue_attempt(gateway_store::RequestAttemptRow {
            request_id: "req-pg-parity-1".into(),
            attempt_no: 1,
            account_id: Some("acct-sse-1".into()),
            model: Some("claude-sonnet-4-6".into()),
            started_at: Some("2026-12-19T08:09:59.500Z".into()),
            completed_at: Some("2026-12-19T08:09:59.910Z".into()),
            upstream_status: Some(200),
            action: Some("ok".into()),
            latency_ms: Some(410),
            ..gateway_store::RequestAttemptRow::default()
        });

        let (u_ok, a_ok, _, errs, committed_ids) = sink.flush_one_batch_with_ids().await;
        assert_eq!((u_ok, a_ok, errs), (1, 1, 0));
        assert_eq!(committed_ids, vec!["req-pg-parity-1".to_owned()]);

        let sse_frame = read_sse_frame(&mut body)
            .await
            .expect("sse committed frame");
        assert_eq!(sse_frame.event.as_deref(), Some("log"));
        let sse_row: Value = serde_json::from_str(sse_frame.data.as_deref().unwrap()).unwrap();

        // Fetch `GET /api/panel/usage-logs` at the exact same point in time and assert field-for-field equality!
        let list_req = Request::builder()
            .method("GET")
            .uri("/api/panel/usage-logs?request_id=req-pg-parity-1")
            .header("x-api-key", "test-master-key")
            .body(Body::empty())
            .unwrap();
        let list_res = crate::app::panel_app(state.clone())
            .oneshot(list_req)
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json: Value =
            serde_json::from_slice(&list_res.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        let list_row = &list_json["data"]["logs"][0];
        assert_eq!(
            &sse_row, list_row,
            "SSE event: log row must match GET /api/panel/usage-logs logs[] field-for-field"
        );
        assert_eq!(sse_row["userName"], "sse-alice");
        assert_eq!(sse_row["keyName"], "SSE Test Key");

        // Now commit a late attempt 2 in a separate PG flush -> SSE must emit updated row matching list again!
        sink.enqueue_attempt(gateway_store::RequestAttemptRow {
            request_id: "req-pg-parity-1".into(),
            attempt_no: 2,
            account_id: Some("acct-sse-1".into()),
            model: Some("claude-sonnet-4-6".into()),
            started_at: Some("2026-12-19T08:09:59.920Z".into()),
            completed_at: Some("2026-12-19T08:10:00.100Z".into()),
            upstream_status: Some(200),
            action: Some("ok".into()),
            latency_ms: Some(150),
            ..gateway_store::RequestAttemptRow::default()
        });
        let (_, a2_ok, _, errs2, ids2) = sink.flush_one_batch_with_ids().await;
        assert_eq!((a2_ok, errs2), (1, 0));
        assert_eq!(ids2, vec!["req-pg-parity-1".to_owned()]);

        let sse_frame2 = read_sse_frame(&mut body).await.expect("late attempt frame");
        let sse_row2: Value = serde_json::from_str(sse_frame2.data.as_deref().unwrap()).unwrap();
        assert_eq!(sse_row2["providerChain"].as_array().unwrap().len(), 2);

        let list_req2 = Request::builder()
            .method("GET")
            .uri("/api/panel/usage-logs?request_id=req-pg-parity-1")
            .header("x-api-key", "test-master-key")
            .body(Body::empty())
            .unwrap();
        let list_res2 = crate::app::panel_app(state)
            .oneshot(list_req2)
            .await
            .unwrap();
        let list_json2: Value =
            serde_json::from_slice(&list_res2.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(
            &sse_row2, &list_json2["data"]["logs"][0],
            "late attempt SSE row must match GET /api/panel/usage-logs logs[] field-for-field"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }
}
