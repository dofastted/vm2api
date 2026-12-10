use crate::wiring::{GatewayStatsCollector, SpecReloadCoordinator, parse_spec_reload_request_body};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use bytes::Bytes;
use scheduler_core::SchedulerEngine;
use scheduler_daemon::auth::require_internal_token;
use scheduler_daemon::router::{CacheInvalidationSink, build_router_with_cache_sink};
use scheduler_daemon::server::CapabilityFile;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{info, warn};

pub struct EmbeddedSchedulerHost {
    pub socket_path: PathBuf,
    pub shutdown_tx: Option<oneshot::Sender<()>>,
    pub join_handle: tokio::task::JoinHandle<Result<(), String>>,
}

impl EmbeddedSchedulerHost {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        let _ = self.join_handle.await;
    }
}

/// Mount `scheduler_daemon::router::build_router_with_cache_sink` in-process onto `socket_path`
/// (`0600` perms), write `token_file` + `cap_file`, and run the 5s lease/sticky reaper.
#[cfg(unix)]
pub async fn start_embedded_scheduler_uds(
    engine: Arc<SchedulerEngine>,
    socket_path: PathBuf,
    token_file: Option<PathBuf>,
    cap_file: Option<PathBuf>,
    internal_token: String,
    cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
    reap_interval_ms: u64,
) -> Result<EmbeddedSchedulerHost, String> {
    start_embedded_scheduler_uds_with_stats(
        engine,
        socket_path,
        token_file,
        cap_file,
        internal_token,
        cache_sink,
        None,
        reap_interval_ms,
    )
    .await
}

/// Same as `start_embedded_scheduler_uds`, additionally mounting `GET /internal/v1/gateway/stats`
/// (protected by `x-kin-internal-token`) when `stats` is provided.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub async fn start_embedded_scheduler_uds_with_stats(
    engine: Arc<SchedulerEngine>,
    socket_path: PathBuf,
    token_file: Option<PathBuf>,
    cap_file: Option<PathBuf>,
    internal_token: String,
    cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
    stats: Option<GatewayStatsCollector>,
    reap_interval_ms: u64,
) -> Result<EmbeddedSchedulerHost, String> {
    start_embedded_scheduler_uds_with_services(
        engine,
        socket_path,
        token_file,
        cap_file,
        internal_token,
        cache_sink,
        stats,
        None,
        reap_interval_ms,
    )
    .await
}

/// Same as `start_embedded_scheduler_uds_with_stats`, additionally mounting
/// `POST /internal/v1/spec/reload` (protected by `x-kin-internal-token`) when `spec_reload` is provided.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub async fn start_embedded_scheduler_uds_with_services(
    engine: Arc<SchedulerEngine>,
    socket_path: PathBuf,
    token_file: Option<PathBuf>,
    cap_file: Option<PathBuf>,
    internal_token: String,
    cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
    stats: Option<GatewayStatsCollector>,
    spec_reload: Option<SpecReloadCoordinator>,
    reap_interval_ms: u64,
) -> Result<EmbeddedSchedulerHost, String> {
    start_embedded_scheduler_uds_with_all_services(
        engine,
        socket_path,
        token_file,
        cap_file,
        internal_token,
        cache_sink,
        stats,
        spec_reload,
        None,
        reap_interval_ms,
    )
    .await
}

/// Same as `start_embedded_scheduler_uds_with_services`, additionally mounting
/// `POST /internal/v1/gateway/restoring` (protected by `x-kin-internal-token`) when `restoring` is provided.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
pub async fn start_embedded_scheduler_uds_with_all_services(
    engine: Arc<SchedulerEngine>,
    socket_path: PathBuf,
    token_file: Option<PathBuf>,
    cap_file: Option<PathBuf>,
    internal_token: String,
    cache_sink: Option<Arc<dyn CacheInvalidationSink>>,
    stats: Option<GatewayStatsCollector>,
    spec_reload: Option<SpecReloadCoordinator>,
    restoring: Option<Arc<AtomicBool>>,
    reap_interval_ms: u64,
) -> Result<EmbeddedSchedulerHost, String> {
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create socket dir '{}': {e}", parent.display()))?;
    }
    if let Some(tf) = &token_file {
        write_secret_file(tf, &internal_token)?;
    }

    let _ = fs::remove_file(&socket_path);
    let listener = tokio::net::UnixListener::bind(&socket_path).map_err(|e| {
        format!(
            "failed to bind unix socket '{}': {e}",
            socket_path.display()
        )
    })?;
    set_mode_0600(&socket_path)?;

    if let Some(cf) = &cap_file {
        let cap = CapabilityFile {
            transport: "unix".to_owned(),
            socket_path: Some(socket_path.display().to_string()),
            addr: None,
            host: None,
            port: None,
            token: internal_token.clone(),
            pid: std::process::id(),
        };
        write_cap_file(cf, &cap)?;
    }

    let token_arc = Arc::new(internal_token);
    let mut app =
        build_router_with_cache_sink(Arc::clone(&engine), Arc::clone(&token_arc), cache_sink);
    if let Some(stats_collector) = stats {
        let stats_router = Router::new()
            .route(
                "/internal/v1/gateway/stats",
                get(
                    |State(collector): State<GatewayStatsCollector>| async move {
                        Json(collector.snapshot())
                    },
                ),
            )
            .layer(middleware::from_fn_with_state(
                Arc::clone(&token_arc),
                require_internal_token,
            ))
            .with_state(stats_collector);
        app = app.merge(stats_router);
    }
    if let Some(reload_coord) = spec_reload {
        let reload_router = Router::new()
            .route("/internal/v1/spec/reload", post(handle_uds_spec_reload))
            .layer(middleware::from_fn_with_state(
                Arc::clone(&token_arc),
                require_internal_token,
            ))
            .with_state(reload_coord);
        app = app.merge(reload_router);
    }
    if let Some(restoring_flag) = restoring {
        let restoring_router = Router::new()
            .route(
                "/internal/v1/gateway/restoring",
                post(handle_uds_gateway_restoring),
            )
            .layer(middleware::from_fn_with_state(
                Arc::clone(&token_arc),
                require_internal_token,
            ))
            .with_state(restoring_flag);
        app = app.merge(restoring_router);
    }

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (reap_stop_tx, mut reap_stop_rx) = oneshot::channel::<()>();

    let reaper_engine = Arc::clone(&engine);
    let reap_interval = Duration::from_millis(reap_interval_ms.max(250));
    let reaper_handle = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(reap_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    let _ = reaper_engine.reap_expired();
                }
                _ = &mut reap_stop_rx => break,
            }
        }
    });

    info!(socket = %socket_path.display(), "embedded scheduler UDS listening");
    let cleanup_path = socket_path.clone();
    let join_handle = tokio::spawn(async move {
        let res = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .map_err(|e| format!("embedded scheduler UDS error: {e}"));
        let _ = reap_stop_tx.send(());
        let _ = reaper_handle.await;
        let _ = fs::remove_file(&cleanup_path);
        res
    });

    Ok(EmbeddedSchedulerHost {
        socket_path,
        shutdown_tx: Some(shutdown_tx),
        join_handle,
    })
}

#[cfg(unix)]
async fn handle_uds_spec_reload(
    State(coordinator): State<SpecReloadCoordinator>,
    body: Bytes,
) -> Response {
    let path_override = match parse_spec_reload_request_body(&body) {
        Ok(p) => p,
        Err(msg) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_spec_reload",
                        "message": msg,
                    }
                })),
            )
                .into_response();
        }
    };
    let resp = coordinator
        .reload_and_fanout(path_override.as_deref())
        .await;
    (StatusCode::OK, Json(resp)).into_response()
}

#[cfg(unix)]
async fn handle_uds_gateway_restoring(
    State(restoring): State<Arc<AtomicBool>>,
    body: Bytes,
) -> Response {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_json",
                    "message": "Invalid JSON body",
                }
            })),
        )
            .into_response();
    };
    let Some(next) = val.get("restoring").and_then(serde_json::Value::as_bool) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "invalid_field",
                    "message": "restoring boolean required",
                }
            })),
        )
            .into_response();
    };
    restoring.store(next, Ordering::Release);
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "restoring": next })),
    )
        .into_response()
}

#[cfg(unix)]
fn set_mode_0600(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms)
        .map_err(|e| format!("failed to chmod 0600 '{}': {e}", path.display()))
}

#[cfg(unix)]
fn write_secret_file(path: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create dir '{}': {e}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("failed to write '{}': {e}", tmp.display()))?;
    set_mode_0600(&tmp)?;
    if let Err(e) = fs::rename(&tmp, path) {
        warn!(error = %e, "atomic secret rename failed; writing directly");
        fs::write(path, content.as_bytes())
            .map_err(|e2| format!("failed to write '{}': {e2}", path.display()))?;
        set_mode_0600(path)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

#[cfg(unix)]
fn write_cap_file(path: &Path, cap: &CapabilityFile) -> Result<(), String> {
    let json = serde_json::to_string_pretty(cap)
        .map_err(|e| format!("failed to serialize cap file: {e}"))?;
    write_secret_file(path, &json)
}
