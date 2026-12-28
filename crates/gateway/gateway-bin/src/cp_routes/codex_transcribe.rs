//! Native Codex audio transcription proxy (`POST /v1/audio/transcriptions` & `/audio/transcriptions`).
//!
//! Forwards OpenAI transcription aliases (`whisper-1`, `gpt-4o-transcribe`, `gpt-4o-mini-transcribe`)
//! to `https://chatgpt.com/backend-api/transcribe` using a scheduled Codex slot's OAuth bearer token
//! + `chatgpt-account-id` over that slot's configured egress proxy, without touching `kin-codex-kernel`.

use super::inference_extra::{
    TranscriptionForm, check_codex_key_scope, collect_non_codex_vm_exclusions, header_trimmed,
    render_transcription, transcription_error,
};
use super::vm_codex::{load_codex_slot_for_gateway, refresh_codex_slot_tokens};
use crate::p2_routes::{
    ActionAcquireSpec, action_timeouts_for_codex, build_action_acquire_request,
    schedule_error_to_response,
};
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, acquire_key_and_user_conc_or_429,
    authenticate_and_gate_quota_bounded, rollback_rpm_bounded,
};
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use compact_str::CompactString;
use gateway_ir::WireProtocol;
use gateway_store::{
    ApiKeyAuthRecord, BillingDelta, UsageLogRow, canonical_openai_usage_account_id,
};
use gateway_upstream::{
    LeaseGuard, api_key_kind_for_log, emit_sideband_observability, format_utc_rfc3339_ms,
    group_id_for_log,
};
use scheduler_proto::{
    ErrorClass, FailureReport, ModelFamily, NodeKey, NodeType, PoolAvailabilityState,
    ReleaseOutcome, RestrictReason,
};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_TRANSCRIBE_UPSTREAM_URL: &str = "https://chatgpt.com/backend-api/transcribe";
const TRANSCRIBE_USER_AGENT: &str = "codex_cli_rs/0.0.0";
const MAX_TRANSCRIBE_UPSTREAM_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const TRANSCRIBE_UPSTREAM_TIMEOUT_SECS: u64 = 60;
const DEFAULT_TRANSCRIBE_PRICE_USD_PER_MIN: f64 = 0.006;
const MIN_TRANSCRIBE_BILLABLE_SECS: f64 = 10.0;
const FALLBACK_AUDIO_BYTES_PER_SEC: f64 = 16_000.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptionBackendPreference {
    Auto,
    Codex,
    Gemini,
}

pub(crate) fn effective_transcription_backend_preference() -> TranscriptionBackendPreference {
    match std::env::var("KIN_CODEX_TRANSCRIBE_BACKEND")
        .ok()
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("codex") => TranscriptionBackendPreference::Codex,
        Some("gemini") => TranscriptionBackendPreference::Gemini,
        _ => TranscriptionBackendPreference::Auto,
    }
}

pub(crate) fn is_openai_transcription_alias(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "whisper-1" | "gpt-4o-transcribe" | "gpt-4o-mini-transcribe" | "gpt-transcribe"
    )
}

fn effective_transcribe_upstream_url() -> String {
    std::env::var("KIN_CODEX_TRANSCRIBE_UPSTREAM_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_TRANSCRIBE_UPSTREAM_URL.to_owned())
}

fn effective_transcribe_price_usd_per_min() -> f64 {
    std::env::var("KIN_CODEX_TRANSCRIBE_PRICE_USD_PER_MIN")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 10.0)
        .unwrap_or(DEFAULT_TRANSCRIBE_PRICE_USD_PER_MIN)
}

fn explicit_fixed_transcribe_price_usd() -> Option<f64> {
    if std::env::var("KIN_CODEX_TRANSCRIBE_PRICE_USD_PER_MIN")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }
    std::env::var("KIN_CODEX_TRANSCRIBE_PRICE_USD")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 10.0)
}

pub(crate) fn compute_transcribe_equiv_usd(
    audio_duration_secs: Option<f64>,
    file_bytes: usize,
    price_usd_per_min: f64,
    explicit_fixed_usd: Option<f64>,
) -> f64 {
    if let Some(fixed) = explicit_fixed_usd {
        return (fixed * 1e6).round() / 1e6;
    }
    let raw_secs = match audio_duration_secs {
        Some(s) if s.is_finite() && s > 0.0 => s,
        _ => (file_bytes as f64) / FALLBACK_AUDIO_BYTES_PER_SEC,
    };
    let billed_secs = raw_secs.ceil().max(MIN_TRANSCRIBE_BILLABLE_SECS);
    let usd = (billed_secs / 60.0) * price_usd_per_min;
    (usd * 1e6).round() / 1e6
}

/// Prefer `openai-degraded` Codex slots first so audio transcription does not compete with
/// healthy coding slots (disable with `KIN_CODEX_TRANSCRIBE_PREFER_DEGRADED=0`).
fn prefer_degraded_codex_slots() -> bool {
    !matches!(
        std::env::var("KIN_CODEX_TRANSCRIBE_PREFER_DEGRADED")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "FALSE" | "no" | "NO")
    )
}

fn has_available_codex_vm_slot(dp: &GatewayDataPlane) -> bool {
    let live = dp.engine.live_snapshot();
    live.nodes.iter().any(|n| {
        n.node_type == NodeType::CodexVm
            && n.enabled
            && n.availability_state == PoolAvailabilityState::Available
    })
}

/// Decides whether `/v1/audio/transcriptions` should route to Codex native `backend-api/transcribe`.
///
/// - Explicit `gemini-*` models always stay on Gemini.
/// - OpenAI aliases (`whisper-1`, `gpt-4o-transcribe`, `gpt-4o-mini-transcribe`) route to Codex
///   when preference is `codex`, or when `auto` and Codex routing + in-process control plane +
///   OpenAI key scope + at least one available `CodexVm` slot are all present.
pub(crate) fn should_route_to_codex_transcribe(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    requested_model: &str,
    openai_routing_raw: &Value,
) -> bool {
    if !is_openai_transcription_alias(requested_model) {
        return false;
    }
    let pref = effective_transcription_backend_preference();
    if pref == TranscriptionBackendPreference::Gemini {
        return false;
    }
    let codex_enabled = openai_routing_raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        != Some(false);
    let group_type = api_key.effective_group_type();
    let key_allows_openai = api_key.is_master_session()
        || api_key.has_pool_binding()
        || matches!(group_type, "all" | "openai");
    match pref {
        TranscriptionBackendPreference::Codex => true,
        TranscriptionBackendPreference::Auto => {
            codex_enabled
                && state.control_plane.is_some()
                && key_allows_openai
                && has_available_codex_vm_slot(dp)
        }
        TranscriptionBackendPreference::Gemini => false,
    }
}

fn degraded_first_exclusions(
    dp: &GatewayDataPlane,
    base_exclude: &[NodeKey],
    transient_tried: &[NodeKey],
) -> Option<Vec<NodeKey>> {
    let live = dp.engine.live_snapshot();
    let mut has_untried_degraded = false;
    let mut non_degraded_codex = Vec::new();
    for n in &live.nodes {
        if n.node_type != NodeType::CodexVm || !n.enabled {
            continue;
        }
        let is_deg = n.restrict_reasons.contains(&RestrictReason::OpenaiDegraded);
        if is_deg {
            if n.availability_state == PoolAvailabilityState::Available
                && !base_exclude.contains(&n.node_key)
                && !transient_tried.contains(&n.node_key)
            {
                has_untried_degraded = true;
            }
        } else {
            non_degraded_codex.push(n.node_key.clone());
        }
    }
    if !has_untried_degraded || non_degraded_codex.is_empty() {
        return None;
    }
    let mut combined = base_exclude.to_vec();
    for nk in non_degraded_codex {
        if !combined.contains(&nk) {
            combined.push(nk);
        }
    }
    Some(combined)
}

fn default_filename_for_mime(mime: &str) -> &'static str {
    match mime {
        "audio/wav" => "audio.wav",
        "audio/mp3" => "audio.mp3",
        "audio/ogg" => "audio.ogg",
        "audio/flac" => "audio.flac",
        "audio/webm" => "audio.webm",
        "audio/aac" => "audio.m4a",
        "audio/aiff" => "audio.aiff",
        _ => "audio.wav",
    }
}

pub(crate) fn sanitize_filename_for_multipart(raw: Option<&str>, mime: &str) -> String {
    let candidate = raw.map(str::trim).filter(|s| !s.is_empty());
    let Some(name) = candidate else {
        return default_filename_for_mime(mime).to_owned();
    };
    let clean: String = name
        .chars()
        .filter(|c| !matches!(c, '"' | '\r' | '\n' | '\\' | '\0'))
        .take(128)
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        default_filename_for_mime(mime).to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn build_transcribe_multipart_body(
    form: &TranscriptionForm,
    mime: &str,
    boundary: &str,
) -> Vec<u8> {
    let filename = sanitize_filename_for_multipart(form.filename.as_deref(), mime);
    let mut body = Vec::with_capacity(form.file.len() + 512);

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"");
    body.extend_from_slice(filename.as_bytes());
    body.extend_from_slice(b"\"\r\nContent-Type: ");
    body.extend_from_slice(mime.as_bytes());
    body.extend_from_slice(b"\r\n\r\n");
    body.extend_from_slice(&form.file);
    body.extend_from_slice(b"\r\n");

    if let Some(lang) = form.language.as_deref() {
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n");
        body.extend_from_slice(lang.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    if let Some(prompt) = form.prompt.as_deref() {
        body.extend_from_slice(b"--");
        body.extend_from_slice(boundary.as_bytes());
        body.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n");
        body.extend_from_slice(prompt.as_bytes());
        body.extend_from_slice(b"\r\n");
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");
    body
}

fn build_transcribe_headers(
    access_token: &str,
    account_id: &str,
    boundary: &str,
) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", access_token.trim()))
        .map_err(|_| "invalid access token header value".to_owned())?;
    auth.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, auth);

    let acct = account_id.trim();
    if !acct.is_empty() {
        let acct_hv = HeaderValue::from_str(acct)
            .map_err(|_| "invalid chatgpt-account-id header value".to_owned())?;
        headers.insert("chatgpt-account-id", acct_hv);
    }

    let ct = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(|_| "invalid multipart content-type header".to_owned())?;
    headers.insert(header::CONTENT_TYPE, ct);
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(TRANSCRIBE_USER_AGENT),
    );
    Ok(headers)
}

pub(crate) fn extract_codex_transcribe_text(raw: &[u8]) -> Result<String, (&'static str, String)> {
    let parsed: Value = serde_json::from_slice(raw).map_err(|_| {
        (
            "upstream_error",
            "Codex transcribe upstream returned invalid JSON".to_owned(),
        )
    })?;
    let text = parsed
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if text.is_empty() {
        return Err((
            "transcription_empty",
            "Codex transcribe upstream returned empty transcript text".to_owned(),
        ));
    }
    Ok(text.to_owned())
}

pub(crate) fn should_failover_transcribe_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 408 | 429) || status >= 500
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn record_codex_transcribe_usage(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    req_id: &str,
    req_path: &str,
    requested_model: &str,
    vm_id: &str,
    account_id: &str,
    status: u16,
    attempt_count: i32,
    duration_ms: i64,
    audio_duration_secs: Option<f64>,
    file_bytes: usize,
    session_id: Option<String>,
) {
    let equiv_usd = compute_transcribe_equiv_usd(
        audio_duration_secs,
        file_bytes,
        effective_transcribe_price_usd_per_min(),
        explicit_fixed_transcribe_price_usd(),
    );
    let rate_mult = if api_key.rate_multiplier.is_finite() && api_key.rate_multiplier > 0.0 {
        api_key.rate_multiplier
    } else {
        1.0
    };
    let actual_usd = ((equiv_usd * rate_mult) * 1e6).round() / 1e6;
    let now_ms = current_time_ms();
    let acct_opt = (!account_id.trim().is_empty()).then(|| account_id.trim().to_owned());
    let usage_acct =
        Some(canonical_openai_usage_account_id(vm_id, account_id.trim())).filter(|s| !s.is_empty());

    let row = UsageLogRow {
        id: req_id.to_owned(),
        request_id: req_id.to_owned(),
        created_at: format_utc_rfc3339_ms(now_ms),
        method: Some("POST".into()),
        path: Some(req_path.to_owned()),
        protocol: Some("openai.transcriptions".into()),
        model: Some(requested_model.to_owned()),
        requested_model: Some(requested_model.to_owned()),
        upstream_model: Some("chatgpt-transcribe".into()),
        pricing_model: Some(requested_model.to_owned()),
        stream: Some(0),
        status: Some(status as i32),
        upstream_status: Some(status as i32),
        final_state: Some("completed".into()),
        duration_ms: Some(duration_ms.max(0)),
        attempt_count: Some(attempt_count.max(1)),
        api_key_id: Some(api_key.id.to_string()),
        api_key_kind: Some(api_key_kind_for_log(api_key).to_owned()),
        user_id: api_key.owner_id.as_ref().map(|s| s.to_string()),
        group_id: group_id_for_log(api_key),
        via: Some("codex-transcribe".into()),
        vm_owner_user_id: dp.engine.resolve_vm_owner_user_id(Some(vm_id)),
        vm_id: Some(vm_id.to_owned()),
        account_id: acct_opt.clone(),
        final_account_id: acct_opt,
        usage_account_id: usage_acct,
        rate_multiplier: Some(rate_mult),
        total_cost: Some(equiv_usd),
        actual_cost: Some(actual_usd),
        price_source: Some(vm2_core::routing::CODEX_TRANSCRIBE_PRICE_SOURCE.into()),
        session_id,
        ..UsageLogRow::default()
    };

    if let Some(obs) = dp.observability.as_ref() {
        emit_sideband_observability(obs, &row, now_ms, None);
    }
    dp.log_sink.enqueue_usage(row);
    let _ = dp
        .auth_store
        .record_billing_delta(BillingDelta {
            api_key_id: api_key.id.clone(),
            requests: 1,
            cost_usd: actual_usd,
            now_ms,
            ..BillingDelta::default()
        })
        .await;
}

/// Executes `POST /v1/audio/transcriptions` directly against `chatgpt.com/backend-api/transcribe`
/// using a scheduled Codex slot's OAuth credentials and egress proxy.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_codex_transcription(
    state: &GatewayHttpState,
    dp: &GatewayDataPlane,
    req_id: CompactString,
    req_headers: &HeaderMap,
    req_uri: &Uri,
    form: &TranscriptionForm,
    mime: &str,
    duration: Option<f64>,
    openai_routing_raw: &Value,
) -> Response {
    let Some(cp_rt) = state.control_plane.as_ref() else {
        return transcription_error(
            503,
            "control_plane_unwired",
            "Codex transcription requires in-process control plane for slot credentials",
        );
    };
    let cp = cp_rt.cp_routes();

    if openai_routing_raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return transcription_error(400, "codex_disabled", "Codex routing is disabled");
    }

    let eff_cfg = dp
        .failover
        .config()
        .resolve_with_routing(openai_routing_raw);
    let deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
    let started_at = Instant::now();
    let req_path = req_uri.path().to_owned();

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        req_headers,
        req_uri,
        WireProtocol::OpenAiChat,
        true,
        action_deadline,
        format!("Codex transcription pre-commit deadline ({deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let sched_model = match check_codex_key_scope(&api_key, Some(form.model.as_str()), "whisper-1")
    {
        Ok(m) => m,
        Err(resp) => {
            if let Some(res) = rpm_reservation {
                rollback_rpm_bounded(
                    dp,
                    &state.handover,
                    api_key.id.as_str(),
                    res,
                    action_deadline,
                )
                .await;
            }
            return resp;
        }
    };

    let _conc_permit =
        match acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::OpenAiChat).await {
            Ok(p) => p,
            Err(resp) => {
                if let Some(res) = rpm_reservation {
                    rollback_rpm_bounded(
                        dp,
                        &state.handover,
                        api_key.id.as_str(),
                        res,
                        action_deadline,
                    )
                    .await;
                }
                return resp;
            }
        };

    let boundary = format!("----vm2apiTranscribe{}", uuid::Uuid::new_v4().simple());
    let multipart_body = build_transcribe_multipart_body(form, mime, &boundary);
    let upstream_url = effective_transcribe_upstream_url();
    let (fb_timeout, _idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let mut exclude_nodes = collect_non_codex_vm_exclusions(dp);
    let mut transient_tried: Vec<NodeKey> = Vec::new();
    let mut active_lease: Option<LeaseGuard> = None;
    let mut degraded_tier_exhausted = !prefer_degraded_codex_slots();
    let mut last_err_status: u16 = 502;
    let mut last_err_msg = String::from("No available Codex slot could transcribe the audio");

    for attempt_idx in 1..=max_attempts {
        let rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let rem_ms = rem.as_millis().min(u64::MAX as u128) as u64;
        if rem_ms == 0 {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("transcribe_deadline_exceeded".into()));
            }
            return transcription_error(
                504,
                "worker_timeout",
                "Codex transcription deadline exceeded",
            );
        }

        let degraded_only_exclusions = if !degraded_tier_exhausted {
            degraded_first_exclusions(dp, &exclude_nodes, &transient_tried)
        } else {
            None
        };
        let trying_degraded_only = degraded_only_exclusions.is_some();
        let attempt_exclusions = degraded_only_exclusions.unwrap_or_else(|| exclude_nodes.clone());

        let build_req = |excl: Vec<NodeKey>, no_queue: bool| {
            build_action_acquire_request(
                dp,
                &api_key,
                req_headers,
                ActionAcquireSpec {
                    image_route: None,
                    request_id: req_id.clone(),
                    codex_body: None,
                    attempt_no: attempt_idx as u32,
                    model_family: ModelFamily::Openai,
                    protocol: "openai.transcriptions",
                    model: &sched_model,
                    default_pool: "__virtual_codex__",
                    jev_downgrade_pool_id: None,
                    exclude_nodes: excl,
                    transient_tried_nodes: transient_tried.clone(),
                    force_no_queue: no_queue,
                    session_id_override: header_trimmed(req_headers, "session-id")
                        .or_else(|| header_trimmed(req_headers, "x-session-id"))
                        .map(CompactString::from),
                    max_wait_ms: Some(rem_ms),
                },
            )
        };

        let acq_req = match build_req(attempt_exclusions, attempt_idx > 1 || trying_degraded_only) {
            Ok(req) => req,
            Err(err) => return err.into_response(),
        };

        let acquired = if let Some(prev_guard) = active_lease.take() {
            let fail = FailureReport {
                http_status: last_err_status,
                error_class: ErrorClass::Transport,
                ..FailureReport::default()
            };
            match prev_guard
                .switch_to_before(fail, acq_req, action_deadline)
                .await
            {
                Ok((next, next_guard)) => {
                    active_lease = Some(next_guard);
                    next
                }
                Err(_sched_err) if trying_degraded_only => {
                    degraded_tier_exhausted = true;
                    let fallback_req = match build_req(exclude_nodes.clone(), attempt_idx > 1) {
                        Ok(req) => req,
                        Err(err) => return err.into_response(),
                    };
                    match dp
                        .engine
                        .acquire_with_deadline(fallback_req, Some(action_deadline))
                        .await
                    {
                        Ok(acq) => {
                            active_lease = Some(LeaseGuard::with_node(
                                Arc::clone(&dp.engine),
                                acq.lease_id.clone(),
                                acq.selected_node.node_key.clone(),
                            ));
                            acq
                        }
                        Err(e) => return schedule_error_to_response(e),
                    }
                }
                Err(sched_err) => return schedule_error_to_response(sched_err),
            }
        } else {
            match dp
                .engine
                .acquire_with_deadline(acq_req, Some(action_deadline))
                .await
            {
                Ok(acq) => {
                    active_lease = Some(LeaseGuard::with_node(
                        Arc::clone(&dp.engine),
                        acq.lease_id.clone(),
                        acq.selected_node.node_key.clone(),
                    ));
                    acq
                }
                Err(_sched_err) if trying_degraded_only => {
                    degraded_tier_exhausted = true;
                    let fallback_req = match build_req(exclude_nodes.clone(), attempt_idx > 1) {
                        Ok(req) => req,
                        Err(err) => return err.into_response(),
                    };
                    match dp
                        .engine
                        .acquire_with_deadline(fallback_req, Some(action_deadline))
                        .await
                    {
                        Ok(acq) => {
                            active_lease = Some(LeaseGuard::with_node(
                                Arc::clone(&dp.engine),
                                acq.lease_id.clone(),
                                acq.selected_node.node_key.clone(),
                            ));
                            acq
                        }
                        Err(e) => return schedule_error_to_response(e),
                    }
                }
                Err(sched_err) => return schedule_error_to_response(sched_err),
            }
        };

        let node = &acquired.selected_node;
        let vm_id = node.node_id.as_str();
        let node_key = node.node_key.clone();

        let mut slot = match load_codex_slot_for_gateway(cp, vm_id) {
            Ok(s) => s,
            Err((status, code, msg)) => {
                tracing::debug!(
                    req_id = %req_id,
                    vm_id,
                    code = %code,
                    "skipping Codex slot without OAuth credentials for transcribe"
                );
                last_err_status = status;
                last_err_msg = msg;
                exclude_nodes.push(node_key);
                continue;
            }
        };

        if slot.proxy_url.is_none() && !slot.direct {
            last_err_status = 502;
            last_err_msg = format!("Codex slot {vm_id} has no configured egress proxy");
            exclude_nodes.push(node_key);
            continue;
        }

        let req_timeout = fb_timeout
            .min(rem)
            .min(Duration::from_secs(TRANSCRIBE_UPSTREAM_TIMEOUT_SECS));
        let client = match cp.build_http_client(slot.proxy_url.as_deref(), req_timeout) {
            Ok(c) => c,
            Err(e) => {
                last_err_status = 502;
                last_err_msg = format!("Failed to build egress client for slot {vm_id}: {e}");
                exclude_nodes.push(node_key);
                continue;
            }
        };

        let mut refreshed = false;
        let send_result = loop {
            let hdrs = match build_transcribe_headers(&slot.access, &slot.account_id, &boundary) {
                Ok(h) => h,
                Err(e) => break Err((502u16, e)),
            };
            let resp = match client
                .post(&upstream_url)
                .headers(hdrs)
                .body(multipart_body.clone())
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let st = if e.is_timeout() { 504 } else { 502 };
                    break Err((
                        st,
                        format!("Codex transcribe upstream transport error: {e}"),
                    ));
                }
            };
            let status = resp.status().as_u16();
            if status == 401 && !refreshed && !slot.refresh.is_empty() {
                refreshed = true;
                match refresh_codex_slot_tokens(
                    cp,
                    vm_id,
                    &slot.vm,
                    &slot.access,
                    &slot.refresh,
                    slot.proxy_url.as_deref(),
                    Some(TRANSCRIBE_USER_AGENT),
                )
                .await
                {
                    Ok(outcome) => {
                        slot.apply_refresh(outcome);
                        continue;
                    }
                    Err((code, _)) => {
                        break Err((502, format!("Codex OAuth refresh failed ({code})")));
                    }
                }
            }
            let raw = match resp.bytes().await {
                Ok(b) if b.len() <= MAX_TRANSCRIBE_UPSTREAM_RESPONSE_BYTES => b.to_vec(),
                Ok(_) => {
                    break Err((
                        502,
                        "Codex transcribe upstream response exceeded size limit".into(),
                    ));
                }
                Err(e) => {
                    break Err((
                        502,
                        format!("Failed reading Codex transcribe upstream body: {e}"),
                    ));
                }
            };
            break Ok((status, raw));
        };

        match send_result {
            Ok((status, raw)) if (200..300).contains(&status) => {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_ok(
                        Some(started_at.elapsed().as_millis().min(u64::MAX as u128) as u64),
                        None,
                        None,
                    );
                }
                let text = match extract_codex_transcribe_text(&raw) {
                    Ok(t) => t,
                    Err((code, msg)) => return transcription_error(502, code, msg),
                };
                let sess_id = header_trimmed(req_headers, "session-id")
                    .or_else(|| header_trimmed(req_headers, "x-session-id"))
                    .map(str::to_owned);
                record_codex_transcribe_usage(
                    dp,
                    &api_key,
                    req_id.as_str(),
                    req_path.as_str(),
                    &form.model,
                    vm_id,
                    &slot.account_id,
                    status,
                    attempt_idx as i32,
                    started_at.elapsed().as_millis() as i64,
                    duration,
                    form.file.len(),
                    sess_id,
                )
                .await;
                let (content_type, out) = render_transcription(form, &text, None, duration);
                let mut builder = Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, content_type);
                if let Ok(len) = HeaderValue::from_str(&out.len().to_string()) {
                    builder = builder.header(header::CONTENT_LENGTH, len);
                }
                return builder.body(Body::from(out)).unwrap_or_else(|_| {
                    transcription_error(
                        500,
                        "internal_error",
                        "Failed to build transcription response",
                    )
                });
            }
            Ok((status, raw)) if !should_failover_transcribe_status(status) => {
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_ok(None, None, None);
                }
                let msg = serde_json::from_slice::<Value>(&raw)
                    .ok()
                    .and_then(|v| {
                        v.get("detail")
                            .and_then(Value::as_str)
                            .or_else(|| v.pointer("/error/message").and_then(Value::as_str))
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| {
                        let snippet: String =
                            String::from_utf8_lossy(&raw).chars().take(240).collect();
                        if snippet.trim().is_empty() {
                            format!("Codex transcribe upstream rejected audio (HTTP {status})")
                        } else {
                            snippet
                        }
                    });
                return transcription_error(status, "invalid_request_error", msg);
            }
            Ok((status, _raw)) => {
                last_err_status = if status == 401 { 502 } else { status };
                last_err_msg =
                    format!("Codex transcribe upstream returned HTTP {status} on slot {vm_id}");
                if status == 429 || status >= 500 {
                    transient_tried.push(node_key);
                } else {
                    exclude_nodes.push(node_key);
                }
            }
            Err((status, msg)) => {
                last_err_status = status;
                last_err_msg = msg;
                transient_tried.push(node_key);
            }
        }
    }

    if let Some(guard) = active_lease.take() {
        guard.release_failure(
            ReleaseOutcome::Error,
            FailureReport {
                http_status: last_err_status,
                error_class: ErrorClass::Transport,
                ..FailureReport::default()
            },
            None,
        );
    }
    transcription_error(last_err_status, "upstream_error", last_err_msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cp_routes::inference_extra::TranscriptionFormat;

    #[test]
    fn openai_transcription_alias_matching() {
        assert!(is_openai_transcription_alias("whisper-1"));
        assert!(is_openai_transcription_alias(" WHISPER-1 "));
        assert!(is_openai_transcription_alias("gpt-4o-transcribe"));
        assert!(is_openai_transcription_alias("gpt-4o-mini-transcribe"));
        assert!(is_openai_transcription_alias("gpt-transcribe"));
        assert!(!is_openai_transcription_alias("gemini-3.8-flash"));
        assert!(!is_openai_transcription_alias("gpt-5.4"));
    }

    #[test]
    fn transcribe_duration_cost_math() {
        // Under 10s floors to 10s ($0.006/min => $0.001).
        assert_eq!(
            compute_transcribe_equiv_usd(Some(3.2), 1024, 0.006, None),
            0.001
        );
        // 60s => $0.006.
        assert_eq!(
            compute_transcribe_equiv_usd(Some(60.0), 1024, 0.006, None),
            0.006
        );
        // 61.1s ceils to 62s => $0.0062.
        assert_eq!(
            compute_transcribe_equiv_usd(Some(61.1), 1024, 0.006, None),
            0.0062
        );
        // Unknown duration falls back to bytes / 16KB/s with 10s floor.
        assert_eq!(
            compute_transcribe_equiv_usd(None, 320_000, 0.006, None),
            0.002
        );
        // Explicit fixed override still respected when configured.
        assert_eq!(
            compute_transcribe_equiv_usd(Some(120.0), 1024, 0.006, Some(0.01)),
            0.01
        );
    }

    #[test]
    fn filename_sanitization_strips_header_injection() {
        assert_eq!(
            sanitize_filename_for_multipart(Some("bad\"\r\nname.wav"), "audio/wav"),
            "badname.wav"
        );
        assert_eq!(
            sanitize_filename_for_multipart(None, "audio/webm"),
            "audio.webm"
        );
        assert_eq!(
            sanitize_filename_for_multipart(Some("   "), "audio/mp3"),
            "audio.mp3"
        );
    }

    #[test]
    fn multipart_body_includes_file_and_optional_fields() {
        let form = TranscriptionForm {
            file: b"RIFF1234WAVE".to_vec(),
            filename: Some("clip.wav".to_owned()),
            model: "whisper-1".to_owned(),
            language: Some("en".to_owned()),
            prompt: Some("742".to_owned()),
            format: TranscriptionFormat::Json,
            temperature: None,
        };
        let body = build_transcribe_multipart_body(&form, "audio/wav", "BOUND");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("--BOUND\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.wav\"\r\nContent-Type: audio/wav\r\n\r\nRIFF1234WAVE\r\n"));
        assert!(text.contains(
            "--BOUND\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n"
        ));
        assert!(
            text.contains(
                "--BOUND\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n742\r\n"
            )
        );
        assert!(text.ends_with("--BOUND--\r\n"));
    }

    #[test]
    fn extract_text_handles_valid_and_empty_responses() {
        assert_eq!(
            extract_codex_transcribe_text(br#"{"text":" Seven, four, two. "}"#).unwrap(),
            "Seven, four, two."
        );
        assert_eq!(
            extract_codex_transcribe_text(br#"{"text":"   "}"#)
                .unwrap_err()
                .0,
            "transcription_empty"
        );
        assert_eq!(
            extract_codex_transcribe_text(b"not-json").unwrap_err().0,
            "upstream_error"
        );
    }

    #[test]
    fn failover_status_classification() {
        assert!(!should_failover_transcribe_status(400));
        assert!(!should_failover_transcribe_status(413));
        assert!(!should_failover_transcribe_status(415));
        assert!(!should_failover_transcribe_status(422));
        assert!(should_failover_transcribe_status(401));
        assert!(should_failover_transcribe_status(403));
        assert!(should_failover_transcribe_status(429));
        assert!(should_failover_transcribe_status(502));
        assert!(should_failover_transcribe_status(503));
    }
}
