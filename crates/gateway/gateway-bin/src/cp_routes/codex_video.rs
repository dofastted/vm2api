//! Direct upload control plane and the restricted MCP endpoint for video and Sound (Codex kernel
//! ABI 2). What only concerns Sound is in `codex_sound`.
//!
//! The client uploads straight to the signed upstream URL, so media bytes never reach the
//! gateway. Only `file_id` ownership is kept (see `CodexFileOwnershipRegistry`): confirming a
//! file or calling a tool must come from the key that created it and runs on the same account.

use super::codex_media::{MediaCall, MediaOperation, json_rpc_failure};
use super::codex_sound::{self, SoundCharge};
use super::inference_extra::{
    check_codex_key_scope, collect_non_codex_vm_exclusions, header_trimmed,
    map_codex_feature_error, read_bounded_decompressed_body,
};
use crate::handover::InflightGuard;
use crate::p2_routes::{
    ActionAcquireSpec, MediaBilling, action_timeouts_for_codex, build_action_acquire_request,
    codex_account_ref, resolve_codex_env_generation, schedule_error_to_response,
};
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, PaidWork, acquire_key_and_user_conc_or_429,
    authenticate_and_gate_quota_bounded, localized_error_response, resolve_request_id,
    rollback_rpm_bounded, stamp_dataplane_response, used_up_refusal,
};
use axum::Json;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::WireProtocol;
use gateway_platform::codex_oauth::CodexKeyScope;
use gateway_store::{ApiKeyAuthRecord, VmRuntimeRecord};
use gateway_upstream::{
    CODEX_CAP_SOUND_MCP, CODEX_CAP_VIDEO_FILES, CODEX_CAP_VIDEO_MCP, CodexFileLookupResult,
    CodexFileOwnership, CodexKernelFeatureError, CodexMediaKind, CodexVideoFile, LeaseGuard,
    body_is_account_binding_changed,
};
use scheduler_proto::{
    ErrorClass, ExcludeReason, FailureReport, ModelFamily, NodeKey, ReleaseOutcome, ScheduleError,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;
use vm2_core::routing::{CodexMedia, CodexMediaPrices};

const FILES_PATH: &str = "/v1/openai/backend-api/files";
const MCP_PATH: &str = "/v1/openai/backend-api/ps/mcp";
const DEFAULT_MODEL: &str = "gpt-5.4";
/// The only video tool that is charged.
const VIDEO_VIEW: &str = "video_understanding.video_view";
/// The kernel rejects larger operation bodies.
const MAX_BODY_BYTES: usize = 128 * 1024;
/// Tool results inline frames and audio as Base64; the kernel caps the upstream reply at 64 MiB.
const MAX_RESPONSE_BYTES: usize = 65 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CodexVideoRoute {
    Create,
    Confirm(String),
    Mcp,
}

pub(crate) fn parse_codex_video_path(path: &str) -> Option<CodexVideoRoute> {
    match path {
        FILES_PATH => return Some(CodexVideoRoute::Create),
        MCP_PATH => return Some(CodexVideoRoute::Mcp),
        _ => {}
    }
    let id = path
        .strip_prefix(FILES_PATH)?
        .strip_prefix('/')?
        .strip_suffix("/uploaded")?;
    valid_file_id(id).then(|| CodexVideoRoute::Confirm(id.to_owned()))
}

/// The kernel interpolates the ID into an upstream path, so only a single plain segment is valid.
pub(super) fn valid_file_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(super) fn reject(status: u16, code: &'static str, message: impl Into<String>) -> Response {
    localized_error_response(WireProtocol::OpenAiResponses, status, code, message)
}

pub(super) fn invalid(message: impl Into<String>) -> Response {
    reject(400, "invalid_request_error", message)
}

pub(super) fn video_disabled() -> Response {
    reject(
        403,
        "codex_video_disabled",
        "Codex video is disabled by the administrator",
    )
}

fn sound_disabled() -> Response {
    reject(
        403,
        "codex_sound_disabled",
        "Codex Sound is disabled by the administrator",
    )
}

/// Unknown, expired and foreign files share one answer so IDs cannot be probed.
fn unavailable() -> Response {
    reject(
        404,
        "video_file_unavailable",
        "The video file is unavailable for this API key; upload it again",
    )
}

pub(super) fn registry_unavailable() -> Response {
    reject(
        503,
        "file_registry_unavailable",
        "File ownership cannot be verified right now; please retry",
    )
}

pub(super) fn url_hash(url: &str) -> String {
    Sha256::digest(url.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `notifications/initialized` and `ping` need no upstream account.
fn mcp_control_reply(message: &Value) -> Option<Response> {
    if message["jsonrpc"] != "2.0" {
        return None;
    }
    let id = message.get("id");
    match message["method"].as_str()? {
        "notifications/initialized" if id.is_none() => Some(StatusCode::ACCEPTED.into_response()),
        "ping" => id
            .filter(|id| id.is_string() || id.is_i64() || id.is_u64())
            .map(|id| Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})).into_response()),
        _ => None,
    }
}

/// File a `tools/call` refers to, plus the hash of the `download_url` it presents.
fn tool_call_file(message: &Value) -> Result<(String, Option<String>), Response> {
    let args = &message["params"]["arguments"];
    let (id, hash) = match message["params"]["name"].as_str() {
        Some("video_understanding.get_metadata") => {
            let url = args["path"]["download_url"]
                .as_str()
                .filter(|url| !url.is_empty())
                .ok_or_else(|| invalid("arguments.path.download_url is required"))?;
            (args["path"]["file_id"].as_str(), Some(url_hash(url)))
        }
        Some(VIDEO_VIEW) => (
            args["source_ref"]
                .as_str()
                .and_then(|s| s.strip_prefix("sediment://")),
            None,
        ),
        _ => return Err(invalid("Unsupported video tool")),
    };
    let id = id
        .filter(|id| valid_file_id(id))
        .ok_or_else(|| invalid("The tool arguments carry no valid video file reference"))?;
    Ok((id.to_owned(), hash))
}

pub(crate) async fn handle_codex_video(
    state: &GatewayHttpState,
    route: CodexVideoRoute,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    // Keep the large video future out of the shared router's poll frame, even on other routes.
    let resp = match Box::pin(handle_inner(state, route, req_id.clone(), req, inflight)).await {
        Ok(resp) | Err(resp) => resp,
    };
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiResponses), req_id.as_str()).await
}

async fn handle_inner(
    state: &GatewayHttpState,
    route: CodexVideoRoute,
    req_id: CompactString,
    req: Request,
    inflight: InflightGuard,
) -> Result<Response, Response> {
    let started_at = tokio::time::Instant::now();
    let dp = state.dataplane.as_ref().ok_or_else(|| {
        reject(
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        )
    })?;
    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    if routing.raw["codex"]["enabled"] == false {
        return Err(reject(400, "codex_disabled", "Codex routing is disabled"));
    }
    let media = CodexMedia::of(&routing.raw["codex"]);
    let cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let deadline_ms = cfg.total_retry_deadline_ms.max(1);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);

    // Authenticate and admit before reading the body. Which tool is called, and so whether a
    // used-up key may still collect its audio with it, only shows afterwards.
    let paid_work = (media.sound && route == CodexVideoRoute::Mcp).then_some(PaidWork::Unread);
    let (api_key, rpm) = authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        true,
        deadline,
        format!("Codex media pre-commit deadline ({deadline_ms}ms) exceeded"),
        paid_work,
    )
    .await?;
    let admitted = match check_codex_key_scope(&api_key, None, DEFAULT_MODEL) {
        Ok(model) => acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::OpenAiResponses)
            .await
            .map(|permit| (model, permit)),
        Err(resp) => Err(resp),
    };
    let (default_model, permit) = match admitted {
        Ok(v) => v,
        Err(resp) => {
            if let Some(rpm) = rpm {
                rollback_rpm_bounded(dp, &state.handover, api_key.id.as_str(), rpm, deadline).await;
            }
            return Err(resp);
        }
    };

    let (parts, bytes) =
        read_bounded_decompressed_body(req, MAX_BODY_BYTES, deadline, deadline_ms).await?;
    let mut body: Value = if bytes.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&bytes).map_err(|_| invalid("Request body must be valid JSON"))?
    };
    if !body.is_object() {
        return Err(invalid("Request body must be a JSON object"));
    }

    let kind = requested_kind(&route, &body, media);
    let mut refusal = None;
    if paid_work.is_some() && !codex_sound::collects_paid_task(&body) {
        refusal = used_up_refusal(&api_key, WireProtocol::OpenAiResponses);
    }
    // Confirming only finishes an upload that was created while its switch was still on.
    if refusal.is_none() && !matches!(route, CodexVideoRoute::Confirm(_)) {
        refusal = match kind {
            CodexMediaKind::Video if !media.video => Some(video_disabled()),
            CodexMediaKind::Sound if !media.sound => Some(sound_disabled()),
            _ => None,
        };
    }
    if let Some(resp) = refusal {
        if let Some(rpm) = rpm {
            rollback_rpm_bounded(dp, &state.handover, api_key.id.as_str(), rpm, deadline).await;
        }
        return Err(resp);
    }

    let mut session = None;
    let mut model = default_model;
    let mut billing = MediaBilling::LogOnly;
    // File this request works on, plus the hash of the `download_url` it presents.
    let mut file = None;
    let mut task_id = None;
    let list_both = route == CodexVideoRoute::Mcp
        && media.video
        && media.sound
        && body["method"] == "tools/list";
    let name = match &route {
        CodexVideoRoute::Create => {
            if let Some(m) = body["codex_model"].as_str() {
                model = check_codex_key_scope(&api_key, Some(m), DEFAULT_MODEL)?;
            }
            // The thread only steers scheduling towards the conversation's account.
            let thread = body
                .as_object_mut()
                .and_then(|o| o.remove("codex_thread_id"));
            session = header_trimmed(&parts.headers, "x-session-id")
                .or_else(|| header_trimmed(&parts.headers, "session-id"))
                .or_else(|| {
                    thread
                        .as_ref()
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                })
                .map(CompactString::from);
            "files.create"
        }
        CodexVideoRoute::Confirm(id) => {
            file = Some((id.clone(), None));
            body = json!({"file_id": id, "confirm": body});
            "files.confirm"
        }
        CodexVideoRoute::Mcp => {
            if let Some(resp) = mcp_control_reply(&body) {
                return Ok(resp);
            }
            let name = match body["method"].as_str() {
                Some("tools/call") if kind == CodexMediaKind::Sound => {
                    let call = codex_sound::parse_call(&body)?;
                    let prices = CodexMediaPrices::of(&routing.raw["codex"]);
                    if let Some(charge) = call.charge {
                        let (key, price) = match charge {
                            SoundCharge::Generate => ("sound_generate", prices.sound_generate),
                            SoundCharge::Extend => ("sound_extend", prices.sound_extend),
                        };
                        billing = MediaBilling::PerCall { key, price };
                    }
                    file = call.file.map(|(id, hash)| (id, Some(hash)));
                    task_id = call.task;
                    call.name
                }
                Some("tools/call") => {
                    file = Some(tool_call_file(&body)?);
                    if body["params"]["name"] == VIDEO_VIEW {
                        billing = MediaBilling::PerCall {
                            key: "video_view",
                            price: CodexMediaPrices::of(&routing.raw["codex"]).video_view,
                        };
                        VIDEO_VIEW
                    } else {
                        "video_understanding.get_metadata"
                    }
                }
                Some("initialize") => match kind {
                    CodexMediaKind::Video => "video_understanding.initialize",
                    CodexMediaKind::Sound => "sound.initialize",
                },
                Some("tools/list") => match kind {
                    CodexMediaKind::Video => "video_understanding.tools_list",
                    CodexMediaKind::Sound => "sound.tools_list",
                },
                _ => match kind {
                    CodexMediaKind::Video => "video_understanding.other",
                    CodexMediaKind::Sound => "sound.other",
                },
            };
            if let Some(scope) =
                CodexKeyScope::from_routing(&dp.fleet_store.routing().raw, api_key.id.as_str())
                && let Some(meta) = body.pointer_mut("/params/_meta")
            {
                scope.metadata(meta);
            }
            name
        }
    };

    let (protocol, via) = channel(kind);
    let operation = MediaOperation {
        protocol,
        via,
        name: name.to_owned(),
        billing,
    };
    let call = MediaCall::new(
        dp,
        api_key,
        (&parts.method, &parts.uri, &parts.headers),
        req_id,
        operation,
        (started_at, deadline),
        (Some(permit), inflight),
    );
    let handover = Arc::clone(&state.handover);
    let resp = call
        .run(move |call| {
            Box::pin(async move {
                let mut kind = kind;
                let file = match file {
                    Some((id, hash)) => {
                        Some(usable_file(&call.dp, &call.api_key, &route, kind, id, hash).await?)
                    }
                    None => None,
                };
                if let Some((_, _, stored)) = &file {
                    model =
                        check_codex_key_scope(&call.api_key, Some(&stored.model), DEFAULT_MODEL)?;
                    kind = stored.kind;
                    let (protocol, via) = channel(kind);
                    call.set_channel(protocol, via);
                }
                let task = match &task_id {
                    Some(id) => Some(codex_sound::owned_task(&call.dp, &call.api_key, id).await?),
                    None => None,
                };
                if let (Some((_, file, _)), Some(task)) = (&file, &task)
                    && (file.node_key != task.node_key
                        || file.account_id != task.account_id
                        || file.binding_generation != task.binding_generation)
                {
                    return Err(codex_sound::task_unavailable());
                }
                call.reserve(&handover, rpm).await?;
                if list_both {
                    return codex_sound::list_all_tools(call, &body, &model).await;
                }
                let mut operation = Operation::mcp(kind, &model, &body);
                match (&route, kind) {
                    (CodexVideoRoute::Create, CodexMediaKind::Video) => {
                        (operation.op, operation.capability) =
                            ("video_create", CODEX_CAP_VIDEO_FILES);
                    }
                    (CodexVideoRoute::Create, CodexMediaKind::Sound) => {
                        (operation.op, operation.capability) =
                            ("sound_create", CODEX_CAP_SOUND_MCP);
                    }
                    (CodexVideoRoute::Confirm(_), _) => {
                        (operation.op, operation.capability) =
                            ("video_confirm", CODEX_CAP_VIDEO_FILES);
                        operation.gone = unavailable;
                    }
                    (CodexVideoRoute::Mcp, _) if task.is_some() => {
                        operation.gone = codex_sound::task_unavailable;
                    }
                    (CodexVideoRoute::Mcp, _) => {}
                }
                operation.owner = task.as_ref().or(file.as_ref().map(|(_, owner, _)| owner));
                operation.session = session;
                operation.once = kind == CodexMediaKind::Sound
                    && matches!(billing, MediaBilling::PerCall { .. });
                serve(call, &route, operation, file.clone(), task_id.as_deref()).await
            })
        })
        .await;
    Ok(resp)
}

/// Log protocol and channel of each kind.
fn channel(kind: CodexMediaKind) -> (&'static str, &'static str) {
    match kind {
        CodexMediaKind::Video => ("openai.video", "codex-video"),
        CodexMediaKind::Sound => ("openai.sound", "codex-sound"),
    }
}

/// What a request is for. A confirmation only learns that from the stored file, and discovery is
/// answered by video unless only Sound is on.
fn requested_kind(route: &CodexVideoRoute, body: &Value, media: CodexMedia) -> CodexMediaKind {
    let sound = match route {
        CodexVideoRoute::Create => body["codex_connector_id"] == codex_sound::CONNECTOR,
        CodexVideoRoute::Confirm(_) => false,
        CodexVideoRoute::Mcp if body["method"] == "tools/call" => codex_sound::is_sound_tool(body),
        CodexVideoRoute::Mcp => media.sound && !media.video,
    };
    if sound {
        CodexMediaKind::Sound
    } else {
        CodexMediaKind::Video
    }
}

type OwnedFile = (String, CodexFileOwnership, CodexVideoFile);

/// A tool only takes a confirmed file of its own kind, presented with the `download_url` it was
/// confirmed with.
async fn usable_file(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    route: &CodexVideoRoute,
    kind: CodexMediaKind,
    id: String,
    hash: Option<String>,
) -> Result<OwnedFile, Response> {
    let gone = gone(kind);
    let owned = owned_file(dp, api_key, id).await?.ok_or_else(gone)?;
    let stored = &owned.2;
    let known = &stored.download_hash;
    if *route == CodexVideoRoute::Mcp
        && (stored.kind != kind
            || known.is_none()
            || hash.is_some_and(|h| Some(&h) != known.as_ref()))
    {
        return Err(gone());
    }
    Ok(owned)
}

fn gone(kind: CodexMediaKind) -> fn() -> Response {
    match kind {
        CodexMediaKind::Video => unavailable,
        CodexMediaKind::Sound => codex_sound::file_unavailable,
    }
}

async fn serve(
    call: &mut MediaCall,
    route: &CodexVideoRoute,
    operation: Operation<'_>,
    file: Option<OwnedFile>,
    task_id: Option<&str>,
) -> Result<Response, Response> {
    let (kind, model, once) = (operation.kind, operation.model, operation.once);
    let done = dispatch(call, operation).await?;

    match route {
        CodexVideoRoute::Create => {
            let value = parse_reply(&done.body)?;
            let id = value["file_id"]
                .as_str()
                .filter(|id| valid_file_id(id))
                .ok_or_else(bad_reply)?;
            let mut owner = done.ownership(&call.api_key);
            owner.video = Some(CodexVideoFile {
                kind,
                model: model.into(),
                download_hash: None,
            });
            save(&call.dp, id, owner).await?;
        }
        CodexVideoRoute::Confirm(_) => {
            let value = parse_reply(&done.body)?;
            if value["status"] == "success"
                && let Some((id, mut owner, mut video)) = file
            {
                let url = value["download_url"].as_str().ok_or_else(bad_reply)?;
                video.download_hash = Some(url_hash(url));
                owner.video = Some(video);
                save(&call.dp, &id, owner).await?;
            }
        }
        CodexVideoRoute::Mcp => {
            call.failure = json_rpc_failure(&done.body);
            if once && call.failure.is_none() {
                codex_sound::settle(call, &done, task_id).await?;
            }
        }
    }
    Ok(json_reply(done.body))
}

pub(super) fn bad_reply() -> Response {
    reject(
        502,
        "upstream_invalid_body",
        "Codex media upstream returned an invalid reply",
    )
}

fn parse_reply(raw: &[u8]) -> Result<Value, Response> {
    serde_json::from_slice(raw).map_err(|_| bad_reply())
}

pub(super) fn json_reply(body: bytes::Bytes) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(body),
    )
        .into_response()
}

pub(super) async fn save(
    dp: &GatewayDataPlane,
    id: &str,
    owner: CodexFileOwnership,
) -> Result<(), Response> {
    dp.failover
        .codex_file_registry()
        .record(id, owner)
        .await
        .map_err(|_| registry_unavailable())
}

async fn owned_file(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    id: String,
) -> Result<Option<OwnedFile>, Response> {
    let found = dp
        .failover
        .codex_file_registry()
        .lookup_checked(&id, api_key.id.as_str())
        .await
        .map_err(|_| registry_unavailable())?;
    let CodexFileLookupResult::Owned(owner) = found else {
        return Ok(None);
    };
    Ok(owner.video.clone().map(|stored| (id, owner, stored)))
}

pub(super) struct Operation<'a> {
    kind: CodexMediaKind,
    op: &'static str,
    capability: &'static str,
    model: &'a str,
    body: &'a Value,
    /// Set for operations on an existing file or task, which only its own account can serve.
    owner: Option<&'a CodexFileOwnership>,
    /// The answer when `owner` is no longer on its slot.
    gone: fn() -> Response,
    session: Option<CompactString>,
    /// Never sent twice, whatever becomes of the first try: the upstream may already be working
    /// on it, and a second one would use the account's allowance again.
    once: bool,
}

impl<'a> Operation<'a> {
    pub(super) fn mcp(kind: CodexMediaKind, model: &'a str, body: &'a Value) -> Self {
        let (op, capability) = match kind {
            CodexMediaKind::Video => ("video_mcp", CODEX_CAP_VIDEO_MCP),
            CodexMediaKind::Sound => ("sound_mcp", CODEX_CAP_SOUND_MCP),
        };
        Self {
            kind,
            op,
            capability,
            model,
            body,
            owner: None,
            gone: gone(kind),
            session: None,
            once: false,
        }
    }
}

pub(super) struct Done {
    pub(super) body: bytes::Bytes,
    pub(super) vm: VmRuntimeRecord,
    pub(super) env_generation: u64,
    pub(super) binding_generation: u64,
}

pub(super) async fn dispatch(
    call: &mut MediaCall,
    operation: Operation<'_>,
) -> Result<Done, Response> {
    let dp = &call.dp.clone();
    let (req_id, deadline) = (&call.req_id.clone(), call.deadline);
    let (first_byte, idle, attempts) = action_timeouts_for_codex(dp);
    let mut excluded: Vec<NodeKey> = match operation.owner {
        Some(owner) => dp
            .engine
            .config_snapshot()
            .raw
            .nodes
            .iter()
            .filter(|node| node.node_key != owner.node_key)
            .map(|node| node.node_key.clone())
            .collect(),
        None => collect_non_codex_vm_exclusions(dp),
    };
    if operation.kind == CodexMediaKind::Sound {
        excluded.extend(codex_sound::unpaid_nodes(dp));
    }
    let attempts = if operation.owner.is_some() || operation.once {
        1
    } else {
        attempts
    };
    let mut last: Option<Response> = None;

    // Leases are keyed by request and attempt number, and listing both kinds dispatches twice.
    let earlier = call.attempts;
    for attempt in 1..=attempts {
        let attempt_no = earlier + attempt;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let acquire = build_action_acquire_request(
            dp,
            &call.api_key,
            &call.headers,
            ActionAcquireSpec {
                image_route: None,
                request_id: req_id.clone(),
                codex_body: None,
                attempt_no: attempt_no as u32,
                model_family: ModelFamily::Openai,
                protocol: channel(operation.kind).0,
                model: operation.model,
                default_pool: "__virtual_codex__",
                jev_downgrade_pool_id: None,
                exclude_nodes: excluded.clone(),
                transient_tried_nodes: Vec::new(),
                force_no_queue: attempt > 1,
                session_id_override: Some(
                    operation.session.clone().unwrap_or_else(|| req_id.clone()),
                ),
                max_wait_ms: Some(left.as_millis() as u64),
            },
        )
        .map_err(IntoResponse::into_response)?;
        let acquired = match dp
            .engine
            .acquire_with_deadline(acquire, Some(deadline))
            .await
        {
            Ok(acquired) => acquired,
            Err(err) => {
                tracing::warn!(
                    request_id = %req_id,
                    op = operation.op,
                    attempt,
                    owner = operation.owner.map(|owner| owner.node_key.as_str()),
                    error = %err,
                    accounts = %refused_accounts(&err),
                    "codex media got no account"
                );
                // Prefer the upstream answer over "no more accounts".
                if last.is_none() && operation.kind == CodexMediaKind::Sound {
                    last = codex_sound::no_paid_account(&err, &excluded);
                }
                return Err(last.unwrap_or_else(|| schedule_error_to_response(err)));
            }
        };
        let node = &acquired.selected_node;
        let guard = LeaseGuard::with_node(
            Arc::clone(&dp.engine),
            acquired.lease_id.clone(),
            node.node_key.clone(),
        );
        let vm = dp
            .fleet_store
            .get_vm(node.node_id.as_str())
            .map(|vm| (*vm).clone())
            .unwrap_or_else(|| VmRuntimeRecord {
                vm_id: node.node_id.clone(),
                node_key: node.node_key.clone(),
                ..Default::default()
            });
        if operation.owner.is_some_and(|owner| {
            owner.node_key != node.node_key || owner.account_id != vm.account_id
        }) {
            guard.release_aborted(Some("media_owner_gone".into()));
            return Err((operation.gone)());
        }
        call.tried(&vm);
        let env_generation = resolve_codex_env_generation(dp, &vm).await;
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let exchange = async {
            let (mut resp, binding) = dp
                .failover
                .codex_client()
                .dispatch_video_op(
                    &vm,
                    codex_account_ref(&vm),
                    operation.op,
                    operation.capability,
                    env_generation,
                    operation.owner.and_then(|owner| owner.binding_generation),
                    &format!("{req_id}-a{attempt_no}"),
                    operation.body,
                    first_byte.min(left),
                    idle.min(left),
                )
                .await?;
            let raw = resp
                .body
                .collect_bounded(MAX_RESPONSE_BYTES)
                .await
                .map_err(|e| {
                    CodexKernelFeatureError::Transport(gateway_upstream::GatewayError::Upstream(
                        e.to_string(),
                    ))
                })?;
            Ok::<_, CodexKernelFeatureError>((resp.status, resp.headers, raw, binding))
        };
        match tokio::time::timeout_at(deadline, exchange).await {
            // A reply that fills the limit was cut off there.
            Ok(Ok((status, _, body, _)))
                if status.is_success() && body.len() >= MAX_RESPONSE_BYTES =>
            {
                guard.release_aborted(Some("media_reply_too_large".into()));
                return Err(bad_reply());
            }
            Ok(Ok((status, _, body, binding_generation))) if status.is_success() => {
                guard.commit();
                guard.release_ok(None, None, None);
                return Ok(Done {
                    body,
                    vm,
                    env_generation,
                    binding_generation,
                });
            }
            Ok(Ok((status, up_headers, body, _))) => {
                // The upstream body may describe the account, so it stays out of the log too.
                tracing::warn!(
                    request_id = %req_id,
                    op = operation.op,
                    attempt,
                    node = %node.node_key,
                    status = status.as_u16(),
                    "codex media rejected upstream"
                );
                // The slot was re-bound to another login, which does not hold this file.
                if operation.owner.is_some()
                    && status == StatusCode::CONFLICT
                    && body_is_account_binding_changed(&body)
                {
                    guard.release_aborted(Some("media_owner_gone".into()));
                    return Err((operation.gone)());
                }
                // Many accounts simply lack video or Sound access. Only a rejected login says something
                // about the account itself; anything else must neither cool it down for text
                // turns nor count as a success that clears its recorded failures.
                if status == StatusCode::UNAUTHORIZED {
                    guard.release_failure(
                        ReleaseOutcome::Error,
                        FailureReport {
                            http_status: 401,
                            error_class: ErrorClass::AuthError,
                            ..FailureReport::default()
                        },
                        None,
                    );
                } else {
                    guard.release_aborted(Some("media_request_failed".into()));
                }
                last = Some(upstream_rejection(operation.kind, status, &up_headers));
                if !matches!(status.as_u16(), 401 | 402 | 403 | 429 | 500..=599) {
                    break;
                }
            }
            Ok(Err(
                err @ (CodexKernelFeatureError::UnsupportedCapability { .. }
                | CodexKernelFeatureError::InvalidRequest(_)),
            )) => {
                tracing::warn!(
                    request_id = %req_id,
                    op = operation.op,
                    attempt,
                    node = %node.node_key,
                    error = %err,
                    "codex media not accepted by the kernel"
                );
                guard.release_aborted(Some("media_unsupported".into()));
                return Err(map_codex_feature_error(err));
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    request_id = %req_id,
                    op = operation.op,
                    attempt,
                    node = %node.node_key,
                    error = %err,
                    "codex media kernel call failed"
                );
                guard.release_aborted(Some("media_transport_failed".into()));
                last = Some(map_codex_feature_error(err));
            }
            Err(_) => {
                tracing::warn!(
                    request_id = %req_id,
                    op = operation.op,
                    attempt,
                    node = %node.node_key,
                    "codex media deadline exceeded"
                );
                guard.release_aborted(Some("media_deadline_exceeded".into()));
                break;
            }
        }
        excluded.push(node.node_key.clone());
    }
    Err(last.unwrap_or_else(|| reject(504, "worker_timeout", "Codex media deadline exceeded")))
}

/// Why the accounts this operation could use were refused: full ones stay in `order`, the rest are
/// in `excluded`. The nodes it ruled out itself (every other account, for an existing file) would
/// bury the one that matters.
fn refused_accounts(err: &ScheduleError) -> String {
    let Some(explain) = err.explain() else {
        return String::new();
    };
    let waited = explain.order.iter().map(|entry| {
        format!(
            "{}:in_flight={}/{},sessions={}/{},account={}/{}",
            entry.node,
            entry.in_flight,
            entry.max_conc,
            entry.active_sessions,
            entry.max_sessions,
            entry.account_in_flight,
            entry.account_max_conc
        )
    });
    let excluded = explain
        .excluded
        .iter()
        .filter(|entry| entry.reason != ExcludeReason::ExplicitExclude)
        .map(|entry| format!("{}:{:?}({})", entry.node, entry.reason, entry.detail));
    waited
        .chain(excluded)
        .take(8)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Upstream error bodies may describe the account, so only the status and retry hint pass through.
fn upstream_rejection(kind: CodexMediaKind, status: StatusCode, headers: &HeaderMap) -> Response {
    // A rejected upstream login is not the caller's credential problem.
    let public = if status == StatusCode::UNAUTHORIZED {
        502
    } else {
        status.as_u16()
    };
    let (code, message) = match kind {
        CodexMediaKind::Video => (
            "video_request_failed",
            format!("Codex video upstream rejected the request (HTTP {status})"),
        ),
        CodexMediaKind::Sound if status == StatusCode::BAD_REQUEST => (
            "sound_request_failed",
            "Codex Sound refused the arguments; a voice_id must come from sound.list_voices"
                .to_owned(),
        ),
        CodexMediaKind::Sound => (
            "sound_request_failed",
            format!("Codex Sound upstream rejected the request (HTTP {status})"),
        ),
    };
    let mut resp = reject(public, code, message);
    if let Some(value) = headers
        .get(header::RETRY_AFTER)
        .and_then(|v| HeaderValue::from_bytes(v.as_bytes()).ok())
    {
        resp.headers_mut().insert(header::RETRY_AFTER, value);
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use scheduler_proto::{DecisionExplain, ExcludedEntry, OrderEntry};

    #[test]
    fn refused_accounts_name_the_full_and_the_cooled_but_not_the_ruled_out() {
        let excluded = |node: &str, reason, detail: &str| ExcludedEntry {
            pool_id: "p".into(),
            node: node.into(),
            reason,
            detail: detail.into(),
            transient_ban: None,
        };
        let err = ScheduleError::PoolExhausted {
            retry_after_sec: None,
            explain: Box::new(DecisionExplain {
                order: vec![OrderEntry {
                    node: "full".into(),
                    tier: 1,
                    sub_weight: 10,
                    sub_bucket: 0,
                    in_flight: 4,
                    max_conc: 4,
                    account_in_flight: 0,
                    account_max_conc: 0,
                    active_sessions: 3,
                    max_sessions: 5,
                    sunk: false,
                }],
                excluded: vec![
                    excluded("other", ExcludeReason::ExplicitExclude, "ruled out"),
                    excluded("cooled", ExcludeReason::NodeCooldown, "10s left"),
                ],
                ..Default::default()
            }),
        };
        assert_eq!(
            refused_accounts(&err),
            "full:in_flight=4/4,sessions=3/5,account=0/0, cooled:NodeCooldown(10s left)"
        );
    }

    #[test]
    fn video_paths_accept_one_plain_file_segment() {
        assert_eq!(
            parse_codex_video_path("/v1/openai/backend-api/files"),
            Some(CodexVideoRoute::Create)
        );
        assert_eq!(
            parse_codex_video_path("/v1/openai/backend-api/files/file_1/uploaded"),
            Some(CodexVideoRoute::Confirm("file_1".into()))
        );
        assert_eq!(
            parse_codex_video_path("/v1/openai/backend-api/ps/mcp"),
            Some(CodexVideoRoute::Mcp)
        );
        for path in [
            "/v1/openai/backend-api/files/../uploaded",
            "/v1/openai/backend-api/files/a/b/uploaded",
            "/v1/openai/backend-api/files/a%2Fb/uploaded",
            "/v1/openai/backend-api/files//uploaded",
            "/v1/openai/backend-api/files/file_1",
            "/v1/openai/backend-api/filesx/file_1/uploaded",
        ] {
            assert_eq!(parse_codex_video_path(path), None, "{path}");
        }
    }
}
