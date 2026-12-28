use super::ws_codec::{
    CodexWindow, RESPONSES_WS_QUEUE_LIMIT, RESPONSES_WS_REPLAY_MAX_BYTES,
    RESPONSES_WS_REPLAY_MAX_ITEMS, WS_UPGRADE_SCOPED_SESSION_HEADERS, WsConnectionReplay,
    WsTurnObserver, codex_upstream_transport_is_http, decode_ws_response_create_frame,
    interrupt_target_response_id, is_responses_websocket_enabled, is_ws_protocol_warmup,
    peek_ws_control_frame_kind, response_interrupt_accepted_frame, ws_error_frame,
    ws_error_frame_value, ws_extract_request_defaults, ws_frame_body_session_fields,
    ws_frame_body_session_id, ws_previous_not_found, ws_rendered_error_frame, ws_retry_after,
    ws_upgrade_header_session_id,
};
use super::{
    GatewayDataPlane, GatewayHttpState, GatewayRateLimiter, authenticate_and_check_quota,
    current_time_ms, extract_api_key_token_with_uri, extract_client_ip, extract_device_id,
    localized_error_response, resolve_request_id,
};
use crate::handover::InflightGuard;
use axum::extract::FromRequestParts;
use axum::extract::Request;
use axum::extract::ws::{CloseFrame, Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::header::{self, HeaderValue};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use compact_str::CompactString;
use futures_util::SinkExt;
use gateway_ir::WireProtocol;
use gateway_proto::wire::InboundParser;
use gateway_proto::wire::openai_responses::{OpenAiResponsesWireParser, render_ws_warmup_events};
use gateway_store::{ApiKeyAuthRecord, QuotaCheckVerdict, check_api_key_quota};
use gateway_upstream::{
    GatewayError, InboundEndpointKind, PreviousResponseStore, ResponseMetadata,
    UnifiedExecutionOutcome, UnifiedRequestContext,
};
use serde_json::json;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::warn;

async fn close_ws_with_code(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(WsMessage::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), socket.flush()).await;
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct WsTurnReplayResolution {
    pub(super) ws_chain_session_id: Option<String>,
    pub(super) used_prev_store_fallback: bool,
    pub(super) metadata: Option<ResponseMetadata>,
}

pub(super) fn resolve_ws_turn_replay(
    replay: &WsConnectionReplay,
    prev_store: &PreviousResponseStore,
    body_map: &mut serde_json::Map<String, serde_json::Value>,
    is_warmup: bool,
    api_key_id: &str,
    account_for_vm: impl FnOnce(&str) -> Option<CompactString>,
) -> Result<WsTurnReplayResolution, serde_json::Value> {
    // Fall back only on a connection miss. A rejected snapshot must never
    // resolve to a different process-wide turn with the same response ID.
    let implicit = replay.implicit_global(body_map, is_warmup);
    if let Some(id) = body_map
        .get("previous_response_id")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty() && !replay.contains(id))
        .or_else(|| implicit.map(|(id, _)| id))
    {
        let metadata = prev_store.metadata(id).ok_or_else(ws_previous_not_found)?;
        // The store derives input_audio from expanded items, including new warmup audio.
        if implicit.is_some_and(|(_, expected)| {
            expected.api_key_id != metadata.api_key_id
                || expected.root_session_id != metadata.root_session_id
                || expected.codex_owner != metadata.codex_owner
        }) || !metadata.matches_owner(api_key_id, account_for_vm)
            || ((is_warmup
                || metadata.codex_owner.is_none()
                || id.starts_with(PreviousResponseStore::WS_WARMUP_PREFIX))
                && !prev_store.contains_fresh(id))
        {
            return Err(ws_previous_not_found());
        }
        // A replacement is complete in this frame. Do not ask the global store to
        // prepend the old turn, and record the new response as a local snapshot.
        let replacement = implicit.is_some() && replay.is_codex_replacement(body_map);
        if implicit.is_some() && !replacement {
            body_map.insert("previous_response_id".into(), json!(id));
        }
        return Ok(WsTurnReplayResolution {
            ws_chain_session_id: metadata.root_session_id.as_ref().map(ToString::to_string),
            used_prev_store_fallback: !replacement,
            metadata: Some(metadata),
        });
    }
    let mut metadata = None;
    let ws_chain_session_id = replay.apply_to_turn(body_map, is_warmup, |snapshot| {
        if !snapshot.matches_owner(api_key_id, account_for_vm) {
            return Err(ws_previous_not_found());
        }
        metadata = Some(snapshot.clone());
        Ok(())
    })?;
    Ok(WsTurnReplayResolution {
        ws_chain_session_id,
        used_prev_store_fallback: false,
        metadata,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Forwards WS replay snapshot fields or records a process-store reference"
)]
pub(super) fn remember_ws_turn_replay(
    replay: &mut WsConnectionReplay,
    used_prev_store_fallback: bool,
    id: impl Into<String>,
    input: serde_json::Value,
    output: Vec<serde_json::Value>,
    session_fields: Option<serde_json::Map<String, serde_json::Value>>,
    request_defaults: Option<serde_json::Map<String, serde_json::Value>>,
    ws_chain_session_id: Option<String>,
    is_warmup: bool,
    window: Option<CodexWindow>,
    metadata: ResponseMetadata,
) {
    // Commit the window only when its response is recorded, never on a failed request.
    replay.last_codex_window = if is_warmup { None } else { window };
    // A turn admitted via `PreviousResponseStore` fallback keeps its raw delta `input` and
    // omits prior defaults (`tools`, etc.) in `body_map` because `execute_unified` expands them
    // in Flat IR. Recording that unexpanded delta into `WsConnectionReplay` would cause Turn 3
    // to hit the truncated connection snapshot, strip `previous_response_id`, and silently drop
    // Turn 1 history/defaults. Advance the implicit chain using only the global reference.
    if used_prev_store_fallback {
        replay.remember_global(id.into(), metadata);
        return;
    }
    replay.remember(
        id,
        input,
        output,
        session_fields,
        request_defaults,
        ws_chain_session_id,
        is_warmup,
        metadata,
    );
}

enum WsIngressAction {
    Continue,
    InterruptActive,
    Closed,
}

#[expect(
    clippy::too_many_arguments,
    reason = "WS ingress handler coordinates socket, queue, limits, and active turn state"
)]
async fn handle_ws_incoming_message(
    socket: &mut WebSocket,
    dp: &GatewayDataPlane,
    msg: Option<Result<WsMessage, axum::Error>>,
    pending_queue: &mut VecDeque<Vec<u8>>,
    queued_bytes: &mut usize,
    max_body_bytes: usize,
    active_turn: bool,
    active_response_id: Option<&str>,
) -> WsIngressAction {
    match msg {
        Some(Ok(WsMessage::Ping(p))) => {
            if socket.send(WsMessage::Pong(p)).await.is_err() {
                return WsIngressAction::Closed;
            }
            WsIngressAction::Continue
        }
        Some(Ok(WsMessage::Pong(_))) => WsIngressAction::Continue,
        Some(Ok(WsMessage::Close(_))) => {
            // Tungstenite queued the reply while reading Close. Dropping the
            // socket here without driving the sink makes peers observe 1006.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), socket.flush()).await;
            WsIngressAction::Closed
        }
        Some(Ok(WsMessage::Binary(_))) => {
            close_ws_with_code(socket, 1003, "Responses WebSocket accepts text frames only").await;
            WsIngressAction::Closed
        }
        Some(Err(err)) => {
            let msg_lower = err.to_string().to_ascii_lowercase();
            warn!(error = %err, "responses websocket ingress error");
            if msg_lower.contains("too long")
                || msg_lower.contains("message too big")
                || msg_lower.contains("capacity")
                || msg_lower.contains("frame")
            {
                close_ws_with_code(
                    socket,
                    1009,
                    "Responses WebSocket frame exceeds request body limit",
                )
                .await;
            }
            WsIngressAction::Closed
        }
        None => WsIngressAction::Closed,
        Some(Ok(WsMessage::Text(utf8))) => {
            let bytes = utf8.as_bytes();
            if bytes.iter().all(u8::is_ascii_whitespace) {
                return WsIngressAction::Continue;
            }
            if let Some(kind) = peek_ws_control_frame_kind(bytes) {
                if kind == "ping" {
                    if socket
                        .send(WsMessage::Text(r#"{"type":"pong"}"#.into()))
                        .await
                        .is_err()
                    {
                        return WsIngressAction::Closed;
                    }
                    return WsIngressAction::Continue;
                }
                if matches!(
                    kind.as_str(),
                    "response.interrupt" | "response.cancel" | "interrupt"
                ) {
                    if !is_responses_websocket_enabled(&dp.fleet_store.routing().raw) {
                        let err = ws_error_frame(
                            403,
                            "permission_error",
                            "websocket_disabled",
                            "Responses WebSocket is disabled",
                            None,
                            None,
                            None,
                        );
                        if socket.send(WsMessage::Text(err.into())).await.is_err() {
                            return WsIngressAction::Closed;
                        }
                        return WsIngressAction::Continue;
                    }
                    let target_id = interrupt_target_response_id(bytes);
                    let should_abort = active_turn
                        && match (&target_id, active_response_id) {
                            (None, _) => true,
                            (Some(tid), Some(aid)) => tid == aid,
                            (Some(_), None) => true,
                        };
                    let ack = response_interrupt_accepted_frame(bytes).to_string();
                    if socket.send(WsMessage::Text(ack.into())).await.is_err() {
                        return WsIngressAction::Closed;
                    }
                    return if should_abort {
                        WsIngressAction::InterruptActive
                    } else {
                        WsIngressAction::Continue
                    };
                }
            }
            let body_limit = crate::config::resolve_inbound_body_limit_bytes(
                &dp.fleet_store.routing().raw,
                max_body_bytes,
            );
            if queued_bytes.saturating_add(bytes.len()) > body_limit {
                close_ws_with_code(
                    socket,
                    1009,
                    "Responses WebSocket receive buffer exceeds request body limit",
                )
                .await;
                return WsIngressAction::Closed;
            }
            if pending_queue.len() >= RESPONSES_WS_QUEUE_LIMIT {
                let err = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "websocket_queue_full",
                    "Responses WebSocket receive queue is full",
                    None,
                    None,
                    None,
                );
                let _ = socket.send(WsMessage::Text(err.into())).await;
                close_ws_with_code(socket, 1008, "Responses WebSocket receive queue is full").await;
                return WsIngressAction::Closed;
            }
            *queued_bytes = queued_bytes.saturating_add(bytes.len());
            pending_queue.push_back(bytes.to_vec());
            WsIngressAction::Continue
        }
    }
}

async fn authenticate_ws_turn(
    dp: &GatewayDataPlane,
    rate_limiter: Option<&GatewayRateLimiter>,
    raw_token: &str,
) -> Result<ApiKeyAuthRecord, (u16, &'static str, &'static str, String)> {
    if raw_token.is_empty() {
        return Err((
            401,
            "authentication_error",
            "authentication_error",
            "Missing API key".to_owned(),
        ));
    }
    let api_key = match dp.auth_store.authenticate_api_key(raw_token).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err((
                401,
                "authentication_error",
                "authentication_error",
                "Invalid API key".to_owned(),
            ));
        }
        Err(e) => {
            warn!(error = %e, "AuthStore error on Responses WebSocket turn");
            return Err((
                503,
                "api_error",
                "auth_store_unavailable",
                "Auth store unavailable".to_owned(),
            ));
        }
    };
    if !super::authorize_key_operation(&api_key, super::KeyOperation::Other) {
        return Err((
            403,
            "permission_error",
            "image_only_key_forbidden",
            "WebSocket access denied".into(),
        ));
    }
    if let Some(limiter) = rate_limiter {
        if limiter.check_authenticated(&api_key).is_err() {
            return Err((
                429,
                "rate_limit_error",
                "gateway_rate_limit",
                "Gateway rate limit exceeded. Retry later.".to_owned(),
            ));
        }
    }
    let now_ms = current_time_ms();
    match check_api_key_quota(&api_key, now_ms) {
        QuotaCheckVerdict::Allowed => {}
        QuotaCheckVerdict::StatusDisabled { status } => {
            return Err((
                403,
                "permission_error",
                "api_key_disabled",
                format!("API key status is {status}"),
            ));
        }
        QuotaCheckVerdict::Expired { expires_at } => {
            return Err((
                403,
                "permission_error",
                "api_key_expired",
                format!("API key expired at {expires_at}"),
            ));
        }
        QuotaCheckVerdict::RequestsQuotaExhausted { limit, used } => {
            return Err((
                429,
                "rate_limit_error",
                "api_key_quota_exhausted",
                format!("API key request quota exhausted ({used}/{limit})"),
            ));
        }
        QuotaCheckVerdict::UsdQuotaExhausted { .. } => {
            return Err((
                429,
                "rate_limit_error",
                "quota_exhausted",
                "API key quota exhausted".to_owned(),
            ));
        }
        QuotaCheckVerdict::WindowExceeded { window, .. } => {
            return Err((
                429,
                "rate_limit_error",
                "rate_limit_exceeded",
                format!("API key {window} spend limit exceeded"),
            ));
        }
    }
    let rpm_limit = api_key.effective_rpm();
    if rpm_limit > 0 {
        match dp
            .auth_store
            .check_and_incr_rpm(api_key.id.as_str(), rpm_limit, now_ms)
            .await
        {
            Ok(res) if res.allowed => {}
            Ok(res) => {
                return Err((
                    429,
                    "rate_limit_error",
                    "api_key_rate_limit",
                    format!("API key rate limit exceeded ({}/min)", res.limit),
                ));
            }
            Err(e) => {
                warn!(error = %e, "AuthStore RPM check error on Responses WebSocket turn");
                return Err((
                    503,
                    "api_error",
                    "rate_limiter_unavailable",
                    "Rate limiter unavailable".to_owned(),
                ));
            }
        }
    }
    Ok(api_key)
}

pub(super) async fn handle_responses_websocket(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let Some(dp) = state.dataplane.clone() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust Responses WebSocket dataplane is not initialized",
        );
    };

    if !is_responses_websocket_enabled(&dp.fleet_store.routing().raw) {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            403,
            "websocket_disabled",
            "Responses WebSocket is disabled",
        );
    }

    let (mut parts, _body) = req.into_parts();
    let raw_token =
        extract_api_key_token_with_uri(&parts.headers, Some(&parts.uri)).unwrap_or_default();
    if let Err(resp) = authenticate_and_check_quota(
        &dp,
        state.rate_limiter.as_ref(),
        &parts.headers,
        &parts.uri,
        WireProtocol::OpenAiResponses,
    )
    .await
    {
        return resp;
    }

    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(u) => u,
        Err(rej) => return rej.into_response(),
    };

    let headers = parts.headers;
    let path = parts.uri.path().to_owned();
    let rate_limiter = state.rate_limiter.clone();
    let max_body_bytes = state.max_body_bytes;
    let ws_frame_limit = crate::config::resolve_inbound_body_limit_bytes(
        &dp.fleet_store.routing().raw,
        max_body_bytes,
    );

    ws.max_frame_size(ws_frame_limit)
        .max_message_size(ws_frame_limit)
        .on_upgrade(move |socket| async move {
            run_responses_ws_session(
                socket,
                dp,
                headers,
                path,
                raw_token,
                rate_limiter,
                max_body_bytes,
                Arc::new(inflight),
            )
            .await;
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "WebSocket session task owns socket, dataplane, auth token, rate limiter, limits, and inflight guard"
)]
async fn run_responses_ws_session(
    mut socket: WebSocket,
    dp: GatewayDataPlane,
    headers: http::HeaderMap,
    path: String,
    raw_token: String,
    rate_limiter: Option<GatewayRateLimiter>,
    max_body_bytes: usize,
    inflight: Arc<dyn std::any::Any + Send + Sync>,
) {
    let client_ip = extract_client_ip(&headers);
    let device_id = extract_device_id(&headers, None);
    let mut turn_counter: u64 = 0;
    let mut pending_queue: VecDeque<Vec<u8>> = VecDeque::new();
    let mut queued_bytes: usize = 0;
    let mut replay =
        WsConnectionReplay::new(RESPONSES_WS_REPLAY_MAX_ITEMS, RESPONSES_WS_REPLAY_MAX_BYTES);
    let mut connection_session_id: Option<String> = None;

    loop {
        while pending_queue.is_empty() {
            let msg = socket.recv().await;
            match handle_ws_incoming_message(
                &mut socket,
                &dp,
                msg,
                &mut pending_queue,
                &mut queued_bytes,
                max_body_bytes,
                false,
                None,
            )
            .await
            {
                WsIngressAction::Continue | WsIngressAction::InterruptActive => {}
                WsIngressAction::Closed => return,
            }
        }

        let Some(frame_bytes) = pending_queue.pop_front() else {
            continue;
        };
        queued_bytes = queued_bytes.saturating_sub(frame_bytes.len());

        let mut body_map = match decode_ws_response_create_frame(&frame_bytes) {
            Ok(m) => m,
            Err(err_val) => {
                if socket
                    .send(WsMessage::Text(err_val.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        turn_counter += 1;
        let routing_snap = dp.fleet_store.routing();
        if !is_responses_websocket_enabled(&routing_snap.raw) {
            let err_frame = ws_error_frame(
                403,
                "permission_error",
                "websocket_disabled",
                "Responses WebSocket is disabled",
                None,
                None,
                None,
            );
            if socket
                .send(WsMessage::Text(err_frame.into()))
                .await
                .is_err()
            {
                break;
            }
            continue;
        }

        let live_key = match authenticate_ws_turn(&dp, rate_limiter.as_ref(), &raw_token).await {
            Ok(rec) => rec,
            Err((status, err_type, code, msg)) => {
                let err_frame = ws_error_frame(status, err_type, code, msg, None, None, None);
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let is_warmup = is_ws_protocol_warmup(&body_map);
        if is_warmup {
            let warmup_vendor = gateway_upstream::request_vendor(
                &InboundEndpointKind::OpenAiResponsesWs,
                body_map
                    .get("model")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default(),
                &live_key,
                dp.fleet_store.as_ref(),
            );
            let warmup_routing = dp
                .fleet_store
                .routing_for_vendor(routing_snap.clone(), warmup_vendor);
            if codex_upstream_transport_is_http(&warmup_routing.raw) {
                let err_frame = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "unsupported_prewarm",
                    "generate=false warmup requires upstream WebSocket",
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        }

        let WsTurnReplayResolution {
            mut ws_chain_session_id,
            used_prev_store_fallback,
            metadata,
        } = match resolve_ws_turn_replay(
            &replay,
            dp.failover.previous_responses(),
            &mut body_map,
            is_warmup,
            &live_key.id,
            |id| dp.fleet_store.get_vm(id)?.account_id.clone(),
        ) {
            Ok(res) => res,
            Err(err_val) => {
                if socket
                    .send(WsMessage::Text(err_val.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let mut turn_headers = headers.clone();
        turn_headers.remove("x-request-id");
        turn_headers.remove("x-client-request-id");
        let body_sid = ws_frame_body_session_id(&body_map);
        let upgrade_sid = ws_upgrade_header_session_id(&turn_headers);
        if let (Some(bsid), Some(usid)) = (body_sid.as_deref(), upgrade_sid.as_deref()) {
            if bsid != usid {
                for &hdr_name in WS_UPGRADE_SCOPED_SESSION_HEADERS {
                    turn_headers.remove(hdr_name);
                }
            }
        }
        if ws_chain_session_id.is_none() && body_sid.is_none() && upgrade_sid.is_none() {
            let sid = connection_session_id
                .get_or_insert_with(|| resolve_request_id(&http::HeaderMap::new()).to_string())
                .clone();
            ws_chain_session_id = Some(sid);
        }
        if let Some(ref chain_sid) = ws_chain_session_id {
            if body_sid.is_none() && upgrade_sid.is_none() {
                if let Ok(hv) = HeaderValue::from_str(chain_sid) {
                    turn_headers.insert(header::HeaderName::from_static("x-session-id"), hv);
                }
            }
        }

        let turn_input_snapshot = body_map
            .get("input")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        let turn_window = CodexWindow::from_frame(&body_map);
        let turn_session_fields = ws_frame_body_session_fields(&body_map);
        let turn_request_defaults = ws_extract_request_defaults(&body_map);
        let vendor = gateway_upstream::request_vendor(
            &InboundEndpointKind::OpenAiResponsesWs,
            body_map
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default(),
            &live_key,
            dp.fleet_store.as_ref(),
        );
        let routing_snap = dp.fleet_store.routing_for_vendor(routing_snap, vendor);
        if !is_responses_websocket_enabled(&routing_snap.raw) {
            let frame = ws_error_frame(
                403,
                "permission_error",
                "websocket_disabled",
                "Responses WebSocket is disabled for this provider",
                None,
                None,
                None,
            );
            if socket.send(WsMessage::Text(frame.into())).await.is_err() {
                break;
            }
            continue;
        }
        let normalized_bytes = match serde_json::to_vec(&serde_json::Value::Object(body_map)) {
            Ok(b) => b,
            Err(e) => {
                let err_frame = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    e.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        // Handle `"generate": false` warmup frame (`store !== true`): synthesize bare JSON warmup
        // events and store warmup directives/items in both `PreviousResponseStore` and connection
        // `WsConnectionReplay` for Turn 2 continuation.
        if is_warmup {
            let mut parsed = match OpenAiResponsesWireParser.parse(&normalized_bytes, &turn_headers)
            {
                Ok(p) => p,
                Err(e) => {
                    let err_frame = ws_error_frame(
                        400,
                        "invalid_request_error",
                        "invalid_request",
                        e.to_string(),
                        None,
                        None,
                        None,
                    );
                    if socket
                        .send(WsMessage::Text(err_frame.into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            };
            if used_prev_store_fallback {
                if !dp
                    .failover
                    .previous_responses()
                    .expand_if(&mut parsed, |stored| Some(stored) == metadata.as_ref())
                {
                    if socket
                        .send(WsMessage::Text(ws_previous_not_found().to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    continue;
                }
            } else {
                parsed.after_parse();
            }
            let metadata = metadata.unwrap_or_else(|| ResponseMetadata {
                api_key_id: live_key.id.clone(),
                root_session_id: ws_chain_session_id.as_deref().map(CompactString::from),
                ..Default::default()
            });
            let now_ns = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let warmup_id = format!(
                "{}{now_ns:x}_{turn_counter}",
                PreviousResponseStore::WS_WARMUP_PREFIX
            );
            let frames = render_ws_warmup_events(&parsed.facts.requested_model, Some(&warmup_id));
            let custom_names = parsed.effective_custom_tool_names();
            let namespaced_tools = parsed.effective_namespaced_tools();
            dp.failover.previous_responses().record_turn_with_metadata(
                warmup_id.clone(),
                parsed.directives,
                parsed.items,
                parsed.tools,
                parsed.passthrough.custom_tool_call_ids,
                custom_names,
                namespaced_tools,
                metadata.clone(),
                true,
            );
            remember_ws_turn_replay(
                &mut replay,
                used_prev_store_fallback,
                warmup_id,
                turn_input_snapshot,
                Vec::new(),
                turn_session_fields,
                turn_request_defaults,
                ws_chain_session_id,
                true,
                turn_window,
                metadata,
            );
            let mut send_failed = false;
            for frame in frames {
                if socket.send(WsMessage::Text(frame.into())).await.is_err() {
                    send_failed = true;
                    break;
                }
            }
            if send_failed {
                break;
            }
            continue;
        }

        let conc_permit = match dp
            .auth_store
            .acquire_key_and_user_concurrency(
                live_key.id.as_str(),
                live_key.max_concurrency.unwrap_or(0),
                live_key.owner_id.as_deref(),
                live_key.effective_owner_max_concurrency(),
            )
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let err_frame = ws_error_frame(
                    429,
                    "rate_limit_error",
                    "rate_limit_exceeded",
                    e.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };

        let req_id = CompactString::from(format!("ws_{}", uuid::Uuid::new_v4().simple()));
        let u_ctx = UnifiedRequestContext {
            request_id: req_id,
            endpoint_kind: InboundEndpointKind::OpenAiResponsesWs,
            method: "WS".to_owned(),
            path: path.clone(),
            headers: turn_headers,
            raw_body: Bytes::from(normalized_bytes),
            api_key: live_key,
            client_ip: client_ip.clone(),
            device_id: device_id.clone(),
        };

        let ws_ping_ms = gateway_proto::stream_keepalive_ms(Some(&routing_snap.raw), Some(15_000));
        let mut ws_ping_interval = (ws_ping_ms > 0).then(|| {
            let period = std::time::Duration::from_millis(ws_ping_ms);
            let mut iv = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            iv
        });

        let mut exec_fut = Box::pin(
            dp.failover
                // The turn may outlive this session: a stop waits for its settlement too.
                .execute_unified_with_replay(
                    u_ctx,
                    None,
                    None,
                    Some(Arc::clone(&inflight)),
                    None,
                    metadata,
                ),
        );
        let mut client_closed = false;
        let mut turn_cancelled = false;
        let exec_outcome = loop {
            tokio::select! {
                biased;
                maybe_in = socket.recv() => {
                    match handle_ws_incoming_message(
                        &mut socket,
                        &dp,
                        maybe_in,
                        &mut pending_queue,
                        &mut queued_bytes,
                        max_body_bytes,
                        true,
                        None,
                    ).await {
                        WsIngressAction::Continue => {}
                        WsIngressAction::InterruptActive => {
                            turn_cancelled = true;
                            break None;
                        }
                        WsIngressAction::Closed => {
                            client_closed = true;
                            break None;
                        }
                    }
                }
                res = &mut exec_fut => {
                    break Some(res);
                }
                _ = async {
                    match ws_ping_interval.as_mut() {
                        Some(iv) => {
                            iv.tick().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if socket.send(WsMessage::Ping(Bytes::new())).await.is_err() {
                        client_closed = true;
                        break None;
                    }
                }
            }
        };
        drop(exec_fut);
        if client_closed {
            drop(conc_permit);
            break;
        }
        if turn_cancelled {
            drop(conc_permit);
            if let Some(end) = WsTurnObserver::default().interrupt() {
                if socket.send(WsMessage::Text(end.into())).await.is_err() {
                    break;
                }
            }
            continue;
        }
        let Some(exec_res) = exec_outcome else {
            drop(conc_permit);
            continue;
        };

        match exec_res {
            Ok(UnifiedExecutionOutcome::Stream(mut stream_resp)) => {
                let mut line_buf = Vec::new();
                let mut observer = WsTurnObserver::default();
                let mut stream_closed = false;
                let mut stream_cancelled = false;
                let mut cancel_deadline: Option<tokio::time::Instant> = None;
                let cancel_drain_ms = dp
                    .failover
                    .config()
                    .resolve_with_routing(&routing_snap.raw)
                    .cancel_drain_timeout_ms;
                loop {
                    tokio::select! {
                        biased;
                        maybe_in = socket.recv() => {
                            let active_id = observer.response_id.clone();
                            match handle_ws_incoming_message(
                                &mut socket,
                                &dp,
                                maybe_in,
                                &mut pending_queue,
                                &mut queued_bytes,
                                max_body_bytes,
                                observer.terminal.is_none(),
                                active_id.as_deref(),
                            ).await {
                                WsIngressAction::Continue => {}
                                WsIngressAction::InterruptActive => {
                                    if !stream_cancelled {
                                        stream_cancelled = true;
                                        if cancel_drain_ms > 0
                                            && let Some(tok) = stream_resp.cancel_token.as_ref()
                                        {
                                            tok.cancel();
                                            // Keep reading upstream terminal frame (with real usage)
                                            // until the pump finishes or our safety ceiling expires.
                                            cancel_deadline = Some(
                                                tokio::time::Instant::now()
                                                    + std::time::Duration::from_millis(
                                                        cancel_drain_ms.saturating_add(500),
                                                    ),
                                            );
                                        } else {
                                            break;
                                        }
                                    }
                                }
                                WsIngressAction::Closed => {
                                    stream_closed = true;
                                    break;
                                }
                            }
                        }
                        () = async {
                            match cancel_deadline {
                                Some(at) => tokio::time::sleep_until(at).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            break;
                        }
                        maybe_chunk = stream_resp.body_rx.recv() => {
                            let Some(chunk) = maybe_chunk else {
                                break;
                            };
                            line_buf.extend_from_slice(&chunk);
                            while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
                                let line_bytes: Vec<u8> = line_buf.drain(..=nl).collect();
                                let line = String::from_utf8_lossy(&line_bytes);
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    observer.observe_frame_str(trimmed);
                                    if socket
                                        .send(WsMessage::Text(trimmed.to_owned().into()))
                                        .await
                                        .is_err()
                                    {
                                        stream_closed = true;
                                        break;
                                    }
                                    if stream_cancelled && observer.terminal.is_some() {
                                        break;
                                    }
                                }
                            }
                            if stream_closed || (stream_cancelled && observer.terminal.is_some()) {
                                break;
                            }
                        }
                        _ = async {
                            match ws_ping_interval.as_mut() {
                                Some(iv) => {
                                    iv.tick().await;
                                }
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            if socket.send(WsMessage::Ping(Bytes::new())).await.is_err() {
                                stream_closed = true;
                                break;
                            }
                        }
                    }
                }
                // Wake tx.closed() in the pump before any further await.
                drop(stream_resp.body_rx);
                if !stream_closed && observer.terminal.is_none() && !line_buf.is_empty() {
                    let rem = String::from_utf8_lossy(&line_buf);
                    let trimmed = rem.trim();
                    if !trimmed.is_empty() {
                        observer.observe_frame_str(trimmed);
                        let _ = socket
                            .send(WsMessage::Text(trimmed.to_owned().into()))
                            .await;
                    }
                }
                drop(conc_permit);
                if stream_closed {
                    break;
                }
                if stream_cancelled {
                    if let Some(end) = observer.interrupt() {
                        if socket.send(WsMessage::Text(end.into())).await.is_err() {
                            break;
                        }
                    }
                }
                if observer.should_remember() {
                    if let Some(resp_id) = observer.response_id.clone() {
                        remember_ws_turn_replay(
                            &mut replay,
                            used_prev_store_fallback,
                            resp_id,
                            turn_input_snapshot,
                            observer.resolved_output(),
                            turn_session_fields,
                            turn_request_defaults,
                            ws_chain_session_id,
                            false,
                            turn_window,
                            stream_resp.response_metadata,
                        );
                    }
                }
            }
            Ok(UnifiedExecutionOutcome::Immediate(rendered)) => {
                drop(conc_permit);
                let err_frame = ws_rendered_error_frame(&rendered).to_string();
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(GatewayError::Schedule(sched_err)) => {
                drop(conc_permit);
                let is_model_unsupported = matches!(
                    &sched_err,
                    scheduler_proto::ScheduleError::PoolExhausted { explain, .. }
                        if !explain.excluded.is_empty()
                            && explain.order.is_empty()
                            && explain
                                .excluded
                                .iter()
                                .all(|e| e.reason == scheduler_proto::ExcludeReason::ModelUnsupported)
                );
                let err_frame =
                    if let Some(sec) = gateway_upstream::schedule_busy_retry_after(&sched_err) {
                        let mut frame = ws_error_frame_value(
                            429,
                            "rate_limit_error",
                            "pool_overloaded",
                            gateway_upstream::CLIENT_POOL_BUSY_MESSAGE.to_owned(),
                            None,
                            Some(json!({ "retry_after_sec": sec })),
                            None,
                        );
                        ws_retry_after(&mut frame, Some(sec));
                        frame.to_string()
                    } else {
                        let (status, err_type, code_str) = if is_model_unsupported {
                            (404u16, "invalid_request_error", "model_not_found")
                        } else {
                            let st = sched_err.http_status_code();
                            let ty = match st {
                                429 => "rate_limit_error",
                                403 => "permission_error",
                                400 | 422 => "invalid_request_error",
                                _ => "api_error",
                            };
                            (st, ty, sched_err.code().as_str())
                        };
                        let retry = sched_err.retry_after_sec();
                        let details = retry.map(|sec| json!({ "retry_after_sec": sec }));
                        let mut frame = ws_error_frame_value(
                            status,
                            err_type,
                            code_str,
                            sched_err.to_string(),
                            None,
                            details,
                            None,
                        );
                        ws_retry_after(&mut frame, retry);
                        frame.to_string()
                    };
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(GatewayError::Proto(proto_err)) => {
                drop(conc_permit);
                let err_frame = ws_error_frame(
                    400,
                    "invalid_request_error",
                    "invalid_request",
                    proto_err.to_string(),
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Ok(UnifiedExecutionOutcome::FallbackToNode) | Err(_) => {
                drop(conc_permit);
                let err_frame = ws_error_frame(
                    502,
                    "api_error",
                    "upstream_unavailable",
                    "Responses WebSocket upstream unavailable",
                    None,
                    None,
                    None,
                );
                if socket
                    .send(WsMessage::Text(err_frame.into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}
