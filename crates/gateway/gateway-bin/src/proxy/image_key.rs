//! Image-only credentials terminate here, before ordinary inference or proxy dispatch.
use super::{GatewayHttpState, extract_api_key_token_with_uri, localized_error_response};
use crate::p2_routes;
use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use gateway_ir::{ImageOperation, WireProtocol, resolve_image_model};
use gateway_store::{ApiKeyAuthRecord, KeyMode};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyOperation {
    Images(ImageOperation),
    Bridge,
    Models,
    SelfQuota,
    SelfUsage,
    Other,
}

impl KeyOperation {
    pub(super) fn classify(req: &Request) -> Self {
        let headers = req.headers();
        let path = req.uri().path();
        if [
            "upgrade",
            "sec-websocket-key",
            "sec-websocket-version",
            "x-http-method-override",
            "x-method-override",
            "x-http-method",
            "x-original-url",
            "x-rewrite-url",
            "x-vm2api-gemini-transport",
        ]
        .iter()
        .any(|name| headers.contains_key(*name))
            || headers.get_all(header::CONNECTION).iter().any(|v| {
                v.to_str().is_ok_and(|s| {
                    s.split(',')
                        .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
                })
            })
            || url::form_urlencoded::parse(req.uri().query().unwrap_or_default().as_bytes())
                .any(|(name, _)| name.eq_ignore_ascii_case("_method"))
            || path.contains('%')
            || path.split('/').any(|s| matches!(s, "." | ".."))
        {
            return Self::Other;
        }
        match (req.method(), path) {
            (&Method::POST, "/v1/images/generations") => Self::Images(ImageOperation::Generations),
            (&Method::POST, "/v1/images/edits") => Self::Images(ImageOperation::Edits),
            (&Method::POST, "/v1/chat/completions" | "/v1/responses") => Self::Bridge,
            (&Method::GET, "/v1/me/quota") => Self::SelfQuota,
            (&Method::GET, "/v1/me/usage") => Self::SelfUsage,
            (&Method::GET, _)
                if (path.starts_with("/v1/models") || path.starts_with("/v1beta/models"))
                    && p2_routes::parse_models_route(path).is_some() =>
            {
                Self::Models
            }
            _ => Self::Other,
        }
    }
}

pub(crate) fn authorize_key_operation(key: &ApiKeyAuthRecord, operation: KeyOperation) -> bool {
    key.key_mode == KeyMode::Standard
        || matches!(
            operation,
            KeyOperation::Images(_)
                | KeyOperation::Bridge
                | KeyOperation::Models
                | KeyOperation::SelfQuota
                | KeyOperation::SelfUsage
        )
}

fn error(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (
        status,
        Json(json!({"error": {"code": code, "message": message}})),
    )
        .into_response()
}

pub(crate) fn image_forbidden() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "image_only_key_forbidden",
        "Operation unavailable to image-only keys",
    )
}

fn conflict() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "conflicting_credentials",
        "Supply exactly one credential",
    )
}

// Inspect duplicates as well as the credential selected by the ordinary precedence rules.
fn credentials(headers: &HeaderMap, uri: &Uri) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut push = |token: &str| {
        let token = token.trim();
        if !token.is_empty() && tokens.len() < 9 {
            tokens.push(token.to_owned());
        }
    };
    for name in [
        "x-api-key",
        "x-goog-api-key",
        "x-panel-token",
        "authorization",
    ] {
        for value in headers.get_all(name).iter().filter_map(|v| v.to_str().ok()) {
            if name == "authorization" {
                if let Some((scheme, token)) = value.trim().split_once(char::is_whitespace)
                    && scheme.eq_ignore_ascii_case("bearer")
                {
                    push(token);
                }
            } else {
                push(value);
            }
        }
    }
    for cookie in headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        for pair in cookie.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=')
                && matches!(name.trim(), "kin_panel_token" | "kin_console_token")
            {
                push(value);
                if value.contains('%') {
                    push(&p2_routes::percent_decode(value));
                }
            }
        }
    }
    for pair in uri.query().unwrap_or_default().split('&') {
        if let Some((name, value)) = url::form_urlencoded::parse(pair.as_bytes()).next()
            && name == "key"
        {
            push(&value);
            if let Some(raw) = pair.strip_prefix("key=")
                && raw != value
            {
                push(raw);
            }
        }
    }
    tokens
}

pub(super) async fn check_credentials(
    state: &GatewayHttpState,
    headers: &HeaderMap,
    uri: &Uri,
    operation: KeyOperation,
) -> Result<Option<ApiKeyAuthRecord>, Response> {
    let tokens = credentials(headers, uri);
    if tokens.is_empty() {
        return Ok(None);
    }
    if tokens.len() > 8 {
        return Err(conflict());
    }
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "auth_store_unavailable",
            "Cannot verify API key capabilities",
        )
    };
    let Some(dp) = state.dataplane.as_ref() else {
        // Pure proxy deployments still accept upstream keys. Image-only keys are
        // server-issued in the managed sk-vm- namespace, never custom credentials.
        if state.dataplane_mode == crate::config::DataplaneMode::Off
            && !tokens.iter().any(|token| token.starts_with("sk-vm-"))
        {
            return Ok(None);
        }
        return Err(unavailable());
    };
    let selected = extract_api_key_token_with_uri(headers, Some(uri));
    let routing = dp.fleet_store.routing();
    let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let ms = gateway_upstream::effective_pre_commit_deadline_ms(cfg.total_retry_deadline_ms, false);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    let mut verified = None;
    for token in &tokens {
        let Some(key) =
            tokio::time::timeout_at(deadline, dp.auth_store.authenticate_api_key(token))
                .await
                .map_err(|_| {
                    localized_error_response(
                        WireProtocol::OpenAiChat,
                        504,
                        "gateway_timeout",
                        format!("pre-commit deadline ({ms}ms) exceeded during authentication"),
                    )
                })?
                .map_err(|_| unavailable())?
        else {
            continue;
        };
        if key.key_mode == KeyMode::ImageOnly
            && (tokens.len() != 1 || selected.as_ref() != Some(token))
        {
            return Err(conflict());
        }
        if !authorize_key_operation(&key, operation) {
            return Err(image_forbidden());
        }
        if selected.as_ref() == Some(token) {
            verified = Some(key);
        }
    }
    Ok(verified)
}

pub(super) async fn dispatch(
    state: &GatewayHttpState,
    req: Request,
    key: ApiKeyAuthRecord,
    operation: KeyOperation,
) -> Response {
    let Some(dp) = state.dataplane.as_ref() else {
        return image_forbidden();
    };
    match operation {
        KeyOperation::SelfQuota => {
            return p2_routes::handle_me_quota(state, dp, req.headers(), req.uri()).await;
        }
        KeyOperation::SelfUsage => {
            return p2_routes::handle_me_usage(state, dp, req.headers(), req.uri()).await;
        }
        KeyOperation::Models => {
            let (key, _) = match super::auth_quota::authenticate_and_gate_quota_inner(
                dp,
                None,
                req.headers(),
                req.uri(),
                WireProtocol::OpenAiChat,
                false,
                None,
                Some(key),
                operation,
            )
            .await
            {
                Ok(result) => result,
                Err(resp) => return resp,
            };
            return p2_routes::image_models_response(&key, req.uri());
        }
        KeyOperation::Other => return image_forbidden(),
        KeyOperation::Bridge | KeyOperation::Images(_) => {}
    }
    let routing = dp.fleet_store.routing();
    let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let ms = gateway_upstream::effective_pre_commit_deadline_ms(cfg.total_retry_deadline_ms, false);
    let start = req
        .extensions()
        .get::<super::IngressStart>()
        .map_or_else(tokio::time::Instant::now, |start| start.1);
    let deadline = start + Duration::from_millis(ms);
    let (parts, bytes) =
        match p2_routes::read_decompressed_request_parts(state, &routing.raw, req, deadline, ms)
            .await
        {
            Ok(parts) => parts,
            Err(resp) => return resp,
        };
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let raw = match requested_model(operation, content_type, &bytes) {
        Ok(model) => model,
        Err(resp) => return resp,
    };
    let Some(raw) = raw.filter(|s| !s.trim_matches(' ').is_empty()) else {
        return error(
            StatusCode::BAD_REQUEST,
            "image_model_required",
            "An explicit image model is required",
        );
    };
    let Some(model) = resolve_image_model(&raw) else {
        return image_forbidden();
    };
    if let KeyOperation::Images(op) = operation
        && !model.operations.contains(&op)
    {
        return image_forbidden();
    }
    if !key
        .allowed_models
        .iter()
        .any(|id| resolve_image_model(id) == Some(model))
    {
        return error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Image model is outside the key allowlist",
        );
    }
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "image_key_feature_not_ready",
        "Image-only routing and billing are not available yet",
    )
}

const FORBIDDEN: &[&str] = &[
    "tools",
    "tool_choice",
    "functions",
    "function_call",
    "previous_response_id",
    "audio",
];

fn contains_forbidden(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            matches!(
                map.get("type").and_then(Value::as_str),
                Some(
                    "function_call"
                        | "function_call_output"
                        | "image_generation"
                        | "image_generation_call"
                        | "input_audio"
                )
            ) || map
                .iter()
                .any(|(name, v)| FORBIDDEN.contains(&name.as_str()) || contains_forbidden(v))
        }
        Value::Array(items) => items.iter().any(contains_forbidden),
        _ => false,
    }
}

fn requested_model(
    operation: KeyOperation,
    content_type: &str,
    bytes: &[u8],
) -> Result<Option<String>, Response> {
    let invalid = || {
        error(
            StatusCode::BAD_REQUEST,
            "invalid_image_request",
            "Invalid image request body",
        )
    };
    if operation == KeyOperation::Images(ImageOperation::Edits)
        && p2_routes::is_multipart_form_data(content_type)
    {
        let mut model = None;
        for field in p2_routes::split_multipart_form(bytes, content_type).ok_or_else(invalid)? {
            if FORBIDDEN.contains(&field.name.as_str()) {
                return Err(image_forbidden());
            }
            if field.name == "model" {
                if field.is_file || model.is_some() {
                    return Err(invalid());
                }
                model = Some(
                    std::str::from_utf8(field.data)
                        .map_err(|_| invalid())?
                        .to_owned(),
                );
            }
        }
        return Ok(model);
    }
    // Serde struct fields reject duplicate model keys, including JSON-escaped spellings.
    #[derive(Deserialize)]
    struct Input {
        model: Option<String>,
        #[serde(flatten)]
        fields: serde_json::Map<String, Value>,
    }
    let input: Input = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if contains_forbidden(&Value::Object(input.fields)) {
        return Err(image_forbidden());
    }
    Ok(input.model)
}
