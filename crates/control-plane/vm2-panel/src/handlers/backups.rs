//! 备份 group: list / create / delete / download / restore / schedule config.
//!
//! Ports `src/lib/admin/panel-routes.mjs:5084-5205` over [`crate::backup::BackupService`].
//! The service lives in [`crate::p5::P5Deps::backup`]; without one these routes answer 503.

use super::RequestMeta;
use crate::backup::{BackupError, BackupService};
use crate::body::read_json_body_or_empty;
use crate::p5::unavailable;
use crate::response::json;
use crate::routes::spec::Method;
use crate::state::PanelState;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{MethodRouter, delete, get, post, put};
use http::{HeaderValue, StatusCode};
use serde_json::{Value, json};
use std::sync::Arc;

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/backups", get(list)),
        (Method::Post, "/api/panel/backups", post(create)),
        (Method::Delete, "/api/panel/backups/:id", delete(remove)),
        (
            Method::Get,
            "/api/panel/backups/:id/download",
            get(download),
        ),
        (
            Method::Post,
            "/api/panel/backups/:id/restore",
            post(restore),
        ),
        (Method::Get, "/api/panel/backups/config", get(config_get)),
        (Method::Put, "/api/panel/backups/config", put(config_put)),
    ]
}

fn service(state: &PanelState) -> Option<Arc<BackupService>> {
    state.p5.as_ref().and_then(|d| d.backup.clone())
}

fn failed(e: &BackupError) -> Response {
    tracing::warn!(error = %e.message, "backup route failure");
    crate::response::internal_error()
}

/// The `:id` segment (`p.split('/')[4]`).
fn id_of(meta: &RequestMeta) -> String {
    meta.path.split('/').nth(4).unwrap_or("").to_owned()
}

/// `{ ok: false, error: { message, code? } }` (`code` omitted when undefined).
fn err_body(e: &BackupError) -> Value {
    let mut err = serde_json::Map::new();
    err.insert("message".into(), json!(e.message));
    if let Some(c) = &e.code {
        err.insert("code".into(), json!(c));
    }
    json!({ "ok": false, "error": err })
}

/// `GET /api/panel/backups`.
async fn list(State(state): State<PanelState>) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let (items, config, next) = tokio::join!(s.list(), s.get_schedule(), s.next_auto_at());
    match (items, config, next) {
        (Ok(items), Ok(config), Ok(next)) => json(
            StatusCode::OK,
            &json!({
                "ok": true,
                "engine": "postgres",
                "items": items,
                "config": config,
                "next_auto_at": next,
                "restoring": s.is_restoring(),
            }),
        ),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => failed(&e),
    }
}

/// `POST /api/panel/backups` → 201 `{ ok, item }`.
async fn create(State(state): State<PanelState>) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    match s.create_backup("manual", None).await {
        Ok(rec) => json(StatusCode::CREATED, &json!({ "ok": true, "item": rec })),
        Err(e) => {
            let status = if e.code.as_deref() == Some("backup_in_progress") {
                StatusCode::CONFLICT
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            let code = e.code.clone().unwrap_or_else(|| "backup_failed".into());
            json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": code } }),
            )
        }
    }
}

/// `GET /api/panel/backups/config`.
async fn config_get(State(state): State<PanelState>) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let (config, next) = tokio::join!(s.get_schedule(), s.next_auto_at());
    match (config, next) {
        (Ok(config), Ok(next)) => json(
            StatusCode::OK,
            &json!({ "ok": true, "config": config, "next_auto_at": next }),
        ),
        (Err(e), _) | (_, Err(e)) => failed(&e),
    }
}

/// `PUT /api/panel/backups/config`.
async fn config_put(State(state): State<PanelState>, body: Body) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let body = read_json_body_or_empty(body, 8192).await;
    let body = if crate::jscompat_local::truthy(Some(&body)) {
        body
    } else {
        json!({})
    };
    match s.update_schedule(&body).await {
        Ok(config) => match s.next_auto_at().await {
            Ok(next) => json(
                StatusCode::OK,
                &json!({ "ok": true, "config": config, "next_auto_at": next }),
            ),
            Err(e) => json(StatusCode::BAD_REQUEST, &err_body(&e)),
        },
        Err(e) => json(StatusCode::BAD_REQUEST, &err_body(&e)),
    }
}

/// `GET /api/panel/backups/:id/download`: the archive, streamed at the service's read rate.
async fn download(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let id = id_of(&meta);
    let rec = match s.get(&id).await {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let path = rec
        .as_ref()
        .and_then(|r| r.get("file_path").and_then(Value::as_str))
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.exists());
    let (Some(rec), Some(path)) = (rec, path) else {
        return json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "backup file not found" } }),
        );
    };
    let name = rec
        .get("file_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let ctype = if name.ends_with(".pgdump") {
        "application/octet-stream"
    } else {
        "application/gzip"
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(_) => {
            return json(
                StatusCode::NOT_FOUND,
                &json!({ "ok": false, "error": { "message": "backup file not found" } }),
            );
        }
    };
    let len = file.metadata().await.map(|m| m.len()).unwrap_or(0);
    let rate = s.tools.read_bytes_per_sec;
    let stream = paced_file_stream(file, rate);
    let mut res = Response::new(Body::from_stream(stream));
    let h = res.headers_mut();
    let set = |h: &mut http::HeaderMap, k: &'static str, v: String| {
        if let Ok(v) = HeaderValue::from_str(&v) {
            h.insert(k, v);
        }
    };
    set(h, "content-type", ctype.into());
    set(h, "content-length", len.to_string());
    set(
        h,
        "content-disposition",
        format!("attachment; filename=\"{name}\""),
    );
    set(
        h,
        "x-kin-backup-sha256",
        rec.get("sha256")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    );
    set(
        h,
        "access-control-expose-headers",
        "content-disposition, x-kin-backup-sha256".into(),
    );
    res
}

fn paced_file_stream(
    file: tokio::fs::File,
    rate: u64,
) -> impl futures_util::Stream<Item = Result<bytes::Bytes, std::io::Error>> {
    use tokio::io::AsyncReadExt as _;
    let started = std::time::Instant::now();
    futures_util::stream::unfold((file, 0u64), move |(mut f, total)| async move {
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                let total = total + n as u64;
                crate::backup::pace(started, total, rate).await;
                Some((Ok(bytes::Bytes::from(buf)), (f, total)))
            }
            Err(e) => Some((Err(e), (f, total))),
        }
    })
}

/// `POST /api/panel/backups/:id/restore` `{ confirm: true }`.
async fn restore(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    body: Body,
) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let id = id_of(&meta);
    let body = read_json_body_or_empty(body, 4096).await;
    if body.get("confirm") != Some(&Value::Bool(true)) {
        return json(
            StatusCode::BAD_REQUEST,
            &json!({ "ok": false, "error": { "message": "restore requires {\"confirm\": true}", "code": "confirm_required" } }),
        );
    }
    match s.restore_backup(&id).await {
        Ok(out) => json(StatusCode::OK, &out),
        Err(e) => {
            let status = match e.code.as_deref() {
                Some("backup_not_found" | "backup_file_missing") => StatusCode::NOT_FOUND,
                Some("restore_in_progress") => StatusCode::CONFLICT,
                Some("backup_corrupt" | "backup_not_ok" | "backup_incompatible") => {
                    StatusCode::UNPROCESSABLE_ENTITY
                }
                Some("pg_restore_missing") => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let code = e.code.clone().unwrap_or_else(|| "restore_failed".into());
            json(
                status,
                &json!({ "ok": false, "error": { "message": e.message, "code": code } }),
            )
        }
    }
}

/// `DELETE /api/panel/backups/:id`.
async fn remove(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let Some(s) = service(&state) else {
        return unavailable();
    };
    let id = meta.path.rsplit('/').next().unwrap_or("").to_owned();
    match s.remove(&id).await {
        Ok(true) => json(StatusCode::OK, &json!({ "ok": true, "deleted": id })),
        Ok(false) => json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "message": "backup not found" } }),
        ),
        Err(e) => failed(&e),
    }
}
