use super::GatewayHttpState;
use crate::wiring::parse_spec_reload_request_body;
use axum::Json;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use gateway_proto::is_count_tokens_enabled;
use scheduler_daemon::auth::{INTERNAL_TOKEN_HEADER, constant_time_token_eq};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

pub(super) fn handle_healthz(state: &GatewayHttpState, is_head: bool) -> Response {
    let payload = state.handover.health_payload();
    let status = if payload.ok {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    if is_head {
        return status.into_response();
    }
    (status, Json(payload)).into_response()
}

pub(crate) fn is_internal_token_authorized(
    state: &GatewayHttpState,
    headers: &http::HeaderMap,
) -> bool {
    let provided = headers
        .get(INTERNAL_TOKEN_HEADER)
        .or_else(|| headers.get("x-internal-token"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    match (state.internal_token.as_deref(), provided) {
        (Some(expected), Some(actual)) if !expected.is_empty() && !actual.is_empty() => {
            constant_time_token_eq(expected, actual)
        }
        _ => false,
    }
}

pub(super) fn handle_internal_gateway_stats(
    state: &GatewayHttpState,
    headers: &http::HeaderMap,
) -> Response {
    if !is_internal_token_authorized(state, headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    match state.stats.as_ref() {
        Some(collector) => (StatusCode::OK, Json(collector.snapshot())).into_response(),
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "stats_unavailable",
                    "message": "gateway stats collector not initialized",
                }
            })),
        )
            .into_response(),
    }
}

pub(super) fn handle_internal_gateway_routes(
    state: &GatewayHttpState,
    headers: &http::HeaderMap,
) -> Response {
    if !is_internal_token_authorized(state, headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    (StatusCode::OK, Json(state.route_ownership.snapshot())).into_response()
}

pub(super) async fn handle_internal_spec_reload(
    state: &GatewayHttpState,
    req: Request,
) -> Response {
    if !is_internal_token_authorized(state, req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    let Some(coordinator) = state.spec_reload.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": "spec_reload_unavailable",
                    "message": "gateway spec reload coordinator not initialized",
                }
            })),
        )
            .into_response();
    };
    let raw = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_spec_reload",
                        "message": format!("failed to read spec reload body: {e}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let path_override = match parse_spec_reload_request_body(&raw) {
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

pub(super) async fn handle_internal_gateway_restoring(
    state: &GatewayHttpState,
    req: Request,
) -> Response {
    if !is_internal_token_authorized(state, req.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({
                "error": {
                    "code": "unauthorized",
                    "message": "missing or invalid x-kin-internal-token",
                }
            })),
        )
            .into_response();
    }
    let raw = match axum::body::to_bytes(req.into_body(), 16 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "error": {
                        "type": "invalid_request_error",
                        "code": "invalid_json",
                        "message": format!("failed to read restoring body: {e}"),
                    }
                })),
            )
                .into_response();
        }
    };
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw) else {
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
    state.restoring.store(next, Ordering::Release);
    (
        StatusCode::OK,
        Json(json!({ "ok": true, "restoring": next })),
    )
        .into_response()
}

pub(super) fn restore_in_progress_429_response() -> Response {
    let mut resp = (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({
            "error": {
                "type": "overloaded_error",
                "code": "restore_in_progress",
                "message": "负载过高稍后重试",
                "request_id": serde_json::Value::Null,
            }
        })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    resp
}

fn gateway_features_list(count_tokens_enabled: bool) -> Vec<&'static str> {
    let mut out = vec![
        "passthrough",
        "stream",
        "verified-stream",
        "protocol-convert",
        "go-slot-worker",
        "account-pool-failover",
        "tools",
        "client-workspace",
        "api-direct-kernel",
        "account_usage",
    ];
    if count_tokens_enabled {
        out.push("count_tokens");
    }
    out
}

fn gateway_capabilities_json() -> serde_json::Value {
    json!({
        "runtime": "docker-container",
        "kernel": "mixed-os-docker",
        "worker": "go-slot-worker",
        "client_tools": true,
        "images": true,
        "multi_turn_native": true,
        "sticky": "vm-account",
        "claude_session": false,
        "workspace_default": "client",
        "tool_execution": "client",
        "forward_default": "relay",
        "stream_delivery_default": "realtime",
        "stream_delivery_optional": "verified",
    })
}

fn gateway_limitations_json() -> serde_json::Value {
    json!({
        "client_tools": "kept in native Messages and executed by the caller",
        "images": "all native Messages image blocks are forwarded by the Go slot worker",
        "multi_turn_native": "full Messages history is preserved for every account attempt",
        "claude_session": "sticky commits only after a terminally verified response",
        "kernel": "one Docker container and one long-lived Go worker per slot; not a KVM guest",
        "workspace": "client only; VM/Claude-CLI inference has been removed",
        "forward": "Rust kernel uses slot egress (SOCKS5 or local) with no Go hop",
        "oauth": "the Go slot worker Refresher.Ensure is the sole refresh manager and uses the same slot SOCKS5",
        "realtime_stream": "account failover stops after the first downstream business event; verified mode buffers to message_stop",
    })
}

fn read_active_vm_info(project_root: Option<&PathBuf>) -> (Option<String>, Option<String>) {
    let Some(root) = project_root else {
        return (None, None);
    };
    let active_path = root.join("vms").join("active.json");
    let Ok(active_raw) = std::fs::read_to_string(&active_path) else {
        return (None, None);
    };
    let Ok(active_json) = serde_json::from_str::<serde_json::Value>(&active_raw) else {
        return (None, None);
    };
    let Some(vm_id) = active_json
        .get("active_vm")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
    else {
        return (None, None);
    };
    let vm_path = root.join("vms").join(format!("{vm_id}.json"));
    let email = std::fs::read_to_string(&vm_path)
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| {
            v.get("email")
                .and_then(|e| e.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    (Some(vm_id), email)
}

fn read_intercept_rules_count(project_root: Option<&PathBuf>) -> usize {
    let Some(root) = project_root else {
        return 0;
    };
    let rules_path = crate::config::resolve_project_config_file(root, "intercept-rules.json");
    let Ok(raw) = std::fs::read_to_string(rules_path) else {
        return 0;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return 0;
    };
    val.get("rules")
        .and_then(|v| v.as_array())
        .map_or_else(|| val.as_array().map_or(0, Vec::len), Vec::len)
}

pub(super) fn handle_leader_health(state: &GatewayHttpState) -> Response {
    let count_tokens = state
        .dataplane
        .as_ref()
        .is_none_or(|dp| is_count_tokens_enabled(&dp.fleet_store.routing().raw));
    let (active_vm, _) = read_active_vm_info(state.runtime_meta.project_root.as_ref());
    let intercept_rules = read_intercept_rules_count(state.runtime_meta.project_root.as_ref());
    let stats_json = state
        .stats
        .as_ref()
        .and_then(|s| serde_json::to_value(s.snapshot()).ok())
        .unwrap_or_else(|| json!({}));

    let api_kernel_bin = state
        .runtime_meta
        .project_root
        .as_ref()
        .is_some_and(|r| r.join("bin").join("kin-api-kernel").exists());
    let api_kernel_socket = state
        .runtime_meta
        .data_dir
        .as_ref()
        .is_some_and(|d| d.join("run").join("api-kernel.sock").exists());
    let endpoints_count = state.dataplane.as_ref().map_or(0, |dp| {
        dp.fleet_store
            .list_api_endpoints()
            .iter()
            .filter(|ep| ep.enabled)
            .count()
    });

    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "service": "vm2api",
            "base_url": state.runtime_meta.base_url,
            "rewrite": if state.runtime_meta.rewrite_enabled { "on" } else { "off" },
            "intercept_rules": intercept_rules,
            "active_vm": active_vm,
            "features": gateway_features_list(count_tokens),
            "capabilities": gateway_capabilities_json(),
            "limitations": gateway_limitations_json(),
            "stats": stats_json,
            "health_probe": state.dataplane.as_ref().map_or(serde_json::Value::Null, |dp| {
                let hp = gateway_proto::health_probe::HealthProbeConfig::from_routing_json(
                    &dp.fleet_store.routing().raw,
                );
                json!({
                    "enabled": hp.enabled,
                    "realtime_probe": hp.realtime_probe,
                    "cache_default_enabled": hp.cache_default.enabled,
                })
            }),
            "api_kernel": {
                "bin": api_kernel_bin,
                "socket": api_kernel_socket,
                "endpoints": endpoints_count,
            },
        })),
    )
        .into_response()
}

pub(super) fn handle_v1_meta(state: &GatewayHttpState) -> Response {
    let count_tokens = state
        .dataplane
        .as_ref()
        .is_none_or(|dp| is_count_tokens_enabled(&dp.fleet_store.routing().raw));
    let (vm_id, vm_email) = read_active_vm_info(state.runtime_meta.project_root.as_ref());
    let mut endpoints = serde_json::Map::from_iter([
        ("chat_completions".to_owned(), json!("/v1/chat/completions")),
        ("responses".to_owned(), json!("/v1/responses")),
        ("messages".to_owned(), json!("/v1/messages")),
        ("usage".to_owned(), json!("/v1/usage")),
        ("me_quota".to_owned(), json!("/v1/me/quota")),
        ("me_usage".to_owned(), json!("/v1/me/usage")),
        ("models".to_owned(), json!("/v1/models")),
        (
            "intercept_rules".to_owned(),
            json!("/admin/intercept/rules"),
        ),
    ]);
    if count_tokens {
        endpoints.insert(
            "count_tokens".to_owned(),
            json!("/v1/messages/count_tokens"),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "base_url": state.runtime_meta.base_url,
            "rewrite_default": state.runtime_meta.rewrite_enabled,
            "features": gateway_features_list(count_tokens),
            "capabilities": gateway_capabilities_json(),
            "limitations": gateway_limitations_json(),
            "endpoints": endpoints,
            "vm": {
                "id": vm_id,
                "email": vm_email,
            },
        })),
    )
        .into_response()
}

pub(super) fn reject_overloaded(is_admin: bool, code: &str, message: &str) -> Response {
    let status = if is_admin {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::TOO_MANY_REQUESTS
    };
    let mut resp = (
        status,
        Json(json!({
            "error": {
                "type": "overloaded_error",
                "code": code,
                "message": message,
            }
        })),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    if !is_admin {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    }
    resp
}
