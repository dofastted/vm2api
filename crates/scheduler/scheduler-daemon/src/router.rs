use crate::auth::require_internal_token;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use scheduler_core::SchedulerEngine;
use scheduler_proto::{
    AcquireRequest, AcquireResponse, BootstrapRequest, BootstrapResponse, CacheInvalidateRequest,
    CacheInvalidateResponse, CommitRequest, CommitResponse, ConfigSyncRequest, ConfigSyncResponse,
    ContinuingNodesQuery, ContinuingNodesResponse, DrainRequest, DrainResponse, ExplainResponse,
    HealthBreakerResetRequest, HealthBreakerResetResponse, HealthCredentialReplacedRequest,
    HealthCredentialReplacedResponse, HealthObserveRequest, HealthObserveResponse, HealthResponse,
    HealthShadowReportResponse, HeartbeatRequest, HeartbeatResponse, LeaseId, LiveSnapshotResponse,
    ReleaseOutcome, ReleaseRequest, ReleaseResponse, ScheduleError, SchedulerEvent,
    StickyDeleteResponse, StickyListResponse, StickyQuery, SwitchRequest, TelemetryBatchRequest,
    TelemetryBatchResponse, UnrestRequest, UnrestResponse,
};
use serde::Deserialize;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::broadcast;

pub trait CacheInvalidationSink: Send + Sync + 'static {
    fn invalidate_prefixes(&self, prefixes: &[String], reason: Option<&str>) -> usize;
}

#[derive(Clone)]
pub struct AppState {
    pub engine: Arc<SchedulerEngine>,
    pub cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
}

pub struct ApiError(pub ScheduleError);

impl From<ScheduleError> for ApiError {
    fn from(value: ScheduleError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.0.http_status_code())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let retry_after = self.0.retry_after_sec();
        let mut resp = (status, Json(self.0.to_envelope())).into_response();
        if let Some(sec) = retry_after {
            if let Ok(val) = HeaderValue::from_str(&sec.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
        }
        resp
    }
}

/// Body limit for the internal control-plane API.
///
/// axum's default is 2 MiB, but bootstrap carries every live sticky binding plus the full
/// config snapshot (about 370 B per binding), so ~6k bindings already exceeded it and the
/// scheduler stayed fail-closed after every restart. This API is reachable only through the
/// local UDS with the internal token, so a generous cap is safe.
const INTERNAL_BODY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

pub fn build_router(engine: Arc<SchedulerEngine>, internal_token: Arc<String>) -> Router {
    build_router_with_cache_sink(engine, internal_token, None)
}

pub fn build_router_with_cache_sink(
    engine: Arc<SchedulerEngine>,
    internal_token: Arc<String>,
    cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
) -> Router {
    let state = AppState { engine, cache_sink };

    Router::new()
        .route("/internal/v1/health", get(handle_health))
        .route("/internal/v1/live", get(handle_live))
        .route("/internal/v1/bootstrap", post(handle_bootstrap))
        .route("/internal/v1/config/sync", post(handle_config_sync))
        .route("/internal/v1/nodes/telemetry", post(handle_telemetry))
        .route("/internal/v1/schedule/acquire", post(handle_acquire))
        .route("/internal/v1/schedule/switch", post(handle_switch))
        .route("/internal/v1/schedule/heartbeat", post(handle_heartbeat))
        .route("/internal/v1/schedule/commit", post(handle_commit))
        .route("/internal/v1/schedule/release", post(handle_release))
        .route("/internal/v1/schedule/explain", post(handle_explain))
        .route("/internal/v1/persistence/drain", post(handle_drain))
        .route(
            "/internal/v1/sticky",
            get(handle_get_sticky).delete(handle_delete_sticky),
        )
        .route(
            "/internal/v1/daily-session/continuing",
            get(handle_get_daily_continuing),
        )
        .route("/internal/v1/admin/unrest", post(handle_unrest))
        .route("/internal/v1/health/observe", post(handle_health_observe))
        .route(
            "/internal/v1/health/credential-replaced",
            post(handle_health_credential_replaced),
        )
        .route(
            "/internal/v1/health/shadow-report",
            get(handle_health_shadow_report),
        )
        .route(
            "/internal/v1/health/breaker/reset",
            post(handle_health_breaker_reset),
        )
        .route(
            "/internal/v1/cache/invalidate",
            post(handle_cache_invalidate),
        )
        .route("/internal/v1/events", get(handle_events))
        .layer(middleware::from_fn_with_state(
            internal_token,
            require_internal_token,
        ))
        .layer(DefaultBodyLimit::max(INTERNAL_BODY_LIMIT_BYTES))
        .with_state(state)
}

async fn handle_health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(state.engine.health())
}

async fn handle_live(State(state): State<AppState>) -> Json<LiveSnapshotResponse> {
    Json(state.engine.live_snapshot())
}

async fn handle_bootstrap(
    State(state): State<AppState>,
    Json(req): Json<BootstrapRequest>,
) -> Json<BootstrapResponse> {
    Json(state.engine.bootstrap(req))
}

async fn handle_config_sync(
    State(state): State<AppState>,
    Json(req): Json<ConfigSyncRequest>,
) -> Json<ConfigSyncResponse> {
    Json(state.engine.sync_config(req))
}

async fn handle_telemetry(
    State(state): State<AppState>,
    Json(req): Json<TelemetryBatchRequest>,
) -> Json<TelemetryBatchResponse> {
    Json(state.engine.update_telemetry(req))
}

async fn handle_acquire(
    State(state): State<AppState>,
    Json(req): Json<AcquireRequest>,
) -> Result<Response, ApiError> {
    let resp = state.engine.acquire(req).await.map_err(ApiError)?;
    lease_guarded_json_response(Arc::clone(&state.engine), resp)
}

async fn handle_switch(
    State(state): State<AppState>,
    Json(req): Json<SwitchRequest>,
) -> Result<Response, ApiError> {
    let resp = state.engine.switch(req).await.map_err(ApiError)?;
    lease_guarded_json_response(Arc::clone(&state.engine), resp)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum LeaseDeliveryPhase {
    Payload,
    FlushPayload,
    TrailerNewline,
    FlushTrailer,
    Eof,
}

/// Response body guard for `/internal/v1/schedule/{acquire,switch}`.
///
/// Prevents post-`finalize_reserved_slot` orphan leases when the HTTP/UDS peer disconnects
/// or times out right as a lease is minted:
/// 1. Yields the serialized JSON payload (`Payload -> FlushPayload`), then yields `Poll::Pending`
///    once (`FlushPayload -> TrailerNewline`) so Hyper flushes chunk #1 to the kernel socket
///    (immediately catching UDS `EPIPE` or TCP `RST`).
/// 2. Yields a single JSON whitespace byte `b"\n"` (`TrailerNewline -> FlushTrailer`) and flushes
///    again (`FlushTrailer -> Eof`) so TCP half-closed peers that `RST` in response to chunk #1
///    surface `ECONNRESET`/`EPIPE` before EOF.
/// 3. Marks `delivered = true` only when Hyper polls `Eof` after both writes succeeded. If Hyper
///    drops the response earlier (response abandoned or socket write error), `Drop` immediately
///    releases the lease, freeing both the VM slot and `SessionGate`.
struct LeaseDeliveryStream {
    engine: Arc<SchedulerEngine>,
    lease_id: LeaseId,
    payload: Option<Bytes>,
    phase: LeaseDeliveryPhase,
    delivered: bool,
}

impl LeaseDeliveryStream {
    fn new(engine: Arc<SchedulerEngine>, lease_id: LeaseId, payload: Bytes) -> Self {
        Self {
            engine,
            lease_id,
            payload: Some(payload),
            phase: LeaseDeliveryPhase::Payload,
            delivered: false,
        }
    }
}

impl Stream for LeaseDeliveryStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.phase {
            LeaseDeliveryPhase::Payload => {
                self.phase = LeaseDeliveryPhase::FlushPayload;
                if let Some(bytes) = self.payload.take() {
                    Poll::Ready(Some(Ok(bytes)))
                } else {
                    self.delivered = true;
                    Poll::Ready(None)
                }
            }
            LeaseDeliveryPhase::FlushPayload => {
                self.phase = LeaseDeliveryPhase::TrailerNewline;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            LeaseDeliveryPhase::TrailerNewline => {
                self.phase = LeaseDeliveryPhase::FlushTrailer;
                Poll::Ready(Some(Ok(Bytes::from_static(b"\n"))))
            }
            LeaseDeliveryPhase::FlushTrailer => {
                self.phase = LeaseDeliveryPhase::Eof;
                cx.waker().wake_by_ref();
                Poll::Pending
            }
            LeaseDeliveryPhase::Eof => {
                self.delivered = true;
                Poll::Ready(None)
            }
        }
    }
}

impl Drop for LeaseDeliveryStream {
    fn drop(&mut self) {
        if !self.delivered {
            self.engine.release(ReleaseRequest {
                lease_id: self.lease_id.clone(),
                outcome: ReleaseOutcome::Aborted,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: Some("http_acquire_response_dropped".to_owned()),
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });
        }
    }
}

fn lease_guarded_json_response(
    engine: Arc<SchedulerEngine>,
    resp: AcquireResponse,
) -> Result<Response, ApiError> {
    let lease_id = resp.lease_id.clone();
    let payload = match serde_json::to_vec(&resp) {
        Ok(bytes) => Bytes::from(bytes),
        Err(err) => {
            engine.release(ReleaseRequest {
                lease_id,
                outcome: ReleaseOutcome::Aborted,
                http_status: None,
                error_class: None,
                error_signature: None,
                error_message: Some(format!("acquire_response_serialize_failed: {err}")),
                retry_after_sec: None,
                ttft_ms: None,
                tokens_used: None,
                quota_headers: None,
                cooldown_scope: None,
                exit_id: None,
                ..Default::default()
            });
            return Err(ApiError(ScheduleError::BadRequest(format!(
                "failed to serialize acquire response: {err}"
            ))));
        }
    };
    let stream = LeaseDeliveryStream::new(engine, lease_id, payload);
    let mut response = Response::new(Body::from_stream(stream));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    Ok(response)
}

async fn handle_heartbeat(
    State(state): State<AppState>,
    Json(req): Json<HeartbeatRequest>,
) -> Json<HeartbeatResponse> {
    Json(state.engine.heartbeat(req))
}

async fn handle_commit(
    State(state): State<AppState>,
    Json(req): Json<CommitRequest>,
) -> Json<CommitResponse> {
    Json(state.engine.commit(req))
}

async fn handle_release(
    State(state): State<AppState>,
    Json(req): Json<ReleaseRequest>,
) -> Json<ReleaseResponse> {
    Json(state.engine.release(req))
}

async fn handle_explain(
    State(state): State<AppState>,
    Json(req): Json<AcquireRequest>,
) -> Result<Json<ExplainResponse>, ApiError> {
    state.engine.explain(req).await.map(Json).map_err(ApiError)
}

async fn handle_drain(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<DrainResponse>, ApiError> {
    let req: DrainRequest = if body.is_empty() {
        DrainRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError(ScheduleError::BadRequest(format!("invalid json: {e}"))))?
    };
    state
        .engine
        .drain_persistence(req)
        .map(Json)
        .map_err(ApiError)
}

async fn handle_get_sticky(
    State(state): State<AppState>,
    Query(query): Query<StickyQuery>,
) -> Json<StickyListResponse> {
    Json(state.engine.query_sticky(&query))
}

async fn handle_get_daily_continuing(
    State(state): State<AppState>,
    Query(query): Query<ContinuingNodesQuery>,
) -> Json<ContinuingNodesResponse> {
    let continuing_node_keys = state.engine.continuing_node_keys_for_session(
        query.session_id.as_str(),
        query
            .platform
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    );
    Json(ContinuingNodesResponse {
        ok: true,
        session_id: query.session_id,
        continuing_node_keys,
    })
}

async fn handle_delete_sticky(
    State(state): State<AppState>,
    Query(mut query): Query<StickyQuery>,
    body: Bytes,
) -> Result<Json<StickyDeleteResponse>, ApiError> {
    if !body.is_empty() {
        let body_q: StickyQuery = serde_json::from_slice(&body)
            .map_err(|e| ApiError(ScheduleError::BadRequest(format!("invalid json: {e}"))))?;
        query.identity_id = body_q.identity_id.or(query.identity_id);
        query.node_id = body_q.node_id.or(query.node_id);
        query.node_type = body_q.node_type.or(query.node_type);
        if body_q.pool_id.is_some() {
            query.pool_id = body_q.pool_id;
        }
        if body_q.scope_kind.is_some() {
            query.scope_kind = body_q.scope_kind;
        }
        if body_q.model_family.is_some() {
            query.model_family = body_q.model_family;
        }
        if body_q.machine_id.is_some() {
            query.machine_id = body_q.machine_id;
        }
        if body_q.session_id.is_some() {
            query.session_id = body_q.session_id;
        }
        if body_q.node_key.is_some() {
            query.node_key = body_q.node_key;
        }
        if body_q.record_reset.is_some() {
            query.record_reset = body_q.record_reset;
        }
    }
    Ok(Json(state.engine.delete_sticky(&query)))
}

async fn handle_unrest(
    State(state): State<AppState>,
    Json(req): Json<UnrestRequest>,
) -> Json<UnrestResponse> {
    Json(state.engine.unrest(req))
}

async fn handle_health_observe(
    State(state): State<AppState>,
    Json(req): Json<HealthObserveRequest>,
) -> Json<HealthObserveResponse> {
    Json(state.engine.observe_health(req))
}

async fn handle_health_credential_replaced(
    State(state): State<AppState>,
    Json(req): Json<HealthCredentialReplacedRequest>,
) -> Json<HealthCredentialReplacedResponse> {
    Json(state.engine.credential_replaced(req))
}

async fn handle_health_shadow_report(
    State(state): State<AppState>,
) -> Json<HealthShadowReportResponse> {
    Json(state.engine.health_shadow_report())
}

async fn handle_health_breaker_reset(
    State(state): State<AppState>,
    Json(req): Json<HealthBreakerResetRequest>,
) -> Json<HealthBreakerResetResponse> {
    Json(state.engine.reset_health_breaker(req))
}

async fn handle_cache_invalidate(
    State(state): State<AppState>,
    Json(req): Json<CacheInvalidateRequest>,
) -> Json<CacheInvalidateResponse> {
    let invalidated = state
        .cache_sink
        .as_ref()
        .map(|sink| sink.invalidate_prefixes(&req.prefixes, req.reason.as_deref()))
        .unwrap_or(0);
    Json(CacheInvalidateResponse {
        ok: true,
        invalidated,
    })
}

#[derive(Deserialize, Default)]
struct EventsQuery {
    #[serde(default)]
    after: Option<String>,
}

async fn handle_events(
    State(state): State<AppState>,
    Query(q): Query<EventsQuery>,
) -> Result<Response, ApiError> {
    let (replay, rx) = state.engine.subscribe_events(q.after.as_deref())?;
    let last_replayed_seq = replay.last().map(|e| e.seq).unwrap_or(0);
    let stream = EventSseStream::new(replay, rx, last_replayed_seq);
    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keep-alive"),
        )
        .into_response())
}

type RecvEventFut = Pin<
    Box<
        dyn std::future::Future<
                Output = (
                    broadcast::Receiver<SchedulerEvent>,
                    Result<SchedulerEvent, broadcast::error::RecvError>,
                ),
            > + Send,
    >,
>;

struct EventSseStream {
    replay: std::vec::IntoIter<SchedulerEvent>,
    rx: broadcast::Receiver<SchedulerEvent>,
    last_seq: u64,
    pending_fut: Option<RecvEventFut>,
}

impl EventSseStream {
    fn new(
        replay: Vec<SchedulerEvent>,
        rx: broadcast::Receiver<SchedulerEvent>,
        last_seq: u64,
    ) -> Self {
        Self {
            replay: replay.into_iter(),
            rx,
            last_seq,
            pending_fut: None,
        }
    }

    fn format_event(ev: &SchedulerEvent) -> Event {
        let kind_name = serde_json::to_value(ev.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "event".to_owned());
        let data = serde_json::to_string(ev).unwrap_or_else(|_| "{}".to_owned());
        Event::default()
            .id(ev.cursor.clone())
            .event(kind_name)
            .data(data)
    }
}

// SAFETY: all fields are Unpin except nothing (pending_fut is Pin<Box<_>> which is Unpin).
impl Unpin for EventSseStream {}

impl Stream for EventSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(ev) = self.replay.next() {
            self.last_seq = self.last_seq.max(ev.seq);
            return Poll::Ready(Some(Ok(Self::format_event(&ev))));
        }

        loop {
            if self.pending_fut.is_none() {
                // Swap out a dummy receiver to move `rx` into the receive future cleanly.
                let (_, dummy) = broadcast::channel(1);
                let mut rx = std::mem::replace(&mut self.rx, dummy);
                self.pending_fut = Some(Box::pin(async move {
                    let res = rx.recv().await;
                    (rx, res)
                }));
            }

            let fut = self.pending_fut.as_mut().expect("future initialized");
            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready((rx, res)) => {
                    self.rx = rx;
                    self.pending_fut = None;
                    match res {
                        Ok(ev) => {
                            if ev.seq <= self.last_seq {
                                continue;
                            }
                            self.last_seq = ev.seq;
                            return Poll::Ready(Some(Ok(Self::format_event(&ev))));
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let ev = Event::default().event("snapshot_required").data(
                                r#"{"code":"snapshot_required","message":"event stream lagged"}"#,
                            );
                            return Poll::Ready(Some(Ok(ev)));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Poll::Ready(None);
                        }
                    }
                }
            }
        }
    }
}
