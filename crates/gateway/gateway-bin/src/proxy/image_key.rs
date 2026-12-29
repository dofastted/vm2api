//! Image-only credentials terminate here, before ordinary inference or proxy dispatch.
use super::{GatewayHttpState, extract_api_key_token_with_uri, localized_error_response};
use crate::p2_routes;
use axum::Json;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use gateway_ir::{ImageOperation, WireProtocol, resolve_image_model};
use gateway_store::{ApiKeyAuthRecord, KeyMode};
use gateway_upstream::InboundEndpointKind;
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
        // Reverse proxies may set Connection: upgrade on ordinary HTTP requests.
        // Only the Upgrade header names a requested protocol switch.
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
            (&Method::GET, "/v1/me/quota" | "/api/usage/token") => Self::SelfQuota,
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

// Keep the original list for the raw count limit and image-only conflict checks.
// At most eight entries reach this loop. Compare exact bytes in first-seen order
// without allocating another collection or caching authority across requests.
fn distinct_credentials(tokens: &[String]) -> impl Iterator<Item = &String> {
    tokens
        .iter()
        .enumerate()
        .filter_map(|(i, token)| (!tokens[..i].contains(token)).then_some(token))
}

pub(super) async fn check_credentials(
    state: &GatewayHttpState,
    headers: &HeaderMap,
    uri: &Uri,
    operation: KeyOperation,
    mut timing: Option<&mut super::CredentialTiming>,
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
        return Err(unavailable());
    };
    let selected = extract_api_key_token_with_uri(headers, Some(uri));
    let cfg = dp
        .failover
        .config()
        .before_classification(&dp.fleet_store.routing().raw);
    let ms = gateway_upstream::effective_pre_commit_deadline_ms(cfg.total_retry_deadline_ms, false);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    let mut verified = None;
    if let Some(timing) = timing.as_deref_mut() {
        timing.presented = tokens.len();
    }
    for token in distinct_credentials(&tokens) {
        let began = timing.as_ref().map(|_| std::time::Instant::now());
        let key = tokio::time::timeout_at(deadline, dp.auth_store.authenticate_api_key(token))
            .await
            .map_err(|_| {
                localized_error_response(
                    WireProtocol::OpenAiChat,
                    504,
                    "gateway_timeout",
                    format!("pre-commit deadline ({ms}ms) exceeded during authentication"),
                )
            })?
            .map_err(|_| unavailable())?;
        if let (Some(timing), Some(began)) = (timing.as_deref_mut(), began) {
            timing.lookup_us += began.elapsed().as_micros() as u64;
            timing.lookups += 1;
        }
        let Some(key) = key else {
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
            let (key, _, _) = match super::auth_quota::authenticate_and_gate_quota_inner(
                dp,
                None,
                req.headers(),
                req.uri(),
                WireProtocol::OpenAiChat,
                false,
                None,
                Some(key),
                operation,
                None,
                None,
            )
            .await
            {
                Ok(result) => result,
                Err(resp) => return resp,
            };
            return p2_routes::image_models_response(dp, &key, req.headers(), req.uri()).await;
        }
        KeyOperation::Other => return image_forbidden(),
        KeyOperation::Bridge | KeyOperation::Images(_) => {}
    }
    let routing = dp.fleet_store.routing();
    let cfg = dp.failover.config().before_classification(&routing.raw);
    let ms = gateway_upstream::effective_image_deadline_ms(cfg.total_retry_deadline_ms);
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
    let mut body = match image_body(operation, content_type, &bytes) {
        Ok(body) => body,
        Err(resp) => return resp,
    };
    let Some(raw) = body["model"]
        .as_str()
        .filter(|s| !s.trim_matches(' ').is_empty())
    else {
        return error(
            StatusCode::BAD_REQUEST,
            "image_model_required",
            "An explicit image model is required",
        );
    };
    let Some(model) = resolve_image_model(raw) else {
        return image_forbidden();
    };
    if let KeyOperation::Images(op) = operation
        && !model.operations.contains(&op)
    {
        return image_forbidden();
    }
    if !key.allowed_models.iter().any(|id| id == model.id) {
        return error(
            StatusCode::FORBIDDEN,
            "model_not_allowed",
            "Image model is outside the key allowlist",
        );
    }
    let vendor = if model.provider == gateway_ir::ImageProvider::Google {
        "google"
    } else {
        "openai"
    };
    let selected = dp.fleet_store.routing_for_vendor(routing, vendor);
    let cfg = dp.failover.config().resolve_with_routing(&selected.raw);
    let ms = gateway_upstream::effective_image_deadline_ms(cfg.total_retry_deadline_ms);
    let deadline = start + Duration::from_millis(ms);
    body["model"] = json!(model.id);
    let request = match p2_routes::ImageRequest::parse(body, model, parts.uri.path()) {
        Ok(request) => request,
        Err(response) => return response,
    };
    // Hyper can coalesce HTTP/2 DATA frames. Reject before RPM or a lease
    // until the transport can confirm individual writes for each stream.
    if parts.version != http::Version::HTTP_11 {
        return error(
            StatusCode::HTTP_VERSION_NOT_SUPPORTED,
            "image_transport_unsupported",
            "Use HTTP/1.1 for image delivery",
        );
    }
    if parts
        .extensions
        .get::<axum::extract::ConnectInfo<crate::image_transport::GatewayConnection>>()
        .is_none()
    {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "image_transport_unavailable",
            "Image delivery tracking unavailable",
        );
    }
    let id = format!("img_{}", uuid::Uuid::new_v4().simple());
    let bridge = match parts.uri.path() {
        "/v1/chat/completions" => Some(InboundEndpointKind::OpenAiChatCompletions),
        "/v1/responses" => Some(InboundEndpointKind::OpenAiResponsesHttp),
        _ => None,
    };
    let keepalive = if request.stream {
        gateway_upstream::plan_image_keepalive(bridge.as_ref(), &parts.headers, &selected.raw)
    } else {
        None
    };
    let user_agent = parts
        .headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let (state, dp) = (state.clone(), dp.clone());
    let (request_id, plan) = (id.clone(), keepalive.clone());
    let execute = async move {
        let (key, _, _) = super::auth_quota::authenticate_and_gate_quota_inner(
            &dp,
            state.rate_limiter.as_ref(),
            &parts.headers,
            &parts.uri,
            request.protocol,
            true,
            Some((
                &state.handover,
                deadline,
                "Image admission timed out".into(),
            )),
            Some(key),
            operation,
            None,
            None,
        )
        .await?;
        request
            .execute(
                &dp,
                key,
                parts,
                &request_id,
                state.handover.track_request(),
                deadline,
                plan.as_ref(),
            )
            .await
    };
    let run = Box::pin(async move {
        match tokio::time::timeout_at(deadline, execute).await {
            Ok(Ok(r) | Err(r)) => r,
            Err(_) => error(
                StatusCode::GATEWAY_TIMEOUT,
                "gateway_timeout",
                "Image request timed out",
            ),
        }
    });
    let mut response =
        p2_routes::image_keepalive::respond(keepalive, bridge, user_agent, run).await;
    if let Ok(value) = id.parse() {
        response.headers_mut().insert("x-request-id", value);
    }
    response
}

const FORBIDDEN: &[&str] = &[
    "tools",
    "tool_choice",
    "functions",
    "function_call",
    "previous_response_id",
    "audio",
];

pub(crate) fn contains_forbidden(value: &Value) -> bool {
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

fn image_body(
    operation: KeyOperation,
    content_type: &str,
    bytes: &[u8],
) -> Result<Value, Response> {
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
        let mut fields = std::collections::HashSet::new();
        for field in p2_routes::split_multipart_form(bytes, content_type).ok_or_else(invalid)? {
            if FORBIDDEN.contains(&field.name.as_str()) {
                return Err(image_forbidden());
            }
            if !matches!(field.name.as_str(), "image" | "image[]")
                && !fields.insert(field.name.clone())
            {
                return Err(invalid());
            }
            if field.name == "n" && serde_json::from_slice::<u32>(field.data).is_err() {
                return Err(invalid());
            }
        }
        return p2_routes::normalize_image_edit_body(bytes, content_type, false)
            .map_err(|_| invalid());
    }
    struct UniqueFields;
    impl<'de> serde::de::Visitor<'de> for UniqueFields {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("image request object")
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
            let mut fields = serde_json::Map::new();
            while let Some((key, value)) = map.next_entry::<String, Value>()? {
                if fields.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate field"));
                }
            }
            Ok(Value::Object(fields))
        }
    }
    let mut reader = serde_json::Deserializer::from_slice(bytes);
    let body =
        serde::Deserializer::deserialize_map(&mut reader, UniqueFields).map_err(|_| invalid())?;
    reader.end().map_err(|_| invalid())?;
    if contains_forbidden(&body) {
        return Err(image_forbidden());
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_lookup_keeps_original_multiplicity_and_distinct_secrets() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "synthetic".parse().unwrap());
        headers.insert("x-goog-api-key", "synthetic".parse().unwrap());
        headers.insert(header::AUTHORIZATION, "Bearer synthetic".parse().unwrap());
        let presented = credentials(&headers, &Uri::from_static("/v1/messages"));
        assert_eq!(distinct_credentials(&presented).count(), 1);
        assert_eq!(presented.len(), 3);

        headers.append("x-api-key", "Synthetic".parse().unwrap());
        let uri = Uri::from_static("/v1/models?key=hidden&key=synthetic");
        let presented = credentials(&headers, &uri);
        assert_eq!(
            distinct_credentials(&presented)
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["synthetic", "Synthetic", "hidden"]
        );
        for _ in 0..8 {
            headers.append("x-api-key", "synthetic".parse().unwrap());
        }
        assert_eq!(credentials(&headers, &uri).len(), 9);
    }
}
