//! 日志 group: the scrolling usage-log page (`/api/panel/usage-logs*`) and the older
//! `/api/panel/request-logs*` surface.
//!
//! Ports `src/lib/admin/panel-routes.mjs:4497-4884` on the PostgreSQL path Node takes in
//! production (`useNativePgView()`), with `UsageLogsView.listBatchAsync`
//! (usage-logs-view.mjs:1724-1895) on top of the F5 raw page (`vm2_store::usage_logs_view`).

use super::RequestMeta;
use crate::auth::{AuthContext, AuthKind, SubjectRecord, resolve_active_subject};
use crate::logview;
use crate::response::{json, ok};
use crate::routes::spec::Method;
use crate::sse::{SseFrame, SseOptions, sse_response};
use crate::state::PanelState;
use crate::usage::{Query, UsageDeps, unavailable, usage_log_filters};
use crate::usage_log_stream::{
    BroadcastItem, CompiledStreamFilter, KeyOwnerCheck, UsageLogStreamEvent, log_remove_sse_frame,
    snapshot_required_409_body, snapshot_required_sse_frame, usage_logs_stream_after,
};
use axum::Extension;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use http::StatusCode;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::broadcast;
use vm2_store::usage_logs_view::{Filters, SessionFilter, UsageLogsView};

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

/// Explicit SSE handshake degradation when a session filter's alias set exceeds the per-connection
/// SSE budget. Returns HTTP 503 (`Retry-After: 60`) with `code: "session_filter_too_large"` so
/// the panel frontend (#4669) switches cleanly to list polling with a 60s re-probe interval instead
/// of entering a 1s HTTP 409 retry loop.
fn session_filter_too_large_503() -> Response {
    let mut res = json(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "ok": false,
            "code": "session_filter_too_large",
            "error": {
                "code": "session_filter_too_large",
                "message": "session filter alias set exceeds live stream budget; fall back to polling",
            },
        }),
    );
    res.headers_mut().insert(
        http::header::RETRY_AFTER,
        http::HeaderValue::from_static("60"),
    );
    res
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

async fn session_still_valid(state: &PanelState, auth: &AuthContext) -> bool {
    if auth.kind != AuthKind::Session {
        return true;
    }
    let now = state.now();
    let Some(verified) = state
        .sessions
        .verify_readonly_with_subject(&auth.token, now)
        .await
    else {
        return false;
    };
    let session = verified.session;
    let rec = match verified.subject {
        crate::store::SessionUserLookup::Loaded(r) => r,
        crate::store::SessionUserLookup::NotLoaded => {
            let Ok(r) = state.users.get_by_username(&session.user).await else {
                return false;
            };
            r.as_ref().map(crate::store::SessionSubjectRow::from)
        }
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
    let current_role = state.resolve_role(&subject.role);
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

    let after = usage_logs_stream_after(&meta.search, meta.headers.get_or_empty("last-event-id"));
    let now = state.now();
    // For cursorless (`after = None`) handshakes, snapshot live in-flight entries immediately
    // before AND after `subscribe(None, now)` (with zero `.await` in between) so requests visible
    // in the initial snapshot — including those completing concurrently during handshake — are
    // tracked in `sent_inflight_ids` and emit `log_remove` if their terminal state is filtered out.
    let pre_live_inflight = if after.is_none() {
        d.live.snapshot_inflight(now)
    } else {
        Vec::new()
    };
    let mut sub = match d.log_stream.subscribe(after.as_deref(), now) {
        Ok(s) => s,
        Err(snapshot) => {
            return json(StatusCode::CONFLICT, &snapshot_required_409_body(&snapshot));
        }
    };
    let post_live_inflight = if after.is_none() {
        d.live.snapshot_inflight(now)
    } else {
        Vec::new()
    };
    let mut handshake_inflight: Vec<UsageLogStreamEvent> = Vec::new();
    if after.is_none() {
        let mut seen_pre: std::collections::HashMap<String, Value> =
            std::collections::HashMap::with_capacity(pre_live_inflight.len());
        for raw in pre_live_inflight {
            if let Some(ev) = live_raw_to_handshake_event(&raw, now) {
                seen_pre.insert(ev.request_id.clone(), raw);
                handshake_inflight.push(ev);
            }
        }
        for raw in post_live_inflight {
            let id = raw
                .get("request_id")
                .filter(|v| vm2_store::jscompat_local::truthy(v))
                .map(vm2_store::jscompat_local::to_js_string)
                .unwrap_or_default();
            if !id.is_empty() && seen_pre.get(&id) == Some(&raw) {
                continue;
            }
            if let Some(ev) = live_raw_to_handshake_event(&raw, now) {
                handshake_inflight.push(ev);
            }
        }
    }

    // Register stream ticket BEFORE any `.await` (e.g. PG session/owner lookup) so `close_all()`
    // during shutdown/handover is never missed while awaiting PG.
    let mut ticket = state.streams.register();
    let is_session = auth.kind == AuthKind::Session;

    let alias_max_entries = d.log_stream.config().session_alias_max_entries;
    let alias_max_bytes = d.log_stream.config().session_alias_max_bytes;
    let initial_sessions = SessionFilter::from_filters(&filters);
    let sessions = if initial_sessions.active() {
        let view = d.store.usage_logs_view(Some(muted.clone()));
        let sess_fut =
            session_context_bounded(&d, &view, &filters, now, alias_max_entries, alias_max_bytes);
        let sess_res = if is_session {
            tokio::select! {
                biased;
                _ = ticket.closed() => {
                    return json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &json!({ "ok": false, "error": { "code": "stream_closed", "message": "stream closed" } }),
                    );
                }
                changed = sub.auth_rev_rx.changed() => {
                    if changed.is_err() || !session_still_valid(&state, &auth).await {
                        return crate::auth::missing_credentials();
                    }
                    session_context_bounded(
                        &d,
                        &view,
                        &filters,
                        now,
                        alias_max_entries,
                        alias_max_bytes,
                    )
                    .await
                }
                res = sess_fut => res,
            }
        } else {
            tokio::select! {
                biased;
                _ = ticket.closed() => {
                    return json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &json!({ "ok": false, "error": { "code": "stream_closed", "message": "stream closed" } }),
                    );
                }
                res = sess_fut => res,
            }
        };
        match sess_res {
            Ok(Some(resolved)) => resolved,
            Ok(None) => {
                tracing::warn!(
                    max_entries = alias_max_entries,
                    max_bytes = alias_max_bytes,
                    "usage-logs SSE initial session alias cap exceeded; degrading to 503 polling"
                );
                d.log_stream
                    .metrics()
                    .session_alias_overflows
                    .fetch_add(1, Ordering::Relaxed);
                return session_filter_too_large_503();
            }
            Err(e) => return store_failed(&e),
        }
    } else {
        initial_sessions
    };
    let mut filter = CompiledStreamFilter::compile_with_sessions_and_limits(
        &filters,
        &muted,
        &sessions,
        alias_max_entries,
        alias_max_bytes,
    );

    // Re-evaluate authoritative `api_keys` ownership (for tenant isolation) AND current `keyName`
    // display names (so renamed/deleted keys on replay match `GET /api/panel/usage-logs`) in ONE
    // batched PG query. Fail closed on ANY error whenever tenant ownership verification is needed.
    let mut owner_check_key_ids: Vec<String> = Vec::new();
    let mut all_replay_key_ids: Vec<String> = Vec::new();
    let has_handshake_or_replay =
        !sub.replay.is_empty() || !sub.prior_inflight.is_empty() || !handshake_inflight.is_empty();
    if filter.owner_user_id.is_some() && has_handshake_or_replay {
        for ev in sub
            .replay
            .iter()
            .chain(sub.prior_inflight.iter())
            .map(|p| p.event.as_ref())
            .chain(handshake_inflight.iter())
        {
            if !filter.is_directly_owned(ev) {
                if let Some(kid) = ev.api_key_id() {
                    if !owner_check_key_ids.contains(&kid) {
                        owner_check_key_ids.push(kid.clone());
                    }
                    if !all_replay_key_ids.contains(&kid) {
                        all_replay_key_ids.push(kid);
                    }
                }
            }
        }
    }
    for ev in &sub.replay {
        if let Some(kid) = ev.event.api_key_id() {
            if !all_replay_key_ids.contains(&kid) {
                all_replay_key_ids.push(kid);
            }
        }
    }
    let (replay_owners, replay_key_names) = if !all_replay_key_ids.is_empty() {
        let view = d.store.usage_logs_view(None);
        let lookup_fut = view.lookup_api_key_states(&all_replay_key_ids);
        let lookup_res = if is_session {
            tokio::select! {
                biased;
                _ = ticket.closed() => {
                    return json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &json!({ "ok": false, "error": { "code": "stream_closed", "message": "stream closed" } }),
                    );
                }
                changed = sub.auth_rev_rx.changed() => {
                    if changed.is_err() || !session_still_valid(&state, &auth).await {
                        return crate::auth::missing_credentials();
                    }
                    d.store
                        .usage_logs_view(None)
                        .lookup_api_key_states(&all_replay_key_ids)
                        .await
                }
                res = lookup_fut => res,
            }
        } else {
            tokio::select! {
                biased;
                _ = ticket.closed() => {
                    return json(
                        StatusCode::SERVICE_UNAVAILABLE,
                        &json!({ "ok": false, "error": { "code": "stream_closed", "message": "stream closed" } }),
                    );
                }
                res = lookup_fut => res,
            }
        };
        match lookup_res {
            Ok(states) => (Some(states.owners), Some(states.names)),
            Err(e) => {
                if !owner_check_key_ids.is_empty() {
                    tracing::warn!(
                        error = %e,
                        keys = owner_check_key_ids.len(),
                        "usage-logs SSE replay key-owner lookup failed; failing closed"
                    );
                    return store_failed(&e);
                }
                tracing::warn!(
                    error = %e,
                    keys = all_replay_key_ids.len(),
                    "usage-logs SSE replay key-name refresh failed; keeping publish-time keyName"
                );
                (
                    filter
                        .owner_user_id
                        .is_some()
                        .then(std::collections::HashMap::new),
                    None,
                )
            }
        }
    } else if filter.owner_user_id.is_some() && has_handshake_or_replay {
        (Some(std::collections::HashMap::new()), None)
    } else {
        (None, None)
    };

    if is_session && !session_still_valid(&state, &auth).await {
        return crate::auth::missing_credentials();
    }

    const MAX_TRACKED_INFLIGHT_PER_SUB: usize = 4_096;
    let mut sent_inflight_ids: indexmap::IndexSet<String> = indexmap::IndexSet::new();
    let mut replay_done = false;
    let replay_owner_check = match replay_owners.as_ref() {
        Some(map) => KeyOwnerCheck::Authoritative(map),
        None if filter.owner_user_id.is_some() => KeyOwnerCheck::FailClosed,
        None => KeyOwnerCheck::PublishTime,
    };
    if filter.session_filter_active() {
        for ev in sub
            .prior_inflight
            .iter()
            .map(|p| p.event.as_ref())
            .chain(handshake_inflight.iter())
            .chain(sub.replay.iter().map(|p| p.event.as_ref()))
        {
            if !filter.learn_session_if_owned(ev, replay_owner_check) {
                let (entries, bytes) = filter.session_alias_stats();
                let (max_entries, max_bytes) = filter.session_alias_limits();
                tracing::warn!(
                    entries,
                    bytes,
                    max_entries,
                    max_bytes,
                    "usage-logs SSE replay session alias cap exceeded; degrading to 503 polling"
                );
                d.log_stream
                    .metrics()
                    .session_alias_overflows
                    .fetch_add(1, Ordering::Relaxed);
                return session_filter_too_large_503();
            }
        }
    }
    let mut replay_frames: VecDeque<SseFrame> = VecDeque::new();
    for ev in sub
        .prior_inflight
        .iter()
        .map(|p| p.event.as_ref())
        .chain(handshake_inflight.iter())
    {
        if filter.matches(ev, replay_owner_check) && !ev.request_id.is_empty() {
            if !sent_inflight_ids.contains(&ev.request_id)
                && sent_inflight_ids.len() >= MAX_TRACKED_INFLIGHT_PER_SUB
            {
                if after.is_some() {
                    d.log_stream
                        .metrics()
                        .conflict_409
                        .fetch_add(1, Ordering::Relaxed);
                    let snap = crate::sse::SnapshotRequired {
                        message: "in-flight tracking capacity exceeded during resume".to_owned(),
                        current_epoch: d.log_stream.current_epoch(),
                        oldest_seq: 0,
                        latest_seq: 0,
                    };
                    return json(StatusCode::CONFLICT, &snapshot_required_409_body(&snap));
                }
                replay_frames.push_back(snapshot_required_sse_frame());
                replay_done = true;
                break;
            }
            sent_inflight_ids.insert(ev.request_id.clone());
        }
    }

    let mut last_sent_seq: u64 = 0;
    if !replay_done {
        for ev in sub.replay {
            last_sent_seq = last_sent_seq.max(ev.seq);
            let matched = filter.matches(&ev.event, replay_owner_check);
            if matched {
                if ev.event.in_flight {
                    if !ev.event.request_id.is_empty() {
                        if !sent_inflight_ids.contains(&ev.event.request_id)
                            && sent_inflight_ids.len() >= MAX_TRACKED_INFLIGHT_PER_SUB
                        {
                            replay_frames.push_back(snapshot_required_sse_frame());
                            replay_done = true;
                            break;
                        }
                        sent_inflight_ids.insert(ev.event.request_id.clone());
                    }
                } else if !ev.event.request_id.is_empty() {
                    sent_inflight_ids.shift_remove(&ev.event.request_id);
                }
                replay_frames.push_back(ev.to_sse_frame_with_key_names(replay_key_names.as_ref()));
            } else if !ev.event.in_flight
                && !ev.event.request_id.is_empty()
                && sent_inflight_ids.shift_remove(&ev.event.request_id)
            {
                replay_frames.push_back(log_remove_sse_frame(&ev.cursor, &ev.event.request_id));
            }
        }
    }

    let metrics = Arc::clone(d.log_stream.metrics());
    let timeout_metrics = Arc::clone(&metrics);
    let send_timeout = d.log_stream.send_timeout();
    let auth_interval = d.log_stream.auth_recheck_interval();
    let heartbeat = Duration::from_millis(state.stream_ping_ms);

    // For session-authenticated streams, run an independent revocation watcher that interrupts
    // replay, idle waits, AND blocked slow sends immediately using read-only verification.
    let (abort_rx_for_sse, abort_rx_for_stream, done_tx) = if is_session {
        let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let watch_state = state.clone();
        let watch_auth = auth.clone();
        let mut watch_rev = sub.auth_rev_rx;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + auth_interval,
                auth_interval,
            );
            loop {
                tokio::select! {
                    biased;
                    _ = &mut done_rx => break,
                    changed = watch_rev.changed() => {
                        if changed.is_err() || !session_still_valid(&watch_state, &watch_auth).await {
                            let _ = abort_tx.send(true);
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        if !session_still_valid(&watch_state, &watch_auth).await {
                            let _ = abort_tx.send(true);
                            break;
                        }
                    }
                }
            }
        });
        (Some(abort_rx.clone()), Some(abort_rx), Some(done_tx))
    } else {
        (None, None, None)
    };

    let stream_state = StreamLoopState {
        usage: d,
        filter,
        replay: replay_frames,
        sent_inflight_ids,
        rx: sub.rx,
        abort_rx: abort_rx_for_stream,
        last_sent_seq,
        done: replay_done,
        metrics,
        _done_tx: done_tx,
        _guard: sub.guard,
    };

    let frames = futures_util::stream::unfold(stream_state, |mut st| async move {
        if st.abort_rx.as_ref().is_some_and(|r| *r.borrow()) {
            return None;
        }
        if let Some(frame) = st.replay.pop_front() {
            return Some((frame, st));
        }
        if st.done {
            return None;
        }
        loop {
            if st.abort_rx.as_ref().is_some_and(|r| *r.borrow()) {
                return None;
            }
            let msg = if let Some(ref mut abort_rx) = st.abort_rx {
                tokio::select! {
                    biased;
                    changed = abort_rx.changed() => {
                        if changed.is_err() || *abort_rx.borrow_and_update() {
                            return None;
                        }
                        continue;
                    }
                    msg = st.rx.recv() => msg,
                }
            } else {
                st.rx.recv().await
            };
            match msg {
                Ok(BroadcastItem::Event(ev)) => {
                    if ev.seq <= st.last_sent_seq {
                        continue;
                    }
                    st.last_sent_seq = ev.seq;
                    let matched =
                        match evaluate_live_event_match(&st.usage, &mut st.filter, &ev).await {
                            LiveMatchOutcome::Matched => true,
                            LiveMatchOutcome::NotMatched => false,
                            LiveMatchOutcome::SnapshotRequired => {
                                st.done = true;
                                return Some((snapshot_required_sse_frame(), st));
                            }
                            LiveMatchOutcome::Disconnect => return None,
                        };
                    if matched {
                        if ev.event.in_flight {
                            if !ev.event.request_id.is_empty() {
                                if !st.sent_inflight_ids.contains(&ev.event.request_id)
                                    && st.sent_inflight_ids.len() >= MAX_TRACKED_INFLIGHT_PER_SUB
                                {
                                    st.done = true;
                                    return Some((snapshot_required_sse_frame(), st));
                                }
                                st.sent_inflight_ids.insert(ev.event.request_id.clone());
                            }
                        } else if !ev.event.request_id.is_empty() {
                            st.sent_inflight_ids.shift_remove(&ev.event.request_id);
                        }
                        return Some((ev.to_sse_frame(), st));
                    } else if !ev.event.in_flight
                        && !ev.event.request_id.is_empty()
                        && st.sent_inflight_ids.shift_remove(&ev.event.request_id)
                    {
                        return Some((log_remove_sse_frame(&ev.cursor, &ev.event.request_id), st));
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
            abort_rx: abort_rx_for_sse,
        },
    )
}

fn live_raw_to_handshake_event(raw: &Value, now_ms: i64) -> Option<UsageLogStreamEvent> {
    let normalized = crate::live_logs::normalize_live_raw_entry(raw, now_ms);
    let request_id = normalized
        .get("request_id")
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .map(vm2_store::jscompat_local::to_js_string)
        .unwrap_or_default();
    if request_id.is_empty() {
        return None;
    }
    let created_at_ms = normalized
        .get("created_at")
        .and_then(|v| {
            vm2_store::jscompat_local::parse_date_ms(&vm2_store::jscompat_local::to_js_string(v))
        })
        .unwrap_or(now_ms);
    let row_id = normalized
        .get("id")
        .filter(|v| vm2_store::jscompat_local::truthy(v))
        .map(vm2_store::jscompat_local::to_js_string)
        .unwrap_or_else(|| format!("live_{request_id}"));
    Some(UsageLogStreamEvent {
        request_id,
        version: 0,
        in_flight: true,
        created_at_ms,
        row_id,
        raw_row: Arc::new(normalized),
        api_key_owner: None,
        published_key_name: None,
        projected_json: Arc::new(String::new()),
        approx_bytes: 0,
    })
}

enum LiveMatchOutcome {
    Matched,
    NotMatched,
    SnapshotRequired,
    Disconnect,
}

async fn evaluate_live_event_match(
    usage: &UsageDeps,
    filter: &mut CompiledStreamFilter,
    ev: &crate::usage_log_stream::PublishedLogEvent,
) -> LiveMatchOutcome {
    let check_owned_and_match = |usage: &UsageDeps,
                                 filter: &mut CompiledStreamFilter,
                                 ev: &crate::usage_log_stream::PublishedLogEvent,
                                 check: KeyOwnerCheck<'_>| {
        if !filter.learn_session_if_owned(&ev.event, check) {
            let (entries, bytes) = filter.session_alias_stats();
            let (max_entries, max_bytes) = filter.session_alias_limits();
            tracing::warn!(
                entries,
                bytes,
                max_entries,
                max_bytes,
                "usage-logs SSE live session alias cap exceeded; emitting snapshot_required and closing"
            );
            usage
                .log_stream
                .metrics()
                .session_alias_overflows
                .fetch_add(1, Ordering::Relaxed);
            return LiveMatchOutcome::SnapshotRequired;
        }
        if filter.matches(&ev.event, check) {
            LiveMatchOutcome::Matched
        } else {
            LiveMatchOutcome::NotMatched
        }
    };

    if filter.owner_user_id.is_some()
        && usage.log_stream.needs_key_owner_recheck(&ev.epoch, ev.seq)
        && !filter.is_directly_owned(&ev.event)
    {
        if let Some(kid) = ev.event.api_key_id() {
            match usage
                .store
                .usage_logs_view(None)
                .lookup_api_key_owners(&[kid])
                .await
            {
                Ok(map) => {
                    let check = KeyOwnerCheck::Authoritative(&map);
                    return check_owned_and_match(usage, filter, ev, check);
                }
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "usage-logs SSE live key-owner recheck failed; failing closed and disconnecting"
                    );
                    return LiveMatchOutcome::Disconnect;
                }
            }
        }
    }
    check_owned_and_match(usage, filter, ev, KeyOwnerCheck::PublishTime)
}

async fn session_context_bounded(
    d: &UsageDeps,
    view: &UsageLogsView,
    filters: &Filters,
    now: i64,
    max_entries: usize,
    max_bytes: usize,
) -> vm2_store::Result<Option<SessionFilter>> {
    let owner = filters
        .get("owner_user_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let live = if SessionFilter::from_filters(filters).active() {
        d.live.list_live_and_recent(usize::MAX, true, now)
    } else {
        Vec::new()
    };
    let (sessions, keys) = tokio::join!(
        view.resolve_sessions_bounded(filters, max_entries, max_bytes),
        async {
            match owner {
                Some(o) if !live.is_empty() => crate::handlers::usage_logs::owner_key_ids(d, o)
                    .await
                    .into_iter()
                    .collect(),
                _ => HashSet::new(),
            }
        }
    );
    let Some(mut sessions) = sessions? else {
        return Ok(None);
    };
    if sessions.active() {
        for row in &live {
            if crate::live_logs::entry_belongs_to_owner(row, owner, &keys)
                && !sessions.learn_bounded(row, max_entries, max_bytes)
            {
                return Ok(None);
            }
        }
    }
    Ok(Some(sessions))
}

struct StreamLoopState {
    usage: Arc<UsageDeps>,
    filter: CompiledStreamFilter,
    replay: VecDeque<SseFrame>,
    sent_inflight_ids: indexmap::IndexSet<String>,
    rx: broadcast::Receiver<BroadcastItem>,
    abort_rx: Option<tokio::sync::watch::Receiver<bool>>,
    last_sent_seq: u64,
    done: bool,
    metrics: Arc<crate::usage_log_stream::UsageLogStreamMetrics>,
    _done_tx: Option<tokio::sync::oneshot::Sender<()>>,
    _guard: crate::usage_log_stream::SubscriberGuard,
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
mod stream_tests {
    use crate::config::{Env, PanelConfig};
    use crate::logview;
    use crate::session::NewSession;
    use crate::state::{PanelState, PanelStateBuilder};
    use crate::store::{MemorySessions, MemorySettings, MemoryUsers, PanelUserRecord};
    use crate::usage::UsageDeps;
    use crate::usage_log_stream::{
        CompiledStreamFilter, KeyOwnerCheck, PublishSource, UsageLogStreamConfig,
    };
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

        // `jsonb` rejects `\u0000` and lone surrogates that serde_json accepts; such a record
        // must still surface its tool continuations.
        let c = pool.get().await.expect("pg client");
        for (id, noise) in [("plain", "x"), ("nul", r"x\u0000y")] {
            let record = format!(
                r#"{{"body":"{noise}","hop_meta":{{"tool_continuations":[{{"request_id":"{id}-next","tools":["bash"]}}]}}}}"#
            );
            c.execute(
                "INSERT INTO request_log_debug (request_id, ts, record_json) VALUES ($1, 'now', $2)",
                &[&id, &record],
            )
            .await
            .expect("seed debug record");
        }
        let continuations = crate::logview::load_tool_continuations(
            &store,
            &[
                json!({"request_id": "plain", "via": "craggemini"}),
                json!({"request_id": "nul", "via": "craggemini"}),
            ],
        )
        .await;
        for id in ["plain", "nul"] {
            assert_eq!(
                continuations
                    .get(id)
                    .map(|list| list[0]["requestId"].clone()),
                Some(json!(format!("{id}-next"))),
                "tool continuations lost for {id}"
            );
        }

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

    #[tokio::test]
    async fn p0_replay_owner_lookup_error_fails_closed() {
        // Harness PG pool points to unreachable postgres://localhost/unused -> lookup_api_key_owners errors.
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

        let ev1 = publish_committed_row(
            &h.usage,
            json!({
                "id": "log-p0-1",
                "request_id": "req-p0-1",
                "created_at": "2026-12-19T08:20:01.000Z",
                "user_id": null,
                "api_key_id": "key-a",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-a"),
            now,
        )
        .unwrap();
        publish_committed_row(
            &h.usage,
            json!({
                "id": "log-p0-2",
                "request_id": "req-p0-2",
                "created_at": "2026-12-19T08:20:02.000Z",
                "user_id": null,
                "api_key_id": "key-a",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-a"),
            now + 1,
        )
        .unwrap();

        // Resume after ev1 when PG owner lookup fails: MUST fail closed (no log rows leaked).
        let res = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={}", ev1.cursor),
            Some(&tok_a),
            None,
        )
        .await;
        if res.status() == StatusCode::OK {
            let mut body = res.into_body();
            let mut leaked = Vec::new();
            while let Ok(Some(Ok(frame))) =
                tokio::time::timeout(Duration::from_millis(200), body.frame()).await
            {
                if let Ok(bytes) = frame.into_data() {
                    let s = std::str::from_utf8(&bytes).unwrap_or("");
                    if s.contains("event: log") {
                        leaked.push(s.to_owned());
                    }
                }
            }
            assert!(
                leaked.is_empty(),
                "owner lookup error MUST fail closed and emit 0 log frames, leaked: {leaked:?}"
            );
        } else {
            assert!(
                res.status().is_server_error(),
                "expected 5xx fail-closed status, got {}",
                res.status()
            );
        }
    }

    #[tokio::test]
    async fn p0_pg_key_transfer_and_deletion_block_replay_inflight_and_live() {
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
            "usage_logs_p0_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );

        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at)
             VALUES
               ('u-a', 'alice@example.com', 'alice', 'x', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
               ('u-b', 'bob@example.com', 'bob', 'x', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO api_keys (id, name, key, user_id, created_at)
             VALUES
               ('key-transfer', 'Transfer Key', 'sk-transfer-1', 'u-a', '2026-12-19T00:00:00.000Z'),
               ('key-delete', 'Delete Key', 'sk-delete-1', 'u-a', '2026-12-19T00:00:00.000Z');",
        )
        .await
        .expect("seed users and keys");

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
        let usage = Arc::new(UsageDeps::new(store.clone()));
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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
        let tok_b = state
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

        // Open initial streams for A and B.
        let res_a = open_stream(&state, "/api/panel/usage-logs/stream", Some(&tok_a), None).await;
        assert_eq!(res_a.status(), StatusCode::OK);
        let mut body_a = res_a.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a).await.unwrap().raw,
            ": connected\n\n"
        );
        let res_b = open_stream(&state, "/api/panel/usage-logs/stream", Some(&tok_b), None).await;
        assert_eq!(res_b.status(), StatusCode::OK);
        let mut body_b = res_b.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b).await.unwrap().raw,
            ": connected\n\n"
        );

        let anchor_epoch = usage.log_stream.current_epoch();
        // Insert initial committed rows (user_id IS NULL; only visible via api_key_id) while A owns both keys.
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, user_id, api_key_id, model, status)
             VALUES
               ('ul-pre-1', 'req-pre-transfer', '2026-12-19T08:30:01.000Z', NULL, 'key-transfer', 'claude-sonnet-4-6', 200),
               ('ul-pre-2', 'req-pre-delete', '2026-12-19T08:30:02.000Z', NULL, 'key-delete', 'claude-sonnet-4-6', 200);",
        )
        .await
        .expect("insert pre rows");
        usage.log_stream.notify_committed_ids(
            vec!["req-pre-transfer".into(), "req-pre-delete".into()],
            false,
            HashMap::new(),
        );
        usage.log_stream.flush_pending().await;

        let fa1 = read_sse_frame(&mut body_a).await.expect("a pre 1");
        let fa2 = read_sse_frame(&mut body_a).await.expect("a pre 2");
        assert!(fa1.data.as_deref().unwrap().contains("req-pre-transfer"));
        assert!(fa2.data.as_deref().unwrap().contains("req-pre-delete"));

        // Now transfer `key-transfer` from A -> B, and soft-delete `key-delete`.
        c.batch_execute(
            "UPDATE api_keys SET user_id = 'u-b' WHERE id = 'key-transfer';
             UPDATE api_keys SET deleted_at = '2026-12-19T08:31:00.000Z' WHERE id = 'key-delete';",
        )
        .await
        .expect("transfer & delete keys");

        // 1. Replay path: A resumes from `<epoch>:0`; MUST NOT receive either pre-transfer/pre-delete row.
        let res_a_replay = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={anchor_epoch}:0"),
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_a_replay.status(), StatusCode::OK);
        let mut body_a_replay = res_a_replay.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a_replay).await.unwrap().raw,
            ": connected\n\n"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(200), body_a_replay.frame())
                .await
                .is_err(),
            "A must NOT receive replayed rows for transferred or deleted keys"
        );

        // B resumes from `<epoch>:0`: SHOULD receive `req-pre-transfer`, NOT `req-pre-delete`.
        let res_b_replay = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={anchor_epoch}:0"),
            Some(&tok_b),
            None,
        )
        .await;
        assert_eq!(res_b_replay.status(), StatusCode::OK);
        let mut body_b_replay = res_b_replay.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b_replay).await.unwrap().raw,
            ": connected\n\n"
        );
        let fb_rep = read_sse_frame(&mut body_b_replay).await.expect("b replay");
        assert!(fb_rep.data.as_deref().unwrap().contains("req-pre-transfer"));
        assert!(
            tokio::time::timeout(Duration::from_millis(150), body_b_replay.frame())
                .await
                .is_err(),
            "B must NOT receive deleted key's row"
        );

        // 2. Live committed path: new rows for both keys.
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, user_id, api_key_id, model, status)
             VALUES
               ('ul-post-1', 'req-post-transfer', '2026-12-19T08:32:01.000Z', NULL, 'key-transfer', 'claude-sonnet-4-6', 200),
               ('ul-post-2', 'req-post-delete', '2026-12-19T08:32:02.000Z', NULL, 'key-delete', 'claude-sonnet-4-6', 200);",
        )
        .await
        .expect("insert post rows");
        usage.log_stream.notify_committed_ids(
            vec!["req-post-transfer".into(), "req-post-delete".into()],
            false,
            HashMap::new(),
        );
        // 3. In-flight path for both keys.
        usage.log_stream.notify_inflight(
            "req-inflight-transfer".into(),
            json!({
                "request_id": "req-inflight-transfer",
                "in_flight": true,
                "user_id": null,
                "api_key_id": "key-transfer",
                "model": "claude-sonnet-4-6",
                "created_at": "2026-12-19T08:32:03.000Z"
            }),
            now + 100,
        );
        usage.log_stream.notify_inflight(
            "req-inflight-delete".into(),
            json!({
                "request_id": "req-inflight-delete",
                "in_flight": true,
                "user_id": null,
                "api_key_id": "key-delete",
                "model": "claude-sonnet-4-6",
                "created_at": "2026-12-19T08:32:04.000Z"
            }),
            now + 101,
        );
        // 4. LiveRecent (Redis-recent) path for both keys.
        usage.log_stream.notify_live_recent(
            "req-recent-transfer".into(),
            json!({
                "request_id": "req-recent-transfer",
                "in_flight": false,
                "user_id": null,
                "api_key_id": "key-transfer",
                "model": "claude-sonnet-4-6",
                "status": 200,
                "created_at": "2026-12-19T08:32:05.000Z"
            }),
            now + 102,
        );
        usage.log_stream.notify_live_recent(
            "req-recent-delete".into(),
            json!({
                "request_id": "req-recent-delete",
                "in_flight": false,
                "user_id": null,
                "api_key_id": "key-delete",
                "model": "claude-sonnet-4-6",
                "status": 200,
                "created_at": "2026-12-19T08:32:06.000Z"
            }),
            now + 103,
        );
        usage.log_stream.flush_pending().await;

        // A MUST receive ZERO frames across committed, inflight, and live-recent paths!
        assert!(
            tokio::time::timeout(Duration::from_millis(250), body_a.frame())
                .await
                .is_err(),
            "A must NOT receive any new committed/inflight/recent frames for transferred or deleted keys"
        );

        // B MUST receive all 3 transferred-key events (inflight, recent, committed) and 0 deleted-key events.
        let mut b_ids = Vec::new();
        while let Ok(Some(Ok(frame))) =
            tokio::time::timeout(Duration::from_millis(250), body_b.frame()).await
        {
            if let Ok(bytes) = frame.into_data() {
                let s = std::str::from_utf8(&bytes).unwrap_or("");
                if let Some(data_line) = s.lines().find_map(|l| l.strip_prefix("data: ")) {
                    if let Ok(v) = serde_json::from_str::<Value>(data_line) {
                        if let Some(id) = v["requestId"].as_str() {
                            b_ids.push(id.to_owned());
                        }
                    }
                }
            }
        }
        assert!(
            b_ids.contains(&"req-post-transfer".to_owned())
                && b_ids.contains(&"req-inflight-transfer".to_owned())
                && b_ids.contains(&"req-recent-transfer".to_owned()),
            "B should receive all transferred-key events, got: {b_ids:?}"
        );
        assert!(
            !b_ids.iter().any(|id| id.contains("delete")),
            "B must NOT receive deleted-key events, got: {b_ids:?}"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_1_stream_auth_recheck_does_not_renew_session_and_interrupts_replay_and_slow_send() {
        use std::sync::atomic::{AtomicI64, Ordering};

        // Part A: Read-only auth recheck MUST NOT extend session expiration (sliding renewal).
        let clock_ms = Arc::new(AtomicI64::new(1_700_000_000_000));
        let clock_fn = {
            let c = Arc::clone(&clock_ms);
            Arc::new(move || c.load(Ordering::SeqCst))
        };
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
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                auth_recheck_interval: Duration::from_millis(25),
                send_timeout: Duration::from_secs(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .clock(clock_fn)
        .usage(Arc::clone(&usage))
        .build();

        let t0 = clock_ms.load(Ordering::SeqCst);
        // Full 7-day TTL so initial HTTP handshake at t0 does NOT renew (`remaining == SESSION_TTL_MS >= TTL/2`),
        // then advancing by 4 days puts it inside the sliding-renewal window (`remaining == 3 days < TTL/2`).
        let ttl = crate::session::SESSION_TTL_MS;
        let tok = state
            .sessions
            .create(
                "alice",
                Some(ttl),
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-a")),
                    ..Default::default()
                },
                t0,
            )
            .await;

        let res = open_stream(&state, "/api/panel/usage-logs/stream", Some(&tok), None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Advance clock by 4 days (inside renewal window) and let several background auth ticks run.
        clock_ms.store(t0 + (ttl * 4 / 7), Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Now advance past the original 7-day expiry: if stream auth recheck renewed the session, it would stay alive!
        clock_ms.store(t0 + ttl + 5_000, Ordering::SeqCst);
        let end = tokio::time::timeout(Duration::from_millis(500), body.frame())
            .await
            .expect("stream must close once original session TTL expires (not auto-renewed!)");
        assert!(
            end.is_none(),
            "expected stream EOF after original session TTL expired, got {end:?}"
        );

        // Part B: Revocation MUST interrupt an in-progress replay AND a stalled slow send promptly (< 1s, not 10s send_timeout).
        let t1 = clock_ms.load(Ordering::SeqCst);
        let tok2 = state
            .sessions
            .create(
                "alice",
                Some(300_000),
                NewSession {
                    role: Some("user".into()),
                    user_id: Some(json!("u-a")),
                    ..Default::default()
                },
                t1,
            )
            .await;

        let epoch = usage.log_stream.current_epoch();
        for i in 1..=200 {
            publish_committed_row(
                &usage,
                json!({
                    "id": format!("rep-{i}"),
                    "request_id": format!("req-rep-{i}"),
                    "created_at": format!("2026-12-19T08:40:{:02}.{:03}Z", (i / 1000) % 60, i % 1000),
                    "user_id": "u-a",
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                t1 + i,
            );
        }

        // Open replay stream (`?after=<epoch>:0`) which queues 200 replay frames, exceeding the 64-frame SSE channel
        // so the sender task blocks in slow-send while replay still has >130 frames left.
        let res2 = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:0"),
            Some(&tok2),
            None,
        )
        .await;
        assert_eq!(res2.status(), StatusCode::OK);
        let mut body2 = res2.into_body();
        assert_eq!(
            read_sse_frame(&mut body2).await.unwrap().raw,
            ": connected\n\n"
        );
        // Let the producer fill the SSE channel buffer and block on send_sse_bytes.
        tokio::time::sleep(Duration::from_millis(60)).await;

        // Revoke session and notify auth revision while producer is blocked in replay/slow-send.
        let revoked_at = Instant::now();
        assert!(state.sessions.revoke(&tok2).await);
        usage.log_stream.bump_auth_revision();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Drain whatever arrives after revocation: stream MUST terminate quickly and NOT deliver all 200 frames!
        let mut received_after_revoke = 0usize;
        loop {
            let next = tokio::time::timeout(Duration::from_secs(2), body2.frame())
                .await
                .expect("stream must terminate promptly on revocation (not wait 10s send_timeout)");
            match next {
                Some(Ok(_)) => received_after_revoke += 1,
                Some(Err(_)) | None => break,
            }
        }
        assert!(
            revoked_at.elapsed() < Duration::from_secs(2),
            "revocation took too long: {:?}",
            revoked_at.elapsed()
        );
        assert!(
            received_after_revoke == 0,
            "revoked session must receive 0 buffered/replayed frames after revocation, got {received_after_revoke}"
        );
    }

    #[tokio::test]
    async fn p2_3_hub_drop_terminates_worker_without_arc_leak() {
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
        let live = Arc::new(crate::live_logs::LiveLogs::new());
        let hub = crate::usage_log_stream::UsageLogStreamHub::new(
            store,
            live,
            UsageLogStreamConfig::default(),
        );
        let weak = Arc::downgrade(&hub);
        drop(hub);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            weak.strong_count(),
            0,
            "dropping UsageLogStreamHub must terminate its worker task without self-sender Arc cycle leak"
        );
    }

    #[tokio::test]
    async fn p2_3_close_all_during_replay_pg_wait_does_not_leak_stream() {
        // Point PG pool to a non-routable / silent TCP socket that accepts but stalls PG startup
        // so lookup_api_key_owners genuinely awaits while close_all() fires.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind blackhole tcp");
        let addr = listener.local_addr().unwrap();
        let _accept_task = tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(30)).await;
                drop(sock);
            }
        });

        let pool = gateway_store::build_pg_pool(
            &format!("postgres://vm2api:test@127.0.0.1:{}/vm2api", addr.port()),
            1,
        )
        .expect("pool");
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
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let usage = Arc::new(UsageDeps::new(store));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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

        let ev1 = publish_committed_row(
            &usage,
            json!({
                "id": "log-c1",
                "request_id": "req-c1",
                "created_at": "2026-12-19T08:50:01.000Z",
                "user_id": null,
                "api_key_id": "key-a",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-a"),
            now,
        )
        .unwrap();
        publish_committed_row(
            &usage,
            json!({
                "id": "log-c2",
                "request_id": "req-c2",
                "created_at": "2026-12-19T08:50:02.000Z",
                "user_id": null,
                "api_key_id": "key-a",
                "model": "claude-sonnet-4-6",
                "status": 200
            }),
            &[],
            Some("u-a"),
            now + 1,
        )
        .unwrap();

        let state_closer = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            state_closer.streams.close_all();
        });

        let started = Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            open_stream(
                &state,
                &format!("/api/panel/usage-logs/stream?after={}", ev1.cursor),
                Some(&tok_a),
                None,
            ),
        )
        .await
        .expect("close_all() during replay PG wait must abort handler promptly");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "handler stalled despite close_all()"
        );
        assert_ne!(res.status(), StatusCode::OK);
        assert_eq!(state.streams.open_count(), 0);
    }

    #[tokio::test]
    async fn p1_2_non_recent_only_recheck_exhaustion_resets_instead_of_fake_terminal() {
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
            "usage_logs_p1_2_{}_{}",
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
        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(10),
                recheck_base_delay: Duration::from_millis(20),
                recheck_max_attempts: 2,
                ..UsageLogStreamConfig::default()
            },
        ));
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

        let res = open_stream(&state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Normal (non-recent-only) live:recent payload whose row never committed to PG:
        // after recheck exhaustion, MUST reset epoch (snapshot_required), NOT emit a fake terminal log!
        let mut fallbacks = HashMap::new();
        fallbacks.insert(
            "req-uncommitted-normal".to_owned(),
            json!({
                "request_id": "req-uncommitted-normal",
                "in_flight": false,
                "status": 200,
                "model": "claude-sonnet-4-6",
                "created_at": "2026-12-19T09:00:00.000Z"
            }),
        );
        usage.log_stream.notify_committed_ids(
            vec!["req-uncommitted-normal".into()],
            true,
            fallbacks,
        );

        let frame = read_sse_frame(&mut body)
            .await
            .expect("expected snapshot_required after normal recheck exhaustion");
        assert_eq!(
            frame.event.as_deref(),
            Some("snapshot_required"),
            "non-recent-only recheck exhaustion must reset instead of emitting fake terminal: {frame:?}"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_4_pg_read_failure_backs_off_and_resets_without_hot_loop() {
        let h = make_harness(UsageLogStreamConfig {
            batch_window: Duration::from_millis(10),
            recheck_base_delay: Duration::from_millis(40),
            recheck_max_attempts: 2,
            ..UsageLogStreamConfig::default()
        });
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Unreachable PG pool -> initial batch read fails; must re-enqueue with bounded backoff,
        // NOT drop silently and NOT hot-loop, and must reset epoch when retries exhaust.
        h.usage
            .log_stream
            .notify_committed_ids(vec!["req-pg-err-1".into()], false, HashMap::new());

        let frame = read_sse_frame(&mut body)
            .await
            .expect("expected snapshot_required when PG read retries exhaust");
        assert_eq!(frame.event.as_deref(), Some("snapshot_required"));

        let snap = h.usage.log_stream.metrics_snapshot();
        let queries = snap["pg_batch_queries"].as_u64().unwrap();
        assert!(
            (2..=5).contains(&queries),
            "PG retries must use bounded backoff without hot-looping, got pg_batch_queries={queries}"
        );
        assert!(snap["epoch_resets"].as_u64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn p1_5_pg_inflight_whose_terminal_is_muted_or_filtered_emits_log_remove() {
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
            "usage_logs_p1_5_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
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
        let usage = Arc::new(UsageDeps::new(store));
        let config = PanelConfig::from_env(Env::from_pairs([
            ("VM2API_API_KEY", "test-master-key"),
            ("VM2API_ADMIN_USER", "admin"),
            ("VM2API_ADMIN_PASSWORD", "test-admin-pass"),
        ]));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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
        let tok_b = state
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

        // Default stream mutes error_class="auth".
        let res_a = open_stream(&state, "/api/panel/usage-logs/stream", Some(&tok_a), None).await;
        assert_eq!(res_a.status(), StatusCode::OK);
        let mut body_a = res_a.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a).await.unwrap().raw,
            ": connected\n\n"
        );
        let res_b = open_stream(&state, "/api/panel/usage-logs/stream", Some(&tok_b), None).await;
        assert_eq!(res_b.status(), StatusCode::OK);
        let mut body_b = res_b.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b).await.unwrap().raw,
            ": connected\n\n"
        );

        // Emit in-flight event for u-a.
        usage.log_stream.notify_inflight(
            "req-muted-term-1".into(),
            json!({
                "request_id": "req-muted-term-1",
                "in_flight": true,
                "user_id": "u-a",
                "model": "claude-sonnet-4-6",
                "created_at": "2026-12-19T09:05:00.000Z"
            }),
            now,
        );
        usage.log_stream.flush_pending().await;

        let inf_frame = read_sse_frame(&mut body_a).await.expect("a inflight");
        assert_eq!(inf_frame.event.as_deref(), Some("log"));
        let inflight_cursor = inf_frame.id.clone().expect("inflight cursor");
        let inf_json: Value = serde_json::from_str(inf_frame.data.as_deref().unwrap()).unwrap();
        assert_eq!(inf_json["inFlight"], true);

        // Commit terminal row in PG with 401 auth error (muted by default).
        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, user_id, model, status, error_code, error_message)
             VALUES ('ul-muted-1', 'req-muted-term-1', '2026-12-19T09:05:00.500Z', 'u-a', 'claude-sonnet-4-6', 401, 'invalid_api_key', 'unauthorized');",
        )
        .await
        .expect("insert muted terminal row");
        usage.log_stream.notify_committed_ids(
            vec!["req-muted-term-1".into()],
            false,
            HashMap::new(),
        );
        usage.log_stream.flush_pending().await;

        // A MUST receive `event: log_remove` so the in-flight row does not hang forever.
        let rem_frame = read_sse_frame(&mut body_a)
            .await
            .expect("expected log_remove frame for muted terminal of sent inflight");
        assert_eq!(rem_frame.event.as_deref(), Some("log_remove"));
        let rem_json: Value = serde_json::from_str(rem_frame.data.as_deref().unwrap()).unwrap();
        assert_eq!(rem_json["requestId"], "req-muted-term-1");

        // B MUST NOT receive anything (no cross-tenant requestId leak!).
        assert!(
            tokio::time::timeout(Duration::from_millis(150), body_b.frame())
                .await
                .is_err(),
            "B must NOT receive log_remove for A's request"
        );

        // Reconnect replay after `inflight_cursor` MUST also emit `log_remove` for A!
        let res_a2 = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={inflight_cursor}"),
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_a2.status(), StatusCode::OK);
        let mut body_a2 = res_a2.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a2).await.unwrap().raw,
            ": connected\n\n"
        );
        let rem_replay = read_sse_frame(&mut body_a2)
            .await
            .expect("expected log_remove on replay after inflight cursor");
        assert_eq!(rem_replay.event.as_deref(), Some("log_remove"));
        let rem_replay_json: Value =
            serde_json::from_str(rem_replay.data.as_deref().unwrap()).unwrap();
        assert_eq!(rem_replay_json["requestId"], "req-muted-term-1");

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_6_same_window_inflight_and_recent_preserve_two_phase_order() {
        let h = make_harness(UsageLogStreamConfig {
            batch_window: Duration::from_millis(60),
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        // Enqueue both Inflight and LiveRecent for the same request_id inside one batch window.
        h.usage.log_stream.notify_inflight(
            "req-two-phase-1".into(),
            json!({
                "request_id": "req-two-phase-1",
                "in_flight": true,
                "model": "claude-sonnet-4-6",
                "created_at": "2026-12-19T09:10:00.000Z"
            }),
            now,
        );
        h.usage.log_stream.notify_live_recent(
            "req-two-phase-1".into(),
            json!({
                "request_id": "req-two-phase-1",
                "in_flight": false,
                "model": "claude-sonnet-4-6",
                "status": 200,
                "created_at": "2026-12-19T09:10:00.010Z"
            }),
            now + 10,
        );
        h.usage.log_stream.flush_pending().await;

        let f1 = read_sse_frame(&mut body).await.expect("first frame");
        let f2 = read_sse_frame(&mut body)
            .await
            .expect("second frame (must not be overwritten in same window!)");
        let d1: Value = serde_json::from_str(f1.data.as_deref().unwrap()).unwrap();
        let d2: Value = serde_json::from_str(f2.data.as_deref().unwrap()).unwrap();
        assert_eq!(d1["requestId"], "req-two-phase-1");
        assert_eq!(d1["inFlight"], true, "first frame must be inFlight=true");
        assert_eq!(d2["requestId"], "req-two-phase-1");
        assert_eq!(d2["inFlight"], false, "second frame must be inFlight=false");
    }

    #[tokio::test]
    async fn p1_7_oversized_single_frame_never_exceeds_ring_budget_and_resets_epoch() {
        let h = make_harness(UsageLogStreamConfig {
            ring_max_bytes: 512,
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let res = open_stream(&h.state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        let huge_msg = "x".repeat(2048);
        let before_epoch = h.usage.log_stream.current_epoch();
        publish_committed_row(
            &h.usage,
            json!({
                "id": "ul-huge-1",
                "request_id": "req-huge-1",
                "created_at": "2026-12-19T09:12:00.000Z",
                "model": "claude-sonnet-4-6",
                "status": 500,
                "error_message": huge_msg
            }),
            &[],
            None,
            now,
        );

        let snap = h.usage.log_stream.metrics_snapshot();
        let ring_bytes = snap["ring_bytes"].as_u64().unwrap();
        assert!(
            ring_bytes <= 512,
            "single oversized frame must NOT exceed ring_max_bytes=512, got ring_bytes={ring_bytes}"
        );
        assert_ne!(
            h.usage.log_stream.current_epoch(),
            before_epoch,
            "oversized single frame must rotate epoch"
        );
        let frame = read_sse_frame(&mut body)
            .await
            .expect("expected snapshot_required on oversized frame");
        assert_eq!(frame.event.as_deref(), Some("snapshot_required"));
    }

    #[tokio::test]
    async fn p2_4_conflict_409_body_strictly_two_fields() {
        let state = test_panel_state();
        let res = open_stream(
            &state,
            "/api/panel/usage-logs/stream?after=invalid-cursor",
            None,
            None,
        )
        .await;
        assert_eq!(res.status(), StatusCode::CONFLICT);
        let body: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(
            body,
            json!({
                "ok": false,
                "code": "snapshot_required"
            }),
            "409 body MUST strictly contain only `ok` and `code`, got: {body}"
        );
    }

    #[tokio::test]
    async fn p2_1_pg_filter_parity_2xx_error_code_and_like_wildcards() {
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
            "usage_logs_p2_1_{}_{}",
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
        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, path, model, status, error_code)
             VALUES
               ('ul-p21-1', 'req-2xx-err', '2026-12-19T09:20:01.000Z', '/v1/messages', 'claude-sonnet-4-6', 200, 'stream_truncated'),
               ('ul-p21-2', 'req-like-lit', '2026-12-19T09:20:02.000Z', '/v1/a_b/messages', 'claude-sonnet-4-6', 200, NULL),
               ('ul-p21-3', 'req-like-wild', '2026-12-19T09:20:03.000Z', '/v1/axb/messages', 'claude-sonnet-4-6', 200, NULL);",
        )
        .await
        .expect("seed rows");

        let view = store.usage_logs_view(None);
        let all_rows = view
            .fetch_by_request_ids(&[
                "req-2xx-err".into(),
                "req-like-lit".into(),
                "req-like-wild".into(),
            ])
            .await
            .expect("fetch rows")
            .rows;
        assert_eq!(all_rows.len(), 3);

        let check_case = |filters: serde_json::Map<String, Value>| {
            let compiled = CompiledStreamFilter::compile(&filters, &["auth".to_owned()]);
            let mut matched: Vec<String> = all_rows
                .iter()
                .filter(|raw| {
                    let ev = crate::usage_log_stream::UsageLogStreamEvent {
                        request_id: raw["request_id"].as_str().unwrap_or("").to_owned(),
                        version: 1,
                        in_flight: false,
                        created_at_ms: 0,
                        row_id: raw["id"].as_str().unwrap_or("").to_owned(),
                        raw_row: Arc::new((*raw).clone()),
                        api_key_owner: None,
                        published_key_name: None,
                        projected_json: Arc::new("{}".to_owned()),
                        approx_bytes: 64,
                    };
                    compiled.matches(&ev, KeyOwnerCheck::PublishTime)
                })
                .map(|r| r["request_id"].as_str().unwrap().to_owned())
                .collect();
            matched.sort();
            matched
        };

        // 1. errors_only=1 MUST match 2xx-with-error_code identically to PG list_batch.
        let mut f_err = serde_json::Map::new();
        f_err.insert("errors_only".into(), json!(true));
        let mut pg_err: Vec<String> = view
            .list_batch(&f_err)
            .await
            .expect("pg errors_only")
            .rows
            .iter()
            .map(|r| r["request_id"].as_str().unwrap().to_owned())
            .collect();
        pg_err.sort();
        assert_eq!(pg_err, vec!["req-2xx-err"]);
        assert_eq!(
            check_case(f_err),
            pg_err,
            "stream filter must match PG SQL on 2xx-with-error_code"
        );

        // 2. q=a_b MUST match LIKE `_` wildcard identically to PG list_batch.
        let mut f_like = serde_json::Map::new();
        f_like.insert("q".into(), json!("a_b"));
        let mut pg_like: Vec<String> = view
            .list_batch(&f_like)
            .await
            .expect("pg like _")
            .rows
            .iter()
            .map(|r| r["request_id"].as_str().unwrap().to_owned())
            .collect();
        pg_like.sort();
        assert_eq!(pg_like, vec!["req-like-lit", "req-like-wild"]);
        assert_eq!(
            check_case(f_like),
            pg_like,
            "stream filter must match PG SQL on LIKE `_` wildcard"
        );

        // 3. q=v1%x%messages MUST match LIKE `%` wildcard identically to PG list_batch.
        let mut f_pct = serde_json::Map::new();
        f_pct.insert("q".into(), json!("v1%x%messages"));
        let mut pg_pct: Vec<String> = view
            .list_batch(&f_pct)
            .await
            .expect("pg like %")
            .rows
            .iter()
            .map(|r| r["request_id"].as_str().unwrap().to_owned())
            .collect();
        pg_pct.sort();
        assert_eq!(pg_pct, vec!["req-like-wild"]);
        assert_eq!(
            check_case(f_pct),
            pg_pct,
            "stream filter must match PG SQL on LIKE `%` wildcard"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p2_5_pg_empty_request_id_uses_row_id_locator_and_delivers_sse() {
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
            "usage_logs_p2_5_{}_{}",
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
        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::new(store));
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
            gateway_store::StoreDatabase::Postgres(pool),
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );
        let stream_obs = Arc::clone(&usage.log_stream);
        sink.attach_commit_observer(Arc::new(move |batch| {
            stream_obs.notify_committed_locators(
                batch.request_ids,
                batch.row_ids,
                false,
                HashMap::new(),
            );
        }));

        let res = open_stream(&state, "/api/panel/usage-logs/stream", None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        use gateway_store::LogSink as _;
        sink.enqueue_usage(gateway_store::UsageLogRow {
            id: "ul-empty-req-1".into(),
            request_id: String::new(),
            created_at: "2026-12-19T09:25:00.000Z".into(),
            model: Some("claude-sonnet-4-6".into()),
            status: Some(200),
            ..gateway_store::UsageLogRow::default()
        });
        let (u_ok, _, _, errs) = sink.flush_one_batch().await;
        assert_eq!((u_ok, errs), (1, 0));
        usage.log_stream.flush_pending().await;

        let frame = read_sse_frame(&mut body)
            .await
            .expect("empty request_id row must still be hydrated by row id locator and emitted");
        assert_eq!(frame.event.as_deref(), Some("log"));
        let row: Value = serde_json::from_str(frame.data.as_deref().unwrap()).unwrap();
        assert_eq!(row["id"], "ul-empty-req-1");
        assert!(row["requestId"].is_null(), "requestId should remain null");

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_5_pg_evicted_inflight_start_frame_still_emits_log_remove_on_resume() {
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
            "usage_logs_p1_5_evicted_{}_{}",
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

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                ring_capacity: 6,
                ..UsageLogStreamConfig::default()
            },
        ));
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
        let now = state.now();

        // Keep hub active with a subscriber while publishing.
        let _keepalive = usage.log_stream.subscribe(None, now).expect("keepalive");

        // Seq 1: in-flight start frame for `req-evicted-inflight`.
        let inflight_raw = crate::live_logs::normalize_live_raw_entry(
            &json!({
                "request_id": "req-evicted-inflight",
                "in_flight": true,
                "created_at": "2026-12-19T09:30:00.000Z",
                "path": "/v1/messages",
                "model": "claude-sonnet-4-6"
            }),
            now,
        );
        let inflight_proj = crate::live_logs::live_entry_to_row(
            &inflight_raw,
            &logview::Names::default(),
            now,
            &inflight_raw,
        );
        let ev1 = usage
            .log_stream
            .publish_event(
                "req-evicted-inflight".into(),
                true,
                now,
                "live_req-evicted-inflight".into(),
                inflight_raw,
                None,
                &inflight_proj,
                now,
                PublishSource::Inflight,
            )
            .expect("publish seq 1");
        assert_eq!(ev1.seq, 1);

        // Seq 2..=7: fill ring (capacity=6), evicting seq 1 from ring!
        let mut cursor_at_7 = String::new();
        for i in 2..=7u64 {
            let ev = publish_committed_row(
                &usage,
                json!({
                    "id": format!("ul-fill-{i}"),
                    "request_id": format!("req-fill-{i}"),
                    "created_at": format!("2026-12-19T09:30:{i:02}.000Z"),
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + i as i64,
            )
            .expect("publish fill");
            cursor_at_7 = ev.cursor;
        }

        // Seq 8 (PG committed): `req-evicted-inflight` finishes as muted `auth` error (401).
        // Seq 9 (PG committed): `req-after-remove` finishes as normal 200.
        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, path, model, status, error_code)
             VALUES
               ('ul-rem-8', 'req-evicted-inflight', '2026-12-19T09:30:08.000Z', '/v1/messages', 'claude-sonnet-4-6', 401, 'invalid_api_key'),
               ('ul-ok-9', 'req-after-remove', '2026-12-19T09:30:09.000Z', '/v1/messages', 'claude-sonnet-4-6', 200, NULL);",
        )
        .await
        .expect("insert pg rows");
        usage
            .log_stream
            .hydrate_and_publish_pg_ids(
                &usage.store,
                &usage.live,
                &["req-evicted-inflight".into(), "req-after-remove".into()],
                now + 10,
            )
            .await
            .expect("hydrate pg");

        // Resume with `?after=<epoch>:7` AFTER start frame 1 was evicted from the ring!
        // MUST emit `log_remove` for seq 8 BEFORE `log` for seq 9!
        let res = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={cursor_at_7}"),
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
        let f_rem = read_sse_frame(&mut body)
            .await
            .expect("expected log_remove frame for evicted in-flight start");
        assert_eq!(
            f_rem.event.as_deref(),
            Some("log_remove"),
            "must NOT skip log_remove when start frame was evicted from ring, got {f_rem:?}"
        );
        let rem_json: Value = serde_json::from_str(f_rem.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            rem_json,
            json!({
                "requestId": "req-evicted-inflight",
                "request_id": "req-evicted-inflight"
            })
        );
        let f_next = read_sse_frame(&mut body)
            .await
            .expect("expected seq 9 log frame");
        assert_eq!(f_next.event.as_deref(), Some("log"));
        let next_json: Value = serde_json::from_str(f_next.data.as_deref().unwrap()).unwrap();
        assert_eq!(next_json["requestId"], "req-after-remove");

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p2_7_ingest_queue_overflow_coalesces_epoch_resets_and_clears_key_mutation_seq() {
        let h = make_harness(UsageLogStreamConfig::default());
        let now = h.state.now();

        // Part A: Saturate default 4096 ingest queue + 100 overflow calls synchronously.
        // Resets MUST be coalesced into 1 reset (not 100!).
        let before_resets = h.usage.log_stream.metrics_snapshot()["epoch_resets"]
            .as_u64()
            .unwrap();
        for i in 0..4_196usize {
            h.usage.log_stream.notify_committed_ids(
                vec![format!("req-burst-{i}")],
                false,
                HashMap::new(),
            );
        }
        let snap = h.usage.log_stream.metrics_snapshot();
        let resets_delta = snap["epoch_resets"].as_u64().unwrap() - before_resets;
        assert_eq!(
            resets_delta, 1,
            "4196 burst into 4096 queue must coalesce into 1 epoch reset, got {resets_delta}"
        );

        // Part B: Key mutation seq MUST be cleared to 0 on epoch reset so new-epoch events
        // do not trigger spurious api_keys owner SELECTs.
        for i in 1..=5u64 {
            publish_committed_row(
                &h.usage,
                json!({
                    "id": format!("ul-km-{i}"),
                    "request_id": format!("req-km-{i}"),
                    "created_at": format!("2026-12-19T09:40:{i:02}.000Z"),
                    "model": "claude-sonnet-4-6",
                    "status": 200
                }),
                &[],
                None,
                now + i as i64,
            )
            .expect("publish");
        }
        h.usage.log_stream.notify_key_ownership_changed();
        assert!(h.usage.log_stream.last_key_mutation_seq() >= 5);

        h.usage.log_stream.reset_epoch("p2_7_test_reset");
        assert_eq!(
            h.usage.log_stream.last_key_mutation_seq(),
            0,
            "reset_epoch MUST zero last_key_mutation_seq for the new epoch"
        );
    }

    #[tokio::test]
    async fn p2_4_key_name_replay_reprojects_renamed_and_deleted_key_matching_list() {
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
            "usage_logs_p2_keyname_{}_{}",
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

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::new(store));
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
        let now = state.now();

        let c = pool.get().await.expect("pg client");
        c.batch_execute(
            "INSERT INTO api_keys (id, name, key, status, created_at)
             VALUES
               ('key-rename-1', 'Old Key Name', 'sk-test-rename-1', 'active', '2026-12-19T09:00:00.000Z'),
               ('key-delete-1', 'Doomed Key Name', 'sk-test-delete-1', 'active', '2026-12-19T09:00:00.000Z');
             INSERT INTO usage_logs (id, request_id, created_at, api_key_id, path, model, status)
             VALUES
               ('ul-kn-1', 'req-kn-rename', '2026-12-19T09:50:01.000Z', 'key-rename-1', '/v1/messages', 'claude-sonnet-4-6', 200),
               ('ul-kn-2', 'req-kn-delete', '2026-12-19T09:50:02.000Z', 'key-delete-1', '/v1/messages', 'claude-sonnet-4-6', 200);",
        )
        .await
        .expect("seed keys and logs");

        let _keepalive = usage.log_stream.subscribe(None, now).expect("keepalive");
        let epoch = usage.log_stream.current_epoch();
        usage
            .log_stream
            .hydrate_and_publish_pg_ids(
                &usage.store,
                &usage.live,
                &["req-kn-rename".into(), "req-kn-delete".into()],
                now,
            )
            .await
            .expect("publish");

        // Now rename `key-rename-1` and delete `key-delete-1` in PG.
        c.batch_execute(
            "UPDATE api_keys SET name = 'New Key Name' WHERE id = 'key-rename-1';
             DELETE FROM api_keys WHERE id = 'key-delete-1';",
        )
        .await
        .expect("mutate keys");

        // Fetch list API to verify ground truth.
        let list_data = super::list_batch(&usage, &serde_json::Map::new())
            .await
            .expect("list_batch");
        let list_logs = list_data["logs"].as_array().unwrap();
        let list_by_req: HashMap<String, Value> = list_logs
            .iter()
            .map(|r| (r["requestId"].as_str().unwrap().to_owned(), r.clone()))
            .collect();
        assert_eq!(list_by_req["req-kn-rename"]["keyName"], "New Key Name");
        assert!(list_by_req["req-kn-delete"]["keyName"].is_null());

        // Replay from `<epoch>:0` -> SSE replayed rows MUST re-project keyName identically to list!
        let res = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:0"),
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
        let mut replayed: HashMap<String, Value> = HashMap::new();
        for _ in 0..2 {
            let f = read_sse_frame(&mut body).await.expect("replayed frame");
            assert_eq!(f.event.as_deref(), Some("log"));
            let row: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
            replayed.insert(row["requestId"].as_str().unwrap().to_owned(), row);
        }
        assert_eq!(
            replayed["req-kn-rename"], list_by_req["req-kn-rename"],
            "replayed renamed-key row must match list field-for-field"
        );
        assert_eq!(
            replayed["req-kn-delete"], list_by_req["req-kn-delete"],
            "replayed deleted-key row must match list field-for-field"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_5_incomplete_inflight_tracker_returns_409_snapshot_required() {
        let h = make_harness(UsageLogStreamConfig {
            ring_capacity: 16,
            inflight_tracker_max_entries: 2,
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let _keepalive = h.usage.log_stream.subscribe(None, now).expect("keepalive");

        let mut last_cursor = String::new();
        for i in 1..=3u64 {
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": format!("req-inf-ovf-{i}"),
                    "in_flight": true,
                    "created_at": format!("2026-12-19T09:55:{i:02}.000Z"),
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6"
                }),
                now + i as i64,
            );
            let proj = crate::live_logs::live_entry_to_row(
                &raw,
                &logview::Names::default(),
                now + i as i64,
                &raw,
            );
            let ev = h
                .usage
                .log_stream
                .publish_event(
                    format!("req-inf-ovf-{i}"),
                    true,
                    now + i as i64,
                    format!("live_req-inf-ovf-{i}"),
                    raw,
                    None,
                    &proj,
                    now + i as i64,
                    PublishSource::Inflight,
                )
                .expect("publish inflight");
            last_cursor = ev.cursor;
        }

        // In-flight tracker overflowed (3 > max_entries=2): resume MUST fail closed with 409!
        let res = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={last_cursor}"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::CONFLICT,
            "incomplete in-flight tracker must return HTTP 409 on resume"
        );
        let body: Value =
            serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body, json!({ "ok": false, "code": "snapshot_required" }));
    }

    #[tokio::test]
    async fn p2_1_live_inflight_list_and_sse_parity_on_q_wildcard() {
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
            "usage_logs_p2_1_live_{}_{}",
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

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::new(store));
        let now = usage.store.now_ms();

        for i in 1..=2 {
            let mut m = serde_json::Map::new();
            m.insert("request_id".into(), json!(format!("req-inf-pct-{i}")));
            m.insert("path".into(), json!("/v1/messages"));
            m.insert("model".into(), json!("claude-sonnet-4-6"));
            m.insert("in_flight".into(), json!(true));
            usage
                .live
                .upsert_inflight(&format!("req-inf-pct-{i}"), m, now);
        }

        let mut fl = serde_json::Map::new();
        fl.insert("q".into(), json!("%"));
        let list_data = super::list_batch(&usage, &fl).await.expect("list_batch");
        let list_inflight_ids: Vec<String> = list_data["logs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["inFlight"] == json!(true))
            .map(|r| r["requestId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(
            list_inflight_ids.len(),
            2,
            "list_batch with q=% MUST include both in-flight rows matching SSE, got {list_inflight_ids:?}"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r3_p0_deleted_at_empty_and_whitespace_must_not_leak_on_replay() {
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
            "usage_logs_r3_p0_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("conn");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at) VALUES
                ('u-a', 'alice@example.com', 'alice', 'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
                ('u-b', 'bob@example.com',   'bob',   'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO api_keys (id, key, name, user_id, created_at, deleted_at) VALUES
                ('k-empty', 'sk-e', 'Key Empty', 'u-b', '2026-12-19T00:00:00.000Z', ''),
                ('k-space', 'sk-s', 'Key Space', 'u-b', '2026-12-19T00:00:00.000Z', '  '),
                ('k-ts',    'sk-t', 'Key TS',    'u-b', '2026-12-19T00:00:00.000Z', '2026-12-19T01:00:00.000Z'),
                ('k-null',  'sk-n', 'Key Null',  'u-b', '2026-12-19T00:00:00.000Z', NULL);
             INSERT INTO usage_logs (id, request_id, created_at, user_id, vm_owner_user_id, api_key_id, path, status, model) VALUES
                ('row-e', 'req-empty', '2026-12-19T10:00:01.000Z', 'u-a', NULL, 'k-empty', '/v1/messages', 200, 'claude-sonnet-4-6'),
                ('row-s', 'req-space', '2026-12-19T10:00:02.000Z', 'u-a', NULL, 'k-space', '/v1/messages', 200, 'claude-sonnet-4-6'),
                ('row-t', 'req-ts',    '2026-12-19T10:00:03.000Z', 'u-a', NULL, 'k-ts',    '/v1/messages', 200, 'claude-sonnet-4-6'),
                ('row-n', 'req-null',  '2026-12-19T10:00:04.000Z', 'u-a', NULL, 'k-null',  '/v1/messages', 200, 'claude-sonnet-4-6');",
        )
        .await
        .expect("seed pg");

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
        let usage = Arc::new(UsageDeps::new(store));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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
        let tok_b = state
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

        // Publish all 4 committed rows from PG into the stream hub.
        let batch = usage
            .store
            .usage_logs_view(None)
            .fetch_by_request_ids(&[
                "req-empty".to_owned(),
                "req-space".to_owned(),
                "req-ts".to_owned(),
                "req-null".to_owned(),
            ])
            .await
            .expect("fetch_by_request_ids");
        assert_eq!(batch.rows.len(), 4);
        assert_eq!(
            batch.api_key_owners.keys().collect::<Vec<_>>(),
            vec![&"k-null".to_owned()],
            "only deleted_at IS NULL key must be treated as active owner"
        );
        let ids = logview::page_name_ids(&batch.rows, &batch.attempts);
        let names = logview::lookup_names(&usage.store, &ids)
            .await
            .expect("lookup names");
        let hydrated = logview::hydrate_with_names(
            &batch.rows,
            &batch.attempts,
            &names,
            &std::collections::HashMap::new(),
        );
        let epoch = usage.log_stream.current_epoch();
        for (raw, mut proj) in batch.rows.into_iter().zip(hydrated.into_iter()) {
            if let Some(o) = proj.as_object_mut() {
                o.insert("in_flight".into(), json!(false));
                o.insert("inFlight".into(), json!(false));
            }
            let req_id = raw["request_id"].as_str().unwrap().to_owned();
            let row_id = raw["id"].as_str().unwrap().to_owned();
            let owner = raw["api_key_id"]
                .as_str()
                .and_then(|k| batch.api_key_owners.get(k))
                .cloned();
            usage
                .log_stream
                .publish_event(
                    req_id,
                    false,
                    now,
                    row_id,
                    raw,
                    owner,
                    &proj,
                    now,
                    PublishSource::Committed,
                )
                .expect("publish");
        }

        // Ground truth: B's list_batch sees ONLY req-null (k-empty, k-space, k-ts have non-NULL deleted_at).
        let mut fl_b = serde_json::Map::new();
        fl_b.insert("owner_user_id".into(), json!("u-b"));
        let list_b = super::list_batch(&usage, &fl_b)
            .await
            .expect("list_batch b");
        let list_b_rows = list_b["logs"].as_array().unwrap();
        assert_eq!(list_b_rows.len(), 1);
        assert_eq!(list_b_rows[0]["requestId"], "req-null");

        for (scope, count) in [("keys:k-null", 1), ("keys:", 0)] {
            let scoped = json!({"owner_user_id": scope});
            let page = super::list_batch(&usage, scoped.as_object().unwrap())
                .await
                .unwrap();
            assert_eq!(page["logs"].as_array().unwrap().len(), count);
            if count > 0 {
                assert_eq!(page["logs"][0]["requestId"], "req-null");
            }
            crate::handlers::usage_logs::active_sessions_base(&usage, 60, 10, Some(scope), now)
                .await
                .unwrap();
            crate::handlers::usage_logs::session_suggestions_data(&usage, "", None, Some(scope))
                .await
                .unwrap();
        }

        // Replay as B from `<epoch>:0` MUST return ONLY req-null (ZERO leaks from k-empty/k-space/k-ts)
        // and match list_batch field-for-field!
        let res_b = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:0"),
            Some(&tok_b),
            None,
        )
        .await;
        assert_eq!(res_b.status(), StatusCode::OK);
        let mut body_b = res_b.into_body();
        assert_eq!(
            read_sse_frame(&mut body_b).await.unwrap().raw,
            ": connected\n\n"
        );
        let mut replayed_b: Vec<Value> = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(250), body_b.frame()).await
        {
            let bytes = frame.expect("ok frame").into_data().expect("data");
            let raw = std::str::from_utf8(&bytes).unwrap();
            if let Some(data_line) = raw.lines().find_map(|l| l.strip_prefix("data: ")) {
                replayed_b.push(serde_json::from_str(data_line).unwrap());
            }
        }
        assert_eq!(
            replayed_b, *list_b_rows,
            "tenant B SSE replay MUST NOT leak rows whose api_key has deleted_at='' or '  ', and must match list field-for-field"
        );

        // Also check A sees all 4 rows matching A's list_batch field-for-field.
        let mut fl_a = serde_json::Map::new();
        fl_a.insert("owner_user_id".into(), json!("u-a"));
        let list_a = super::list_batch(&usage, &fl_a)
            .await
            .expect("list_batch a");
        let list_a_by_req: HashMap<String, Value> = list_a["logs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["requestId"].as_str().unwrap().to_owned(), r.clone()))
            .collect();
        assert_eq!(list_a_by_req.len(), 4);

        let res_a = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:0"),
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
        let mut replayed_a: HashMap<String, Value> = HashMap::new();
        for _ in 0..4 {
            let f = read_sse_frame(&mut body_a).await.expect("a frame");
            let row: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
            replayed_a.insert(row["requestId"].as_str().unwrap().to_owned(), row);
        }
        assert_eq!(
            replayed_a, list_a_by_req,
            "tenant A SSE replay must match list field-for-field"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r3_p1_2_intermediate_inflight_version_match_emits_log_remove_on_resume() {
        let h = make_harness(UsageLogStreamConfig {
            ring_capacity: 32,
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let _keepalive = h.usage.log_stream.subscribe(None, now).expect("keepalive");
        let epoch = h.usage.log_stream.current_epoch();

        let publish_inflight = |req_id: &str, model: &str, phase: &str, offset_ms: i64| {
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": req_id,
                    "in_flight": true,
                    "created_at": "2026-12-19T10:10:00.000Z",
                    "path": "/v1/messages",
                    "model": model,
                    "phase": phase,
                }),
                now + offset_ms,
            );
            let proj = crate::live_logs::live_entry_to_row(
                &raw,
                &logview::Names::default(),
                now + offset_ms,
                &raw,
            );
            h.usage
                .log_stream
                .publish_event(
                    req_id.to_owned(),
                    true,
                    now + offset_ms,
                    format!("live_{req_id}"),
                    raw,
                    None,
                    &proj,
                    now + offset_ms,
                    PublishSource::Inflight,
                )
                .expect("publish inflight")
        };

        // Sequence:
        // seq 1: req-mid in-flight model="other" (does NOT match model=ok)
        // seq 2: req-mid in-flight model="ok"    (MATCHES model=ok -> subscriber at after=:2 saw it!)
        // seq 3: req-mid in-flight model="changed" (does NOT match model=ok; overwrites latest_event)
        // seq 4: req-mid committed muted (status 401 unauthorized -> does NOT match!)
        // seq 5: req-next committed model="ok" status 200 (MATCHES!)
        let ev1 = publish_inflight("req-mid", "other", "routing", 1);
        let ev2 = publish_inflight("req-mid", "ok", "streaming", 2);
        let ev3 = publish_inflight("req-mid", "changed", "finalizing", 3);
        assert_eq!(ev1.seq, 1);
        assert_eq!(ev2.seq, 2);
        assert_eq!(ev3.seq, 3);

        let raw4 = ec::enrich_log_row(&json!({
            "id": "row-mid",
            "request_id": "req-mid",
            "created_at": "2026-12-19T10:10:00.000Z",
            "path": "/v1/messages",
            "model": "ok",
            "status": 401,
            "error_code": "invalid_api_key",
        }));
        let mut proj4 =
            logview::to_usage_log_row(&raw4, &logview::Names::default(), vec![], &[], &[]);
        proj4["in_flight"] = json!(false);
        proj4["inFlight"] = json!(false);
        let ev4 = h
            .usage
            .log_stream
            .publish_event(
                "req-mid".to_owned(),
                false,
                now + 4,
                "row-mid".to_owned(),
                raw4,
                None,
                &proj4,
                now + 4,
                PublishSource::Committed,
            )
            .expect("publish muted final");
        assert_eq!(ev4.seq, 4);

        let raw5 = ec::enrich_log_row(&json!({
            "id": "row-next",
            "request_id": "req-next",
            "created_at": "2026-12-19T10:10:01.000Z",
            "path": "/v1/messages",
            "model": "ok",
            "status": 200,
        }));
        let mut proj5 =
            logview::to_usage_log_row(&raw5, &logview::Names::default(), vec![], &[], &[]);
        proj5["in_flight"] = json!(false);
        proj5["inFlight"] = json!(false);
        let ev5 = h
            .usage
            .log_stream
            .publish_event(
                "req-next".to_owned(),
                false,
                now + 5,
                "row-next".to_owned(),
                raw5,
                None,
                &proj5,
                now + 5,
                PublishSource::Committed,
            )
            .expect("publish next");
        assert_eq!(ev5.seq, 5);

        // Resume at after=<epoch>:2 with filter model=ok.
        // Subscriber already saw seq 2 (model=ok), so seq 4 MUST emit `log_remove` before seq 5 `log`!
        let res = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?model=ok&after={epoch}:2"),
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
        let f_remove = read_sse_frame(&mut body).await.expect("log_remove frame");
        assert_eq!(
            f_remove.event.as_deref(),
            Some("log_remove"),
            "resume after intermediate matching in-flight version MUST emit log_remove, got: {f_remove:?}"
        );
        assert_eq!(f_remove.id.as_deref(), Some(ev4.cursor.as_str()));
        let remove_data: Value = serde_json::from_str(f_remove.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            remove_data,
            json!({ "requestId": "req-mid", "request_id": "req-mid" })
        );

        let f_next = read_sse_frame(&mut body).await.expect("next log frame");
        assert_eq!(f_next.event.as_deref(), Some("log"));
        assert_eq!(f_next.id.as_deref(), Some(ev5.cursor.as_str()));
    }

    #[tokio::test]
    async fn r3_p2_1_inflight_tracker_recovers_after_overflowed_requests_finish() {
        let h = make_harness(UsageLogStreamConfig {
            ring_capacity: 8,
            inflight_tracker_max_entries: 2,
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let _keepalive = h.usage.log_stream.subscribe(None, now).expect("keepalive");
        let epoch = h.usage.log_stream.current_epoch();

        // 1. Overflow in-flight tracker (3 concurrent > max_entries = 2).
        for i in 1..=3u64 {
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": format!("req-ovf-{i}"),
                    "in_flight": true,
                    "created_at": format!("2026-12-19T10:20:{i:02}.000Z"),
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6"
                }),
                now + i as i64,
            );
            let proj = crate::live_logs::live_entry_to_row(
                &raw,
                &logview::Names::default(),
                now + i as i64,
                &raw,
            );
            h.usage
                .log_stream
                .publish_event(
                    format!("req-ovf-{i}"),
                    true,
                    now + i as i64,
                    format!("live_req-ovf-{i}"),
                    raw,
                    None,
                    &proj,
                    now + i as i64,
                    PublishSource::Inflight,
                )
                .expect("publish inflight");
        }
        // While overflowed request is still in-flight, resume at :3 MUST return 409.
        let res_409_active = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:3"),
            None,
            None,
        )
        .await;
        assert_eq!(res_409_active.status(), StatusCode::CONFLICT);

        // 2. Finish all 3 requests (seqs 4..=6).
        let mut last_finish_seq = 0u64;
        for i in 1..=3u64 {
            let raw = ec::enrich_log_row(&json!({
                "id": format!("row-ovf-{i}"),
                "request_id": format!("req-ovf-{i}"),
                "created_at": format!("2026-12-19T10:20:{i:02}.000Z"),
                "path": "/v1/messages",
                "model": "claude-sonnet-4-6",
                "status": 200,
            }));
            let mut proj =
                logview::to_usage_log_row(&raw, &logview::Names::default(), vec![], &[], &[]);
            proj["in_flight"] = json!(false);
            proj["inFlight"] = json!(false);
            let ev = h
                .usage
                .log_stream
                .publish_event(
                    format!("req-ovf-{i}"),
                    false,
                    now + 10 + i as i64,
                    format!("row-ovf-{i}"),
                    raw,
                    None,
                    &proj,
                    now + 10 + i as i64,
                    PublishSource::Committed,
                )
                .expect("finish");
            last_finish_seq = ev.seq;
        }
        assert_eq!(last_finish_seq, 6);

        // Publish a post-recovery event (seq 7).
        let raw7 = ec::enrich_log_row(&json!({
            "id": "row-after-rec",
            "request_id": "req-after-rec",
            "created_at": "2026-12-19T10:20:30.000Z",
            "path": "/v1/messages",
            "model": "claude-sonnet-4-6",
            "status": 200,
        }));
        let mut proj7 =
            logview::to_usage_log_row(&raw7, &logview::Names::default(), vec![], &[], &[]);
        proj7["in_flight"] = json!(false);
        proj7["inFlight"] = json!(false);
        let ev7 = h
            .usage
            .log_stream
            .publish_event(
                "req-after-rec".to_owned(),
                false,
                now + 30,
                "row-after-rec".to_owned(),
                raw7,
                None,
                &proj7,
                now + 30,
                PublishSource::Committed,
            )
            .expect("publish 7");
        assert_eq!(ev7.seq, 7);

        // Old cursor before the evicted request finished (seq 3 < finish_seq 4) MUST still return 409.
        let res_409_old = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:3"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res_409_old.status(),
            StatusCode::CONFLICT,
            "cursor predating evicted request completion must still fail closed with 409"
        );

        // New cursor AFTER all overflowed requests finished (seq 6) MUST recover and return 200 OK!
        let res_ok = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:6"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res_ok.status(),
            StatusCode::OK,
            "new cursor after overflowed requests finish must recover to 200 OK instead of permanent 409"
        );
        let mut body = res_ok.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );
        let f7 = read_sse_frame(&mut body).await.expect("seq 7 frame");
        assert_eq!(f7.event.as_deref(), Some("log"));
        assert_eq!(f7.id.as_deref(), Some(ev7.cursor.as_str()));

        // Advance past the replay window (ring_capacity = 8) so finished overflow records are pruned.
        for i in 8..=18u64 {
            let raw = ec::enrich_log_row(&json!({
                "id": format!("row-adv-{i}"),
                "request_id": format!("req-adv-{i}"),
                "created_at": format!("2026-12-19T10:21:{i:02}.000Z"),
                "path": "/v1/messages",
                "model": "claude-sonnet-4-6",
                "status": 200,
            }));
            let mut proj =
                logview::to_usage_log_row(&raw, &logview::Names::default(), vec![], &[], &[]);
            proj["in_flight"] = json!(false);
            proj["inFlight"] = json!(false);
            h.usage
                .log_stream
                .publish_event(
                    format!("req-adv-{i}"),
                    false,
                    now + 100 + i as i64,
                    format!("row-adv-{i}"),
                    raw,
                    None,
                    &proj,
                    now + 100 + i as i64,
                    PublishSource::Committed,
                )
                .expect("publish adv");
        }
        let res_after_window = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch}:17"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res_after_window.status(),
            StatusCode::OK,
            "cursor after overflowed requests exit replay window must succeed with 200 OK"
        );
    }

    #[tokio::test]
    async fn r3_4686_sse_inflight_and_replay_match_list_dual_side_session_filter() {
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
            "usage_logs_r3_4686_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("conn");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at) VALUES
                ('u-a', 'alice@example.com', 'alice', 'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
                ('u-b', 'bob@example.com',   'bob',   'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model) VALUES
                ('row-h', 'req-H',       '2026-12-19T10:30:01.000Z', 'u-a', 'sess-C', 'out-S',       200, '/v1/messages', 'claude-sonnet-4-6'),
                ('row-o', 'req-other',   '2026-12-19T10:30:02.000Z', 'u-b', 'sess-C', 'out-private', 200, '/v1/messages', 'claude-sonnet-4-6');",
        )
        .await
        .expect("seed pg");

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
        let usage = Arc::new(UsageDeps::new(store));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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

        // Publish PG committed rows + in-flight rows (L for u-a, foreign for u-b) into both live store and log_stream.
        let batch = usage
            .store
            .usage_logs_view(None)
            .fetch_by_request_ids(&["req-H".to_owned(), "req-other".to_owned()])
            .await
            .expect("fetch");
        let ids = logview::page_name_ids(&batch.rows, &batch.attempts);
        let names = logview::lookup_names(&usage.store, &ids)
            .await
            .expect("names");
        let hydrated = logview::hydrate_with_names(
            &batch.rows,
            &batch.attempts,
            &names,
            &std::collections::HashMap::new(),
        );
        let epoch = usage.log_stream.current_epoch();
        for (raw, mut proj) in batch.rows.into_iter().zip(hydrated.into_iter()) {
            if let Some(o) = proj.as_object_mut() {
                o.insert("in_flight".into(), json!(false));
                o.insert("inFlight".into(), json!(false));
            }
            let req_id = raw["request_id"].as_str().unwrap().to_owned();
            let row_id = raw["id"].as_str().unwrap().to_owned();
            usage
                .log_stream
                .publish_event(
                    req_id,
                    false,
                    now,
                    row_id,
                    raw,
                    None,
                    &proj,
                    now,
                    PublishSource::Committed,
                )
                .expect("publish committed");
        }
        for (req_id, uid) in [("req-L", "u-a"), ("req-foreign", "u-b")] {
            let mut m = serde_json::Map::new();
            m.insert("request_id".into(), json!(req_id));
            m.insert("user_id".into(), json!(uid));
            m.insert("owner_user_id".into(), json!(uid));
            m.insert("session_id".into(), json!("sess-C"));
            m.insert("started_at".into(), json!(now));
            m.insert("created_at".into(), json!("2026-12-19T10:30:05.000Z"));
            m.insert("path".into(), json!("/v1/messages"));
            m.insert("model".into(), json!("claude-sonnet-4-6"));
            m.insert("in_flight".into(), json!(true));
            usage.live.upsert_inflight(req_id, m.clone(), now);
            let raw = crate::live_logs::normalize_live_raw_entry(&Value::Object(m), now);
            let proj = crate::live_logs::live_entry_to_row(&raw, &names, now, &raw);
            usage
                .log_stream
                .publish_event(
                    req_id.to_owned(),
                    true,
                    now,
                    format!("live_{req_id}"),
                    raw,
                    None,
                    &proj,
                    now,
                    PublishSource::Inflight,
                )
                .expect("publish inflight");
        }

        // Ground truth from list_batch: filtering by outbound session `out-S` returns ONLY u-a's
        // history `req-H` and u-a's in-flight `req-L` (NOT u-b's `req-other` or `req-foreign`).
        let mut fl = serde_json::Map::new();
        fl.insert("session_id".into(), json!("out-S"));
        let list_s = super::list_batch(&usage, &fl).await.expect("list_batch");
        let list_s_by_req: HashMap<String, Value> = list_s["logs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (r["requestId"].as_str().unwrap().to_owned(), r.clone()))
            .collect();
        assert_eq!(list_s_by_req.len(), 2);
        assert!(list_s_by_req.contains_key("req-H"));
        assert!(list_s_by_req.contains_key("req-L"));

        // 1. Admin replay SSE with ?session_id=out-S&after=<epoch>:0 MUST match list_batch field-for-field!
        let res_replay = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?session_id=out-S&after={epoch}:0"),
            None,
            None,
        )
        .await;
        assert_eq!(res_replay.status(), StatusCode::OK);
        let mut body_replay = res_replay.into_body();
        assert_eq!(
            read_sse_frame(&mut body_replay).await.unwrap().raw,
            ": connected\n\n"
        );
        let mut replayed: HashMap<String, Value> = HashMap::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_millis(250), body_replay.frame()).await
        {
            let bytes = frame.expect("ok frame").into_data().expect("data");
            let raw = std::str::from_utf8(&bytes).unwrap();
            if let Some(data_line) = raw.lines().find_map(|l| l.strip_prefix("data: ")) {
                let row: Value = serde_json::from_str(data_line).unwrap();
                replayed.insert(row["requestId"].as_str().unwrap().to_owned(), row);
            }
        }
        assert_eq!(
            replayed.get("req-H"),
            list_s_by_req.get("req-H"),
            "SSE replay committed row with dual-side session_id filter must match list_batch field-for-field"
        );
        let mut rep_l = replayed.get("req-L").expect("req-L in replay").clone();
        let mut list_l = list_s_by_req.get("req-L").expect("req-L in list").clone();
        // In-flight `durationMs` advances with wall-clock time between publish and list_batch.
        rep_l.as_object_mut().unwrap().remove("durationMs");
        list_l.as_object_mut().unwrap().remove("durationMs");
        assert_eq!(
            rep_l, list_l,
            "SSE replay in-flight row with dual-side session_id filter must match list_batch without cross-tenant leak"
        );
        assert_eq!(
            replayed.len(),
            2,
            "SSE replay must contain only req-H and req-L (no cross-tenant rows)"
        );

        // 2. Live SSE for tenant A with ?session_id=out-S: receives live u-a in-flight with session_id=sess-C
        //    and MUST NOT receive u-b's in-flight with session_id=sess-C.
        let res_live = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=out-S",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_live.status(), StatusCode::OK);
        let mut body_live = res_live.into_body();
        assert_eq!(
            read_sse_frame(&mut body_live).await.unwrap().raw,
            ": connected\n\n"
        );

        for (req_id, uid) in [("req-live-foreign", "u-b"), ("req-live-own", "u-a")] {
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": req_id,
                    "user_id": uid,
                    "owner_user_id": uid,
                    "session_id": "sess-C",
                    "created_at": "2026-12-19T10:30:10.000Z",
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6",
                    "in_flight": true,
                }),
                now + 10,
            );
            let proj = crate::live_logs::live_entry_to_row(&raw, &names, now + 10, &raw);
            usage
                .log_stream
                .publish_event(
                    req_id.to_owned(),
                    true,
                    now + 10,
                    format!("live_{req_id}"),
                    raw,
                    None,
                    &proj,
                    now + 10,
                    PublishSource::Inflight,
                )
                .expect("publish live");
        }
        let f_live = read_sse_frame(&mut body_live)
            .await
            .expect("live matched frame");
        let live_row: Value = serde_json::from_str(f_live.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            live_row["requestId"], "req-live-own",
            "tenant A live SSE must match u-a's dual-side session row and skip u-b's foreign row"
        );

        // 3. Tenant A filtering by u-b's private outbound session receives 0 rows (same as list_batch).
        let res_priv = open_stream(
            &state,
            &format!("/api/panel/usage-logs/stream?session_id=out-private&after={epoch}:0"),
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_priv.status(), StatusCode::OK);
        let mut body_priv = res_priv.into_body();
        assert_eq!(
            read_sse_frame(&mut body_priv).await.unwrap().raw,
            ": connected\n\n"
        );
        let leaked = tokio::time::timeout(Duration::from_millis(250), body_priv.frame()).await;
        assert!(
            leaked.is_err(),
            "tenant A filtering by tenant B's outbound session must receive 0 frames"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r4_p1_sse_session_alias_cap_degrades_with_snapshot_required_without_leak_or_drop() {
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
            "usage_logs_r4_p1_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("conn");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at) VALUES
                ('u-a', 'alice@example.com', 'alice', 'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
                ('u-b', 'bob@example.com',   'bob',   'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');",
        )
        .await
        .expect("seed users");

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
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig::default(),
        ));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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
        let names = logview::Names::default();

        let publish_session_row =
            |req_id: &str, uid: &str, sess_id: &str, out_id: Option<&str>, ts: i64| {
                let mut raw_obj = json!({
                    "request_id": req_id,
                    "user_id": uid,
                    "owner_user_id": uid,
                    "session_id": sess_id,
                    "created_at": "2026-12-19T12:00:00.000Z",
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6",
                    "in_flight": true,
                });
                if let Some(out) = out_id {
                    raw_obj["outbound_session_id"] = json!(out);
                }
                let raw = crate::live_logs::normalize_live_raw_entry(&raw_obj, ts);
                let proj = crate::live_logs::live_entry_to_row(&raw, &names, ts, &raw);
                usage
                    .log_stream
                    .publish_event(
                        req_id.to_owned(),
                        true,
                        ts,
                        format!("live_{req_id}"),
                        raw,
                        None,
                        &proj,
                        ts,
                        PublishSource::Inflight,
                    )
                    .expect("publish")
            };

        // 1. Live SSE within default entry cap (1,024 aliases): all owned aliases match,
        //    foreign-tenant rows never leak and never consume Alice's cap, and reused aliases
        //    match without false overflow.
        let res_live = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-A",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_live.status(), StatusCode::OK);
        let mut body_live = res_live.into_body();
        assert_eq!(
            read_sse_frame(&mut body_live).await.unwrap().raw,
            ": connected\n\n"
        );

        for i in 1..=1_024usize {
            let req_id = format!("req-a-{i}");
            let alias = format!("alias-{i}");
            publish_session_row(&req_id, "u-a", &alias, Some("direct-A"), now + i as i64);
            let frame = read_sse_frame(&mut body_live)
                .await
                .expect("expected log frame within cap");
            assert_eq!(
                frame.event.as_deref(),
                Some("log"),
                "alias #{i} within cap must emit log frame, got: {frame:?}"
            );
            let row: Value = serde_json::from_str(frame.data.as_deref().unwrap()).unwrap();
            assert_eq!(row["requestId"], req_id);
        }

        // Foreign tenant event using the same outbound id must neither leak nor burn Alice's cap.
        publish_session_row(
            "req-b-poison",
            "u-b",
            "bob-poison-alias",
            Some("direct-A"),
            now + 2000,
        );
        // Foreign tenant event using Alice's learned client alias must NOT leak.
        publish_session_row("req-b-alias1", "u-b", "alias-1", None, now + 2001);
        // Alice's event using already-learned `alias-1` must still match (no silent drop, no overflow).
        publish_session_row("req-a-reused", "u-a", "alias-1", None, now + 2002);
        let reused_frame = read_sse_frame(&mut body_live)
            .await
            .expect("reused alias frame");
        assert_eq!(reused_frame.event.as_deref(), Some("log"));
        let reused_row: Value =
            serde_json::from_str(reused_frame.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            reused_row["requestId"], "req-a-reused",
            "reused alias must match without cross-tenant leak from u-b"
        );

        // 2. Exceeding entry cap (1,025th distinct alias) MUST emit snapshot_required and close (EOF).
        publish_session_row(
            "req-a-1025",
            "u-a",
            "alias-1025",
            Some("direct-A"),
            now + 2003,
        );
        let ovf_frame = read_sse_frame(&mut body_live)
            .await
            .expect("snapshot_required frame on entry cap overflow");
        assert_eq!(
            ovf_frame.event.as_deref(),
            Some("snapshot_required"),
            "exceeding session alias entry cap must degrade via snapshot_required, got: {ovf_frame:?}"
        );
        assert_eq!(ovf_frame.id, None);
        assert_eq!(
            ovf_frame.data.as_deref(),
            Some(r#"{"code":"snapshot_required"}"#)
        );
        assert!(
            read_sse_frame(&mut body_live).await.is_none(),
            "stream must close immediately after snapshot_required on alias overflow"
        );
        assert!(
            usage.log_stream.metrics_snapshot()["session_alias_overflows"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "session_alias_overflows metric must increment"
        );

        // 3. Exceeding byte cap (256 KiB) with far fewer than 1,024 entries MUST emit snapshot_required & close.
        let res_bytes = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-bytes",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_bytes.status(), StatusCode::OK);
        let mut body_bytes = res_bytes.into_body();
        assert_eq!(
            read_sse_frame(&mut body_bytes).await.unwrap().raw,
            ": connected\n\n"
        );
        let big_pad = "x".repeat(8 * 1024);
        let mut saw_byte_snapshot = false;
        let mut byte_logs_before_overflow = 0usize;
        for i in 1..=40usize {
            let req_id = format!("req-big-{i}");
            let alias = format!("big-{i:04}-{big_pad}");
            publish_session_row(
                &req_id,
                "u-a",
                &alias,
                Some("direct-bytes"),
                now + 3000 + i as i64,
            );
            let frame = read_sse_frame(&mut body_bytes)
                .await
                .expect("frame during byte cap test");
            if frame.event.as_deref() == Some("snapshot_required") {
                assert_eq!(frame.id, None);
                assert!(
                    read_sse_frame(&mut body_bytes).await.is_none(),
                    "stream must close after byte-cap snapshot_required"
                );
                saw_byte_snapshot = true;
                break;
            }
            assert_eq!(frame.event.as_deref(), Some("log"));
            byte_logs_before_overflow += 1;
        }
        assert!(
            saw_byte_snapshot && byte_logs_before_overflow > 0 && byte_logs_before_overflow < 40,
            "byte cap must trigger snapshot_required well before entry cap (logs={byte_logs_before_overflow})"
        );

        // 4. Initial PG load exceeding entry cap degrades cleanly with HTTP 503
        //    (`session_filter_too_large` + `Retry-After: 60`) so the frontend falls back to
        //    polling instead of looping on 409, while list_batch remains unaffected.
        c.batch_execute(
            "INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model)
             SELECT 'pg-row-' || g, 'pg-req-' || g, '2026-12-19T12:10:00.000Z', 'u-a', 'pg-alias-' || g, 'direct-pg-full', 200, '/v1/messages', 'claude-sonnet-4-6'
             FROM generate_series(1, 1025) AS g;",
        )
        .await
        .expect("seed 1025 pg aliases");

        let res_pg_ovf = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-pg-full",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(
            res_pg_ovf.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "SSE initial PG alias load exceeding cap must degrade with HTTP 503 session_filter_too_large"
        );
        assert_eq!(
            res_pg_ovf
                .headers()
                .get(http::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("60")
        );
        let body_503 = res_pg_ovf
            .into_body()
            .collect()
            .await
            .expect("collect 503")
            .to_bytes();
        let v_503: Value = serde_json::from_slice(&body_503).expect("json 503");
        assert_eq!(v_503["ok"], false);
        assert_eq!(v_503["code"], "session_filter_too_large");

        let mut list_fl = serde_json::Map::new();
        list_fl.insert("owner_user_id".into(), json!("u-a"));
        list_fl.insert("session_id".into(), json!("direct-pg-full"));
        list_fl.insert("limit".into(), json!(10));
        let page = super::list_batch(&usage, &list_fl)
            .await
            .expect("list_batch unaffected by SSE alias cap");
        assert_eq!(
            page["logs"].as_array().map(Vec::len),
            Some(10),
            "list_batch must retain unbounded session resolution semantics"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r4_p2_tombstone_overflow_recovers_via_coalesced_epoch_reset() {
        let h = make_harness(UsageLogStreamConfig {
            ring_capacity: 16,
            inflight_tracker_max_entries: 2,
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();
        let epoch1 = h.usage.log_stream.current_epoch();

        // Fill 2 active + 65,536 tombstones (total 65,538 in-flight requests): still below overflow.
        let tiny_raw = json!({
            "in_flight": true,
            "path": "/v1/messages",
            "model": "claude-sonnet-4-6"
        });
        let tiny_proj = json!({
            "in_flight": true,
            "inFlight": true,
            "model": "claude-sonnet-4-6"
        });
        for i in 1..=65_538u64 {
            h.usage
                .log_stream
                .publish_event(
                    format!("req-tomb-{i}"),
                    true,
                    now + i as i64,
                    format!("live_req-tomb-{i}"),
                    tiny_raw.clone(),
                    None,
                    &tiny_proj,
                    now + i as i64,
                    PublishSource::Inflight,
                )
                .expect("publish inflight before tombstone overflow");
        }
        assert_eq!(h.usage.log_stream.current_epoch(), epoch1);
        assert_eq!(
            h.usage
                .log_stream
                .metrics()
                .epoch_resets
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );

        // Attach a live subscriber right before the 65,539th request triggers tombstone overflow.
        let mut sub_before = h
            .usage
            .log_stream
            .subscribe(None, now + 70_000)
            .expect("subscribe before overflow");

        // 65,539th in-flight request overflows MAX_EVICTED_ACTIVE_TOMBSTONES (65,536).
        let _ = h.usage.log_stream.publish_event(
            "req-tomb-65539".to_owned(),
            true,
            now + 70_001,
            "live_req-tomb-65539".to_owned(),
            tiny_raw.clone(),
            None,
            &tiny_proj,
            now + 70_001,
            PublishSource::Inflight,
        );

        let epoch2 = h.usage.log_stream.current_epoch();
        assert_ne!(
            epoch2, epoch1,
            "tombstone overflow must rotate epoch via reset_epoch_coalesced instead of sticking in permanent 409"
        );
        assert_eq!(
            h.usage
                .log_stream
                .metrics()
                .epoch_resets
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "tombstone overflow must trigger a single coalesced epoch reset"
        );
        let sig = sub_before
            .rx
            .try_recv()
            .expect("live subscriber must receive SnapshotRequired on tombstone overflow");
        assert!(
            matches!(
                sig,
                crate::usage_log_stream::BroadcastItem::SnapshotRequired
            ),
            "expected BroadcastItem::SnapshotRequired, got: {sig:?}"
        );

        // Old epoch1 cursor MUST return 409 Conflict.
        let res_old = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={epoch1}:65538"),
            None,
            None,
        )
        .await;
        assert_eq!(res_old.status(), StatusCode::CONFLICT);

        // Finish requests and publish > ring_capacity terminal events in the new epoch2.
        let mut prev_cursor = String::new();
        let mut last_cursor = String::new();
        for i in 1..=20u64 {
            let raw = ec::enrich_log_row(&json!({
                "id": format!("row-rec-{i}"),
                "request_id": format!("req-tomb-{i}"),
                "created_at": "2026-12-19T12:20:00.000Z",
                "path": "/v1/messages",
                "model": "claude-sonnet-4-6",
                "status": 200,
            }));
            let mut proj =
                logview::to_usage_log_row(&raw, &logview::Names::default(), vec![], &[], &[]);
            proj["in_flight"] = json!(false);
            proj["inFlight"] = json!(false);
            let ev = h
                .usage
                .log_stream
                .publish_event(
                    format!("req-tomb-{i}"),
                    false,
                    now + 80_000 + i as i64,
                    format!("row-rec-{i}"),
                    raw,
                    None,
                    &proj,
                    now + 80_000 + i as i64,
                    PublishSource::Committed,
                )
                .expect("publish terminal in epoch2");
            assert_eq!(ev.epoch, epoch2);
            if i == 19 {
                prev_cursor = ev.cursor.clone();
            } else if i == 20 {
                last_cursor = ev.cursor.clone();
            }
        }

        // New cursor in epoch2 MUST resume cleanly with HTTP 200 OK!
        let res_ok = open_stream(
            &h.state,
            &format!("/api/panel/usage-logs/stream?after={prev_cursor}"),
            None,
            None,
        )
        .await;
        assert_eq!(
            res_ok.status(),
            StatusCode::OK,
            "new cursor after tombstone-overflow epoch reset must resume with 200 OK"
        );
        let mut body = res_ok.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );
        let f_last = read_sse_frame(&mut body)
            .await
            .expect("epoch2 replay frame");
        assert_eq!(f_last.event.as_deref(), Some("log"));
        assert_eq!(f_last.id.as_deref(), Some(last_cursor.as_str()));
    }

    #[tokio::test]
    async fn r5_p1_persistent_session_alias_overflow_degrades_to_503_and_recovers_to_live() {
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
            "usage_logs_r5_p1_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("conn");
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at) VALUES
                ('u-a', 'alice@example.com', 'alice', 'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
                ('u-b', 'bob@example.com',   'bob',   'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model)
             SELECT 'pg-row-' || g, 'pg-req-' || g, '2026-12-19T12:10:00.000Z', 'u-a', 'pg-alias-' || g, 'direct-r5', 200, '/v1/messages', 'claude-sonnet-4-6'
             FROM generate_series(1, 1025) AS g;
             INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model)
             SELECT 'pg-long-' || g, 'pg-lreq-' || g, '2026-12-19T12:11:00.000Z', 'u-a', 'long-' || g || '-' || repeat('x', 320), 'direct-r5-bytes', 200, '/v1/messages', 'claude-sonnet-4-6'
             FROM generate_series(1, 700) AS g;",
        )
        .await
        .expect("seed pg");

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
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig::default(),
        ));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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
        let epoch = usage.log_stream.current_epoch();

        // 1. Persistent 1,025 aliases: with/without cursor and narrowed filters MUST return HTTP 503
        //    (explicit degrade to polling with Retry-After: 60), NEVER a 409 retry loop.
        for path in [
            "/api/panel/usage-logs/stream?session_id=direct-r5".to_owned(),
            format!("/api/panel/usage-logs/stream?session_id=direct-r5&after={epoch}:0"),
            "/api/panel/usage-logs/stream?session_id=direct-r5&model=claude-sonnet-4-6".to_owned(),
            "/api/panel/usage-logs/stream?session_id=direct-r5&request_id=pg-req-1".to_owned(),
        ] {
            let res = open_stream(&state, &path, Some(&tok_a), None).await;
            assert_eq!(
                res.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "persistent alias overflow on {path} must return 503 (not 409 loop)"
            );
            assert_eq!(
                res.headers()
                    .get(http::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("60"),
                "503 degrade response must set Retry-After: 60"
            );
            let bytes = res.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["ok"], false);
            assert_eq!(body["code"], "session_filter_too_large");
            assert_eq!(body["error"]["code"], "session_filter_too_large");
        }
        assert_eq!(
            usage
                .log_stream
                .metrics()
                .conflict_409
                .load(std::sync::atomic::Ordering::Relaxed),
            0,
            "503 polling degrade must not increment conflict_409"
        );

        // 2. Long alias IDs exceeding 256 KiB byte budget (700 < 1,024 entries) also return 503.
        let res_bytes = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-r5-bytes",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(
            res_bytes.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "long alias IDs exceeding byte cap must return 503 session_filter_too_large"
        );
        let bytes_body: Value =
            serde_json::from_slice(&res_bytes.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(bytes_body["code"], "session_filter_too_large");

        // List API remains completely unaffected while SSE is degraded.
        let mut list_fl = serde_json::Map::new();
        list_fl.insert("owner_user_id".into(), json!("u-a"));
        list_fl.insert("session_id".into(), json!("direct-r5"));
        list_fl.insert("limit".into(), json!(10));
        let page = super::list_batch(&usage, &list_fl)
            .await
            .expect("list_batch");
        assert_eq!(page["logs"].as_array().map(Vec::len), Some(10));

        // 3. Recovery: once aliases drop back to 1,024, handshake returns 200 and live SSE works
        //    with full tenant isolation.
        c.execute("DELETE FROM usage_logs WHERE id = 'pg-row-1025'", &[])
            .await
            .expect("delete 1025th alias");
        let res_rec = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-r5",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(
            res_rec.status(),
            StatusCode::OK,
            "once PG aliases return within 1,024, SSE handshake must recover to 200 live"
        );
        let mut body_rec = res_rec.into_body();
        assert_eq!(
            read_sse_frame(&mut body_rec).await.unwrap().raw,
            ": connected\n\n"
        );

        let names = logview::Names::default();
        for (req_id, uid) in [("req-r5-foreign", "u-b"), ("req-r5-own", "u-a")] {
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": req_id,
                    "user_id": uid,
                    "owner_user_id": uid,
                    "session_id": "pg-alias-1",
                    "created_at": "2026-12-19T12:15:00.000Z",
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6",
                    "in_flight": true,
                }),
                now + 50,
            );
            let proj = crate::live_logs::live_entry_to_row(&raw, &names, now + 50, &raw);
            usage
                .log_stream
                .publish_event(
                    req_id.to_owned(),
                    true,
                    now + 50,
                    format!("live_{req_id}"),
                    raw,
                    None,
                    &proj,
                    now + 50,
                    PublishSource::Inflight,
                )
                .expect("publish");
        }
        let frame = read_sse_frame(&mut body_rec)
            .await
            .expect("recovered live frame");
        assert_eq!(frame.event.as_deref(), Some("log"));
        let row: Value = serde_json::from_str(frame.data.as_deref().unwrap()).unwrap();
        assert_eq!(
            row["requestId"], "req-r5-own",
            "recovered live SSE must match u-a alias and block u-b foreign row"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r5_p2_dirty_whitespace_aliases_do_not_truncate_valid_aliases_before_limit() {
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
            "usage_logs_r5_p2_{}_{}",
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
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let c = pool.get().await.expect("conn");
        // Seed 2,100 distinct dirty aliases containing vertical tab (\x0b), form feed (\x0c),
        // NBSP (\u00A0), ideographic space (\u3000), and whitespace-padded '第三方', PLUS 900
        // valid aliases for u-a under outbound_session_id = 'direct-dirty'.
        c.batch_execute(
            "INSERT INTO users (id, email, username, password_hash, role, status, created_at, updated_at) VALUES
                ('u-a', 'alice@example.com', 'alice', 'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z'),
                ('u-b', 'bob@example.com',   'bob',   'h', 'user', 'active', '2026-12-19T00:00:00.000Z', '2026-12-19T00:00:00.000Z');
             INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model)
             SELECT
                'dirty-' || g,
                'req-dirty-' || g,
                '2026-12-19T12:00:00.000Z',
                'u-a',
                CASE (g % 4)
                    WHEN 0 THEN repeat(chr(11), (g / 4) + 1)
                    WHEN 1 THEN repeat(chr(12), (g / 4) + 1)
                    WHEN 2 THEN chr(11) || repeat(' ', (g / 4) + 1) || '第三方' || chr(12)
                    ELSE repeat(chr(160), (g / 4) + 1) || chr(12288)
                END,
                'direct-dirty',
                200,
                '/v1/messages',
                'claude-sonnet-4-6'
             FROM generate_series(1, 2100) AS g;
             INSERT INTO usage_logs (id, request_id, created_at, user_id, session_id, outbound_session_id, status, path, model)
             SELECT
                'valid-' || g,
                'req-valid-' || g,
                '2026-12-19T12:05:00.000Z',
                'u-a',
                'valid-alias-' || g,
                'direct-dirty',
                200,
                '/v1/messages',
                'claude-sonnet-4-6'
             FROM generate_series(1, 900) AS g;",
        )
        .await
        .expect("seed 2100 dirty + 900 valid aliases");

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
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig::default(),
        ));
        let state = PanelStateBuilder::new(
            config,
            Arc::new(MemorySettings::new()),
            users,
            Arc::new(MemorySessions::new()),
        )
        .usage(Arc::clone(&usage))
        .build();
        let now = state.now();
        let tok_a = state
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

        let res = open_stream(
            &state,
            "/api/panel/usage-logs/stream?session_id=direct-dirty",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(
            res.status(),
            StatusCode::OK,
            "900 valid aliases + 2100 dirty whitespace aliases must open 200 OK"
        );
        let mut body = res.into_body();
        assert_eq!(
            read_sse_frame(&mut body).await.unwrap().raw,
            ": connected\n\n"
        );

        let names = logview::Names::default();
        // Publish 100 live events for u-a referencing valid aliases 801..=900 (plus 1 foreign u-b event).
        let raw_foreign = crate::live_logs::normalize_live_raw_entry(
            &json!({
                "request_id": "req-live-foreign",
                "user_id": "u-b",
                "owner_user_id": "u-b",
                "session_id": "valid-alias-801",
                "created_at": "2026-12-19T12:10:00.000Z",
                "path": "/v1/messages",
                "model": "claude-sonnet-4-6",
                "in_flight": true,
            }),
            now + 1,
        );
        let proj_foreign =
            crate::live_logs::live_entry_to_row(&raw_foreign, &names, now + 1, &raw_foreign);
        usage
            .log_stream
            .publish_event(
                "req-live-foreign".to_owned(),
                true,
                now + 1,
                "live_req-live-foreign".to_owned(),
                raw_foreign,
                None,
                &proj_foreign,
                now + 1,
                PublishSource::Inflight,
            )
            .expect("publish foreign");

        for i in 801..=900usize {
            let req_id = format!("req-live-{i}");
            let raw = crate::live_logs::normalize_live_raw_entry(
                &json!({
                    "request_id": req_id,
                    "user_id": "u-a",
                    "owner_user_id": "u-a",
                    "session_id": format!("valid-alias-{i}"),
                    "created_at": "2026-12-19T12:10:01.000Z",
                    "path": "/v1/messages",
                    "model": "claude-sonnet-4-6",
                    "in_flight": true,
                }),
                now + i as i64,
            );
            let proj = crate::live_logs::live_entry_to_row(&raw, &names, now + i as i64, &raw);
            usage
                .log_stream
                .publish_event(
                    req_id.clone(),
                    true,
                    now + i as i64,
                    format!("live_{req_id}"),
                    raw,
                    None,
                    &proj,
                    now + i as i64,
                    PublishSource::Inflight,
                )
                .expect("publish valid live");
        }

        let mut got = Vec::with_capacity(100);
        while got.len() < 100 {
            let Some(frame) = tokio::time::timeout(Duration::from_millis(500), body.frame())
                .await
                .ok()
                .flatten()
            else {
                break;
            };
            let bytes = frame.expect("ok frame").into_data().expect("data");
            let raw = std::str::from_utf8(&bytes).unwrap();
            if raw.contains("event: snapshot_required") {
                panic!("unexpected snapshot_required when only 900 valid aliases exist");
            }
            if let Some(data_line) = raw.lines().find_map(|l| l.strip_prefix("data: ")) {
                let row: Value = serde_json::from_str(data_line).unwrap();
                got.push(row["requestId"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(
            got.len(),
            100,
            "tenant live SSE must receive all 100 matching rows without LIMIT truncation by dirty whitespace aliases"
        );
        assert!(
            !got.iter().any(|id| id == "req-live-foreign"),
            "foreign tenant row must never leak"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r9_p2_2_cursorless_handshake_tracks_visible_inflight_and_emits_log_remove_with_tenant_isolation_and_cap()
     {
        let h = make_harness(UsageLogStreamConfig {
            batch_window: Duration::from_millis(10),
            ..UsageLogStreamConfig::default()
        });
        let now = h.state.now();

        // Cold-start gateway_inflight backing store (0 prior SSE events in RingState).
        let gw_rows: Arc<parking_lot::Mutex<Vec<Value>>> = Arc::new(parking_lot::Mutex::new(vec![
            json!({
                "request_id": "req-r9-p2-2-ok",
                "in_flight": true,
                "started_at": now - 500,
                "model": "ok",
                "requested_model": "ok",
                "user_id": "u-a",
                "phase": "routing",
            }),
            json!({
                "request_id": "req-r9-p2-2-foreign",
                "in_flight": true,
                "started_at": now - 400,
                "model": "ok",
                "requested_model": "ok",
                "user_id": "u-b",
                "phase": "routing",
            }),
        ]));
        let gw_reader = Arc::clone(&gw_rows);
        h.usage
            .live
            .gateway_inflight
            .get_or_init(|| Box::new(move || gw_reader.lock().clone()));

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

        // 1. Cold-start cursorless SSE handshake for admin & tenant A with `model=ok`.
        let res_admin = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?model=ok",
            None,
            None,
        )
        .await;
        assert_eq!(res_admin.status(), StatusCode::OK);
        let mut body_admin = res_admin.into_body();
        assert_eq!(
            read_sse_frame(&mut body_admin)
                .await
                .expect("admin connected")
                .raw,
            ": connected\n\n"
        );

        let res_a = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?model=ok",
            Some(&tok_a),
            None,
        )
        .await;
        assert_eq!(res_a.status(), StatusCode::OK);
        let mut body_a = res_a.into_body();
        assert_eq!(
            read_sse_frame(&mut body_a)
                .await
                .expect("tenant A connected")
                .raw,
            ": connected\n\n"
        );

        // 2. Both in-flight requests finish with `model = "other"` (no longer matching `model=ok`),
        //    followed by a matching fence request `req-r9-p2-2-fence` (`model = "ok"`, `user_id = "user-a"`).
        gw_rows.lock().clear();
        h.usage.log_stream.notify_live_recent(
            "req-r9-p2-2-ok".into(),
            json!({
                "request_id": "req-r9-p2-2-ok",
                "in_flight": false,
                "status": 200,
                "model": "other",
                "requested_model": "other",
                "user_id": "u-a",
                "completed_at": now + 100,
                "_live_recent_only": true,
            }),
            now + 100,
        );
        h.usage.log_stream.notify_live_recent(
            "req-r9-p2-2-foreign".into(),
            json!({
                "request_id": "req-r9-p2-2-foreign",
                "in_flight": false,
                "status": 200,
                "model": "other",
                "requested_model": "other",
                "user_id": "u-b",
                "completed_at": now + 110,
                "_live_recent_only": true,
            }),
            now + 110,
        );
        h.usage.log_stream.notify_live_recent(
            "req-r9-p2-2-fence".into(),
            json!({
                "request_id": "req-r9-p2-2-fence",
                "in_flight": false,
                "status": 200,
                "model": "ok",
                "requested_model": "ok",
                "user_id": "u-a",
                "completed_at": now + 120,
                "_live_recent_only": true,
            }),
            now + 120,
        );
        h.usage.log_stream.flush_pending().await;

        // Admin MUST receive log_remove for both `req-r9-p2-2-ok` and `req-r9-p2-2-foreign` before fence.
        let mut admin_removes = Vec::new();
        loop {
            let f = tokio::time::timeout(Duration::from_secs(2), read_sse_frame(&mut body_admin))
                .await
                .expect("admin frame timeout")
                .expect("admin frame");
            if f.event.as_deref() == Some("log_remove") {
                let v: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
                admin_removes.push(v["requestId"].as_str().unwrap().to_owned());
            } else if f.event.as_deref() == Some("log") {
                let v: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
                if v["requestId"] == "req-r9-p2-2-fence" {
                    break;
                }
            }
        }
        assert!(
            admin_removes.iter().any(|id| id == "req-r9-p2-2-ok"),
            "admin cursorless handshake must emit log_remove for req-r9-p2-2-ok before fence, got {admin_removes:?}"
        );
        assert!(
            admin_removes.iter().any(|id| id == "req-r9-p2-2-foreign"),
            "admin cursorless handshake must emit log_remove for req-r9-p2-2-foreign before fence, got {admin_removes:?}"
        );

        // Tenant A MUST receive log_remove ONLY for `req-r9-p2-2-ok`, NEVER for `req-r9-p2-2-foreign`!
        let mut a_removes = Vec::new();
        loop {
            let f = tokio::time::timeout(Duration::from_secs(2), read_sse_frame(&mut body_a))
                .await
                .expect("tenant A frame timeout")
                .expect("tenant A frame");
            if f.event.as_deref() == Some("log_remove") {
                let v: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
                a_removes.push(v["requestId"].as_str().unwrap().to_owned());
            } else if f.event.as_deref() == Some("log") {
                let v: Value = serde_json::from_str(f.data.as_deref().unwrap()).unwrap();
                if v["requestId"] == "req-r9-p2-2-fence" {
                    break;
                }
            }
        }
        assert_eq!(
            a_removes,
            vec!["req-r9-p2-2-ok".to_owned()],
            "tenant A must receive log_remove ONLY for its own visible in-flight request (no cross-tenant leak)"
        );

        // 3. 4,096 cap & safe snapshot degradation on cursorless handshake.
        {
            let mut rows = gw_rows.lock();
            rows.clear();
            for i in 0..4_097usize {
                rows.push(json!({
                    "request_id": format!("req-r9-cap-{i:04}"),
                    "in_flight": true,
                    "started_at": now - 100,
                    "model": "ok",
                    "requested_model": "ok",
                    "phase": "routing",
                }));
            }
        }
        let res_cap = open_stream(
            &h.state,
            "/api/panel/usage-logs/stream?model=ok",
            None,
            None,
        )
        .await;
        assert_eq!(res_cap.status(), StatusCode::OK);
        let mut body_cap = res_cap.into_body();
        assert_eq!(
            read_sse_frame(&mut body_cap)
                .await
                .expect("cap connected")
                .raw,
            ": connected\n\n"
        );
        let f_snap = tokio::time::timeout(Duration::from_secs(2), read_sse_frame(&mut body_cap))
            .await
            .expect("cap snapshot_required timeout")
            .expect("cap snapshot_required frame");
        assert_eq!(f_snap.event.as_deref(), Some("snapshot_required"));
        assert!(f_snap.id.is_none());
        assert_eq!(
            f_snap.data.as_deref(),
            Some(r#"{"code":"snapshot_required"}"#)
        );
        assert!(
            tokio::time::timeout(Duration::from_secs(2), read_sse_frame(&mut body_cap))
                .await
                .expect("cap EOF timeout")
                .is_none(),
            "stream must close cleanly after snapshot_required when 4096 tracking cap is exceeded"
        );
    }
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
