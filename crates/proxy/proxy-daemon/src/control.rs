use crate::auth::{ErrorBody, ErrorEnvelope, require_internal_token};
use crate::cli::DaemonArgs;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::Stream;
use proxy_core::{
    Config, ProbeRequest, ProxyEngine, ProxyError, ProxyEvent, ReloadReceipt, RouteDeltaRequest,
    capabilities_json, run_probe_pass,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, oneshot};
use tracing::info;

/// 64 MiB cap matches `scheduler-daemon` (supports 5k+ full route reloads over local UDS).
const INTERNAL_BODY_LIMIT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct ControlState {
    pub engine: Arc<ProxyEngine>,
    pub args: Arc<DaemonArgs>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct CapabilityFile {
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    pub token: String,
    pub pid: u32,
}

impl std::fmt::Debug for CapabilityFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilityFile")
            .field("transport", &self.transport)
            .field("socket_path", &self.socket_path)
            .field("addr", &self.addr)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("token", &"[REDACTED]")
            .field("pid", &self.pid)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub enum BoundControlEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(SocketAddr),
}

pub struct RunningControlServer {
    pub endpoint: BoundControlEndpoint,
    pub shutdown_tx: oneshot::Sender<()>,
    pub join_handle: tokio::task::JoinHandle<Result<(), String>>,
}

pub struct ApiError(pub ProxyError);

impl From<ProxyError> for ApiError {
    fn from(value: ProxyError) -> Self {
        Self(value)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self.0 {
            ProxyError::SnapshotRequired {
                message,
                current_epoch,
                oldest_seq,
                latest_seq,
            } => (
                StatusCode::CONFLICT,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "snapshot_required".to_owned(),
                        message,
                        current_epoch: Some(current_epoch),
                        oldest_seq: Some(oldest_seq),
                        latest_seq: Some(latest_seq),
                    },
                }),
            )
                .into_response(),
            ProxyError::StaleEpoch(message) => (
                StatusCode::CONFLICT,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "stale_epoch".to_owned(),
                        message,
                        current_epoch: None,
                        oldest_seq: None,
                        latest_seq: None,
                    },
                }),
            )
                .into_response(),
            ProxyError::OfflineRenewOnly(message) => (
                StatusCode::CONFLICT,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "offline_renew_only".to_owned(),
                        message,
                        current_epoch: None,
                        oldest_seq: None,
                        latest_seq: None,
                    },
                }),
            )
                .into_response(),
            ProxyError::ExitNotFound(message) => (
                StatusCode::NOT_FOUND,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "exit_not_found".to_owned(),
                        message,
                        current_epoch: None,
                        oldest_seq: None,
                        latest_seq: None,
                    },
                }),
            )
                .into_response(),
            ProxyError::InvalidConfig(message) => (
                StatusCode::BAD_REQUEST,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: "invalid_config".to_owned(),
                        message,
                        current_epoch: None,
                        oldest_seq: None,
                        latest_seq: None,
                    },
                }),
            )
                .into_response(),
            other => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorEnvelope {
                    error: ErrorBody {
                        code: other.class().to_owned(),
                        message: other.to_string(),
                        current_epoch: None,
                        oldest_seq: None,
                        latest_seq: None,
                    },
                }),
            )
                .into_response(),
        }
    }
}

pub fn build_control_router(
    engine: Arc<ProxyEngine>,
    args: Arc<DaemonArgs>,
    internal_token: Arc<String>,
) -> Router {
    let state = ControlState { engine, args };
    Router::new()
        .route("/internal/v1/proxy/health", get(handle_health))
        .route("/internal/v1/proxy/stats", get(handle_stats))
        .route("/internal/v1/proxy/capabilities", get(handle_capabilities))
        .route("/internal/v1/proxy/events", get(handle_events))
        .route("/internal/v1/proxy/reload", post(handle_reload))
        .route("/internal/v1/proxy/routes/delta", post(handle_routes_delta))
        .route(
            "/internal/v1/proxy/exits/{id}/enable",
            post(handle_exit_enable),
        )
        .route(
            "/internal/v1/proxy/exits/{id}/disable",
            post(handle_exit_disable),
        )
        .route("/internal/v1/proxy/probe", post(handle_probe))
        .layer(middleware::from_fn_with_state(
            internal_token,
            require_internal_token,
        ))
        .layer(DefaultBodyLimit::max(INTERNAL_BODY_LIMIT_BYTES))
        .with_state(state)
}

pub async fn start_control_server(
    engine: Arc<ProxyEngine>,
    args: Arc<DaemonArgs>,
    token: String,
) -> Result<RunningControlServer, String> {
    let app = build_control_router(engine, Arc::clone(&args), Arc::new(token.clone()));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    #[cfg(unix)]
    if let Some(sock_path) = args.control_sock.clone() {
        if let Some(parent) = sock_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    format!("create control socket dir '{}': {e}", parent.display())
                })?;
            }
        }
        let _ = fs::remove_file(&sock_path);
        let listener = tokio::net::UnixListener::bind(&sock_path)
            .map_err(|e| format!("bind control unix socket '{}': {e}", sock_path.display()))?;
        proxy_core::snapshot::enforce_mode_0600(&sock_path)
            .map_err(|e| format!("chmod 0600 '{}': {e}", sock_path.display()))?;

        if let Some(ref cap_path) = args.cap_file {
            write_cap_file(
                cap_path,
                &CapabilityFile {
                    transport: "unix".to_owned(),
                    socket_path: Some(sock_path.display().to_string()),
                    addr: None,
                    host: None,
                    port: None,
                    token,
                    pid: std::process::id(),
                },
            )?;
        }

        info!(socket = %sock_path.display(), "kin-proxy control API listening on UDS (0600)");
        let cleanup = sock_path.clone();
        let join_handle = tokio::spawn(async move {
            let res = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await
                .map_err(|e| format!("unix control server error: {e}"));
            let _ = fs::remove_file(&cleanup);
            res
        });

        return Ok(RunningControlServer {
            endpoint: BoundControlEndpoint::Unix(sock_path),
            shutdown_tx,
            join_handle,
        });
    }

    let bind_addr = args
        .control_listen
        .clone()
        .ok_or_else(|| "neither --control-sock nor --control-listen provided".to_owned())?;
    let listener = TcpListener::bind(&bind_addr)
        .await
        .map_err(|e| format!("bind control tcp '{bind_addr}': {e}"))?;
    let local = listener
        .local_addr()
        .map_err(|e| format!("read control tcp local_addr: {e}"))?;

    if let Some(ref cap_path) = args.cap_file {
        write_cap_file(
            cap_path,
            &CapabilityFile {
                transport: "tcp".to_owned(),
                socket_path: None,
                addr: Some(local.to_string()),
                host: Some(local.ip().to_string()),
                port: Some(local.port()),
                token,
                pid: std::process::id(),
            },
        )?;
    }

    info!(addr = %local, "kin-proxy control API listening on TCP");
    let join_handle = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|e| format!("tcp control server error: {e}"))
    });

    Ok(RunningControlServer {
        endpoint: BoundControlEndpoint::Tcp(local),
        shutdown_tx,
        join_handle,
    })
}

async fn handle_health(State(state): State<ControlState>) -> impl IntoResponse {
    Json(state.engine.health())
}

async fn handle_stats(State(state): State<ControlState>) -> impl IntoResponse {
    Json(state.engine.stats())
}

async fn handle_capabilities() -> impl IntoResponse {
    Json(capabilities_json())
}

#[derive(Deserialize, Default)]
struct EventsQuery {
    #[serde(default)]
    after: Option<String>,
}

#[derive(Serialize)]
struct EventsJsonResponse {
    epoch: u64,
    oldest_seq: u64,
    latest_seq: u64,
    events: Vec<ProxyEvent>,
}

async fn handle_events(
    State(state): State<ControlState>,
    headers: HeaderMap,
    Query(q): Query<EventsQuery>,
) -> Result<Response, ApiError> {
    let sub = state.engine.subscribe_events(q.after.as_deref())?;
    let wants_sse = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    if wants_sse {
        let last_seq = sub.replay.last().map(|e| e.seq).unwrap_or(0);
        let stream = EventSseStream::new(sub.replay, sub.rx, last_seq);
        return Ok(Sse::new(stream)
            .keep_alive(
                KeepAlive::new()
                    .interval(Duration::from_secs(15))
                    .text("keep-alive"),
            )
            .into_response());
    }
    Ok(Json(EventsJsonResponse {
        epoch: sub.epoch,
        oldest_seq: sub.oldest_seq,
        latest_seq: sub.latest_seq,
        events: sub.replay,
    })
    .into_response())
}

async fn handle_reload(
    State(state): State<ControlState>,
    body: Bytes,
) -> Result<Json<ReloadReceipt>, ApiError> {
    let next_cfg: Config = if body.is_empty() {
        state
            .args
            .load_config()
            .map_err(ProxyError::InvalidConfig)?
    } else {
        let mut parsed: Config = serde_json::from_slice(&body)
            .map_err(|e| ProxyError::InvalidConfig(format!("invalid reload json: {e}")))?;
        state.args.apply_overrides(&mut parsed);
        parsed
    };
    let receipt = state.engine.apply_full_config(next_cfg)?;
    Ok(Json(receipt))
}

async fn handle_routes_delta(
    State(state): State<ControlState>,
    body: Bytes,
) -> Result<Json<ReloadReceipt>, ApiError> {
    let req: RouteDeltaRequest = serde_json::from_slice(&body)
        .map_err(|e| ProxyError::InvalidConfig(format!("invalid delta json: {e}")))?;
    let receipt = state.engine.apply_delta(req)?;
    Ok(Json(receipt))
}

async fn handle_exit_enable(
    State(state): State<ControlState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let fsm = state.engine.enable_exit(&id)?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "exit_id": id,
        "fsm": fsm,
    })))
}

async fn handle_exit_disable(
    State(state): State<ControlState>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let fsm = state.engine.disable_exit(&id)?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "exit_id": id,
        "fsm": fsm,
    })))
}

async fn handle_probe(
    State(state): State<ControlState>,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let req: ProbeRequest = if body.is_empty() {
        ProbeRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ProxyError::InvalidConfig(format!("invalid probe json: {e}")))?
    };
    let summary = run_probe_pass(&state.engine, req).await;
    Ok(Json(summary))
}

fn write_cap_file(path: &FsPath, cap: &CapabilityFile) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create cap-file dir '{}': {e}", parent.display()))?;
        }
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let json = serde_json::to_vec_pretty(cap).map_err(|e| format!("serialize cap-file: {e}"))?;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts
        .open(&tmp)
        .map_err(|e| format!("open cap-file '{}': {e}", tmp.display()))?;
    f.write_all(&json)
        .map_err(|e| format!("write cap-file '{}': {e}", tmp.display()))?;
    f.sync_all()
        .map_err(|e| format!("fsync cap-file '{}': {e}", tmp.display()))?;
    drop(f);
    proxy_core::snapshot::enforce_mode_0600(&tmp)
        .map_err(|e| format!("chmod cap-file '{}': {e}", tmp.display()))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename cap-file '{}': {e}", path.display())
    })?;
    Ok(())
}

type RecvEventFut = Pin<
    Box<
        dyn std::future::Future<
                Output = (
                    broadcast::Receiver<ProxyEvent>,
                    Result<ProxyEvent, broadcast::error::RecvError>,
                ),
            > + Send,
    >,
>;

struct EventSseStream {
    replay: std::vec::IntoIter<ProxyEvent>,
    rx: broadcast::Receiver<ProxyEvent>,
    last_seq: u64,
    pending: Option<RecvEventFut>,
}

impl EventSseStream {
    fn new(replay: Vec<ProxyEvent>, rx: broadcast::Receiver<ProxyEvent>, last_seq: u64) -> Self {
        Self {
            replay: replay.into_iter(),
            rx,
            last_seq,
            pending: None,
        }
    }

    fn format_event(ev: &ProxyEvent) -> Event {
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

impl Unpin for EventSseStream {}

impl Stream for EventSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if let Some(ev) = self.replay.next() {
            self.last_seq = self.last_seq.max(ev.seq);
            return Poll::Ready(Some(Ok(Self::format_event(&ev))));
        }

        loop {
            if self.pending.is_none() {
                let (_, dummy) = broadcast::channel(1);
                let mut rx = std::mem::replace(&mut self.rx, dummy);
                self.pending = Some(Box::pin(async move {
                    let res = rx.recv().await;
                    (rx, res)
                }));
            }
            let fut = self.pending.as_mut().expect("pending initialized");
            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready((rx, res)) => {
                    self.rx = rx;
                    self.pending = None;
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
