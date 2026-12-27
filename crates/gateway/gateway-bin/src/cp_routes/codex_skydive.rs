//! Native OpenAI Skydive WebRTC signaling proxy (`POST /realtime/sd`, `/v1/realtime/sd`,
//! `/v1/skydive/sessions`, `/skydive/sessions`).
//!
//! Proxies the SDP offer/answer exchange to `https://chatgpt.com/realtime/sd` using a scheduled
//! Codex slot's OAuth bearer token + `chatgpt-account-id` over that slot's configured egress
//! proxy. Media (H.264 screen stream, Opus audio, SCTP DataChannel `computer.commands`) runs
//! natively between the user's desktop client and OpenAI's WebRTC edge.

use super::inference_extra::{
    check_codex_key_scope, collect_non_codex_vm_exclusions, header_trimmed,
    read_bounded_decompressed_body,
};
use super::vm_codex::{load_codex_slot_for_gateway, refresh_codex_slot_tokens};
use crate::handover::InflightGuard;
use crate::p2_routes::{
    ActionAcquireSpec, action_timeouts_for_codex, build_action_acquire_request,
    schedule_error_to_response,
};
use crate::proxy::{
    GatewayDataPlane, GatewayHttpState, acquire_key_and_user_conc_or_429,
    authenticate_and_gate_quota_bounded, localized_error_response, resolve_request_id,
    rollback_rpm_bounded, stamp_dataplane_response,
};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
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
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_SKYDIVE_UPSTREAM_URL: &str = "https://chatgpt.com/realtime/sd";
const SKYDIVE_DEFAULT_MODEL: &str = "gpt-realtime";
/// Plan A supplier settlement rate: $3.00 official-equivalent USD/min on `vm2api` Codex slots,
/// which accrues `3.00 * ¥0.12/$1 = ¥0.36/min` (~$0.05/min) to the supplier in `afo-claudify`.
const DEFAULT_SKYDIVE_SUPPLIER_USD_PER_MIN: f64 = 3.0;
/// Pure audio Realtime Calls (`protocol = "openai.realtime"`) supplier settlement rate:
/// $1.00 official-equivalent USD/min on `vm2api` Codex slots, which accrues
/// `1.00 * ¥0.12/$1 = ¥0.12/min` (~$0.0179/min) to the supplier in `afo-claudify`.
const DEFAULT_REALTIME_SUPPLIER_USD_PER_MIN: f64 = 1.0;
const DEFAULT_SKYDIVE_INITIAL_BILLED_SEC: u64 = 180;
const MIN_SKYDIVE_BILLED_SEC: u64 = 1;
const MAX_SKYDIVE_BILLED_SEC: u64 = 1800;
/// Deliberately omit `oai-client-version`: OpenAI rejects stale client version headers on
/// `/realtime/sd` while accepting requests that omit the header.
const SKYDIVE_USER_AGENT: &str = "Freefall/0.5.0 (macos) SkydiveEvents/1";
const MAX_SKYDIVE_BODY_BYTES: usize = 512 * 1024;
const MAX_SKYDIVE_RESPONSE_BYTES: usize = 512 * 1024;

pub(crate) fn is_codex_skydive_path(path: &str) -> bool {
    matches!(
        path,
        "/realtime/sd"
            | "/v1/realtime/sd"
            | "/v1/skydive/sessions"
            | "/skydive/sessions"
            | "/v1/skydive/usage"
            | "/skydive/usage"
    )
}

fn is_codex_skydive_usage_path(path: &str) -> bool {
    matches!(path, "/v1/skydive/usage" | "/skydive/usage")
}

fn effective_skydive_supplier_usd_per_min() -> f64 {
    std::env::var("KIN_SKYDIVE_SUPPLIER_USD_PER_MIN")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100.0)
        .unwrap_or(DEFAULT_SKYDIVE_SUPPLIER_USD_PER_MIN)
}

fn effective_realtime_supplier_usd_per_min() -> f64 {
    std::env::var("KIN_REALTIME_SUPPLIER_USD_PER_MIN")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 100.0)
        .unwrap_or(DEFAULT_REALTIME_SUPPLIER_USD_PER_MIN)
}

pub(crate) fn supplier_usd_per_min_for_protocol(protocol: &str) -> f64 {
    match protocol.trim() {
        "openai.realtime" => effective_realtime_supplier_usd_per_min(),
        _ => effective_skydive_supplier_usd_per_min(),
    }
}

fn effective_skydive_initial_billed_sec() -> u64 {
    std::env::var("KIN_SKYDIVE_INITIAL_BILLED_SEC")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.clamp(MIN_SKYDIVE_BILLED_SEC, MAX_SKYDIVE_BILLED_SEC))
        .unwrap_or(DEFAULT_SKYDIVE_INITIAL_BILLED_SEC)
}

pub(crate) fn resolve_skydive_billed_seconds(headers: &HeaderMap, default_sec: u64) -> u64 {
    header_trimmed(headers, "x-heyroute-skydive-billed-sec")
        .and_then(|s| s.parse::<u64>().ok())
        .map(|v| v.clamp(MIN_SKYDIVE_BILLED_SEC, MAX_SKYDIVE_BILLED_SEC))
        .unwrap_or_else(|| default_sec.clamp(MIN_SKYDIVE_BILLED_SEC, MAX_SKYDIVE_BILLED_SEC))
}

pub(crate) fn encode_skydive_egress_proxy_header(proxy_url: Option<&str>) -> Option<String> {
    let trimmed = proxy_url.map(str::trim).filter(|s| !s.is_empty())?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(trimmed.as_bytes()))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

const SKYDIVE_USAGE_IDEM_TTL: Duration = Duration::from_secs(24 * 3600);
const SKYDIVE_USAGE_IDEM_MAX_ENTRIES: usize = 16_384;
const MAX_IDEMPOTENCY_KEY_LEN: usize = 128;

fn usage_idempotency_store() -> &'static Mutex<HashMap<String, Instant>> {
    static STORE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn claim_local_usage_idempotency(composite_key: &str, ttl: Duration) -> bool {
    let now = Instant::now();
    let mut map = usage_idempotency_store()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(exp) = map.get(composite_key) {
        if *exp > now {
            return false;
        }
    }
    if map.len() >= SKYDIVE_USAGE_IDEM_MAX_ENTRIES {
        map.retain(|_, v| *v > now);
        if map.len() >= SKYDIVE_USAGE_IDEM_MAX_ENTRIES {
            if let Some(oldest) = map.iter().min_by_key(|(_, v)| **v).map(|(k, _)| k.clone()) {
                map.remove(&oldest);
            }
        }
    }
    map.insert(composite_key.to_owned(), now + ttl);
    true
}

fn deterministic_usage_log_id(composite_key: &str) -> String {
    let digest = Sha256::digest(composite_key.as_bytes());
    let mut hex = String::with_capacity(48);
    for b in digest.iter().take(24) {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    format!("sdu_{hex}")
}

pub(crate) fn allow_skydive_egress_proxy_export(
    headers: &HeaderMap,
    expected_secret: Option<&str>,
) -> bool {
    if header_trimmed(headers, "x-heyroute-skydive-want-proxy") != Some("1") {
        return false;
    }
    let Some(secret) = expected_secret.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let provided = header_trimmed(headers, "x-heyroute-skydive-proxy-secret").unwrap_or("");
    constant_time_eq(provided.as_bytes(), secret.as_bytes())
}

pub(crate) fn scrub_skydive_response_body(raw: &[u8]) -> Vec<u8> {
    let Ok(mut val) = serde_json::from_slice::<Value>(raw) else {
        return raw.to_vec();
    };
    let mut changed = false;
    if let Some(sess) = val.get_mut("session").and_then(Value::as_object_mut) {
        for key in [
            "account_id",
            "chatgpt_account_id",
            "user_id",
            "email",
            "organization_id",
            "workspace_id",
            "plan_type",
        ] {
            if sess.remove(key).is_some() {
                changed = true;
            }
        }
    }
    if !changed {
        return raw.to_vec();
    }
    serde_json::to_vec(&val).unwrap_or_else(|_| raw.to_vec())
}

pub(crate) fn compute_skydive_supplier_usd(billed_seconds: u64, usd_per_min: f64) -> f64 {
    if billed_seconds == 0 || !usd_per_min.is_finite() || usd_per_min <= 0.0 {
        return 0.0;
    }
    ((billed_seconds as f64 / 60.0) * usd_per_min * 1e6).round() / 1e6
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

#[allow(clippy::too_many_arguments)]
async fn record_skydive_supplier_usage(
    dp: &GatewayDataPlane,
    api_key: &ApiKeyAuthRecord,
    req_id: &str,
    req_path: &str,
    protocol: &str,
    via: &str,
    model: &str,
    vm_id: &str,
    account_id: &str,
    status: u16,
    attempt_count: i32,
    duration_ms: i64,
    billed_seconds: u64,
    session_id: Option<String>,
) -> f64 {
    let usd_per_min = supplier_usd_per_min_for_protocol(protocol);
    let equiv_usd = compute_skydive_supplier_usd(billed_seconds, usd_per_min);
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
        protocol: Some(protocol.to_owned()),
        model: Some(model.to_owned()),
        requested_model: Some(model.to_owned()),
        upstream_model: Some(model.to_owned()),
        pricing_model: Some(model.to_owned()),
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
        via: Some(via.to_owned()),
        vm_owner_user_id: dp.engine.resolve_vm_owner_user_id(Some(vm_id)),
        vm_id: Some(vm_id.to_owned()),
        account_id: acct_opt.clone(),
        final_account_id: acct_opt,
        usage_account_id: usage_acct,
        rate_multiplier: Some(rate_mult),
        total_cost: Some(equiv_usd),
        actual_cost: Some(actual_usd),
        price_source: Some(vm2_core::routing::SKYDIVE_PRICE_SOURCE.into()),
        session_id,
        ..UsageLogRow::default()
    };

    if let Some(obs) = dp.observability.as_ref() {
        emit_sideband_observability(obs, &row, now_ms, None);
    }
    dp.log_sink.enqueue_usage(row);
    if actual_usd > 0.0 {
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
    equiv_usd
}

fn effective_skydive_upstream_url() -> String {
    std::env::var("KIN_SKYDIVE_UPSTREAM_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_SKYDIVE_UPSTREAM_URL.to_owned())
}

/// Prefer `openai-degraded` Codex Pro slots first so Skydive consumes sunk-cost degraded Pro
/// weekly quota before touching healthy `astra` coding slots (disable with `KIN_SKYDIVE_PREFER_DEGRADED=0`).
fn prefer_degraded_codex_slots() -> bool {
    !matches!(
        std::env::var("KIN_SKYDIVE_PREFER_DEGRADED")
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0" | "false" | "FALSE" | "no" | "NO")
    )
}

/// If at least one available `CodexVm` slot currently carries `RestrictReason::OpenaiDegraded` and
/// has not yet been excluded/tried, returns an exclusion list that temporarily hides non-degraded
/// `CodexVm` slots so the scheduler drains degraded Pro slots first.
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

fn build_skydive_headers(
    access_token: &str,
    account_id: &str,
    skydive_preview: Option<&str>,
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
    if let Some(prev) = skydive_preview.map(str::trim).filter(|s| !s.is_empty())
        && let Ok(hv) = HeaderValue::from_str(prev)
    {
        headers.insert("x-skydive-preview", hv);
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        header::USER_AGENT,
        HeaderValue::from_static(SKYDIVE_USER_AGENT),
    );
    Ok(headers)
}

/// Validate and normalize the incoming Skydive JSON signaling payload.
///
/// Requires a JSON object with a non-empty `transport.sdp` string and a `session` object.
/// Defaults `session.type` to `"skydive"` if omitted and rejects non-`"skydive"` session types.
pub(crate) fn validate_and_normalize_skydive_body(raw: &[u8]) -> Result<Value, &'static str> {
    let mut payload: Value =
        serde_json::from_slice(raw).map_err(|_| "Skydive signaling body must be valid JSON")?;
    let Some(root) = payload.as_object_mut() else {
        return Err("Skydive signaling body must be a JSON object");
    };

    let sdp = root
        .get("transport")
        .and_then(Value::as_object)
        .and_then(|t| t.get("sdp"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if sdp.is_empty() {
        return Err("Skydive signaling body requires a non-empty transport.sdp");
    }

    let Some(session) = root.get_mut("session").and_then(Value::as_object_mut) else {
        return Err("Skydive signaling body requires a session object");
    };
    match session.get("type").and_then(Value::as_str) {
        None => {
            session.insert("type".to_owned(), json!("skydive"));
        }
        Some("skydive") => {}
        Some(_) => {
            return Err("Skydive session.type must be 'skydive'");
        }
    }

    // Enforce Default speed tier only: strip fast/priority speed overrides and clamp above-default
    // extreme effort overrides (`twoXHigh`/`threeXHigh`/`3xhigh`/`max`) while preserving OpenAI's
    // native Default Skydive intelligence (`xhigh`).
    for speed_key in ["speed", "model_speed", "modelSpeed", "service_tier"] {
        session.remove(speed_key);
    }
    if let Some(eff) = session
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        && matches!(eff.as_str(), "twoxhigh" | "threexhigh" | "3xhigh" | "max")
    {
        session.remove("reasoning_effort");
    }
    if let Some(comp) = session.get_mut("computer").and_then(Value::as_object_mut) {
        for speed_key in ["speed", "model_speed", "modelSpeed", "service_tier"] {
            comp.remove(speed_key);
        }
        if let Some(eff) = comp
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            && matches!(eff.as_str(), "twoxhigh" | "threexhigh" | "3xhigh" | "max")
        {
            comp.remove("reasoning_effort");
        }
    }

    Ok(payload)
}

fn should_failover_skydive_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 429) || status >= 500
}

/// Returns `true` when the slot's cached plan metadata explicitly identifies a non-Skydive tier
/// (`free` or `plus`), avoiding wasted signaling roundtrips on ineligible accounts while still
/// allowing `pro` / `business` / `team` / `enterprise` or unknown-plan slots to be tried.
pub(crate) fn slot_known_ineligible_for_skydive(vm: &Value) -> bool {
    let plan = vm
        .pointer("/codex/plan_type")
        .or_else(|| vm.pointer("/codex/plan"))
        .or_else(|| vm.get("plan_type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    matches!(plan.to_ascii_lowercase().as_str(), "free" | "plus")
}

pub async fn handle_codex_skydive(
    state: &GatewayHttpState,
    req: Request,
    inflight: InflightGuard,
) -> Response {
    let req_id = resolve_request_id(req.headers());
    let resp = Box::pin(handle_codex_skydive_inner(
        state,
        req_id.clone(),
        req,
        inflight,
    ))
    .await;
    stamp_dataplane_response(resp, Some(WireProtocol::OpenAiResponses), req_id.as_str()).await
}

async fn handle_codex_skydive_inner(
    state: &GatewayHttpState,
    req_id: CompactString,
    req: Request,
    _inflight: InflightGuard,
) -> Response {
    let Some(dp) = state.dataplane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "dataplane_unwired",
            "Rust unified dataplane is not initialized",
        );
    };
    let Some(cp_rt) = state.control_plane.as_ref() else {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            503,
            "control_plane_unwired",
            "Skydive signaling requires in-process control plane for slot credentials",
        );
    };
    let cp = cp_rt.cp_routes();

    let routing = dp
        .fleet_store
        .routing_for_vendor(dp.fleet_store.routing(), "openai");
    if routing
        .raw
        .get("codex")
        .and_then(|c| c.get("enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "codex_disabled",
            "Codex routing is disabled",
        );
    }

    let eff_cfg = dp.failover.config().resolve_with_routing(&routing.raw);
    let deadline_ms = eff_cfg.total_retry_deadline_ms.max(1);
    let action_deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
    let started_at = Instant::now();
    let req_path = req.uri().path().to_owned();
    let is_usage_report = is_codex_skydive_usage_path(req_path.as_str());

    let (api_key, rpm_reservation) = match authenticate_and_gate_quota_bounded(
        dp,
        &state.handover,
        state.rate_limiter.as_ref(),
        req.headers(),
        req.uri(),
        WireProtocol::OpenAiResponses,
        true,
        action_deadline,
        format!("Codex skydive pre-commit deadline ({deadline_ms}ms) exceeded"),
        None,
    )
    .await
    {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let base_sched_model = match check_codex_key_scope(&api_key, None, SKYDIVE_DEFAULT_MODEL) {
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
        match acquire_key_and_user_conc_or_429(dp, &api_key, WireProtocol::OpenAiResponses).await {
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

    let body_limit = state.max_body_bytes.clamp(1, MAX_SKYDIVE_BODY_BYTES);
    let (parts, plain_bytes) =
        match read_bounded_decompressed_body(req, body_limit, action_deadline, deadline_ms).await {
            Ok(v) => v,
            Err(resp) => return resp,
        };

    let ct = header_trimmed(&parts.headers, "content-type").unwrap_or("application/json");
    if !ct.to_ascii_lowercase().starts_with("application/json") {
        return localized_error_response(
            WireProtocol::OpenAiResponses,
            400,
            "invalid_request_error",
            format!("Unsupported Content-Type '{ct}' for Skydive; expected application/json"),
        );
    }

    if is_usage_report {
        let report_val: Value = match serde_json::from_slice(&plain_bytes) {
            Ok(v) => v,
            Err(_) => {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_request_error",
                    "Skydive usage body must be valid JSON",
                );
            }
        };
        let slot_id = report_val
            .get("slot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let billed_sec = report_val
            .get("billed_seconds")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if slot_id.is_empty()
            || !(MIN_SKYDIVE_BILLED_SEC..=MAX_SKYDIVE_BILLED_SEC).contains(&billed_sec)
        {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                400,
                "invalid_request_error",
                "Skydive usage requires non-empty slot_id and billed_seconds in 1..=1800",
            );
        }
        if !api_key.allowed_vms.is_empty()
            && !api_key.allowed_vms.iter().any(|v| v.as_str() == slot_id)
        {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                403,
                "slot_not_allowed",
                "API key is not authorized for this slot_id",
            );
        }
        let slot = match load_codex_slot_for_gateway(cp, slot_id) {
            Ok(s) => s,
            Err((status, _code, msg)) => {
                let err_code: &'static str = match status {
                    404 => "slot_not_found",
                    400 => "invalid_request_error",
                    _ => "slot_unavailable",
                };
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    status,
                    err_code,
                    msg,
                );
            }
        };
        let raw_proto = report_val
            .get("protocol")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (usage_protocol, usage_via) = match raw_proto {
            None | Some("openai.skydive") => ("openai.skydive", "codex-skydive"),
            Some("openai.realtime") => ("openai.realtime", "codex-live"),
            Some(other) => {
                return localized_error_response(
                    WireProtocol::OpenAiResponses,
                    400,
                    "invalid_request_error",
                    format!("Unsupported protocol '{other}' for usage report"),
                );
            }
        };
        let report_model = report_val
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| base_sched_model.clone());
        let idem_key = report_val
            .get("idempotency_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| header_trimmed(&parts.headers, "idempotency-key"))
            .or_else(|| header_trimmed(&parts.headers, "x-heyroute-idempotency-key"));
        if let Some(k) = idem_key
            && k.len() > MAX_IDEMPOTENCY_KEY_LEN
        {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                400,
                "invalid_request_error",
                "idempotency_key exceeds maximum length of 128 bytes",
            );
        }
        let mut usage_log_id = req_id.to_string();
        if let Some(k) = idem_key {
            let composite = format!("{}:{k}", api_key.id);
            let claimed = match dp
                .failover
                .codex_realtime_registry()
                .claim_usage_idempotency(&composite, SKYDIVE_USAGE_IDEM_TTL)
                .await
            {
                Some(first) => first,
                None => claim_local_usage_idempotency(&composite, SKYDIVE_USAGE_IDEM_TTL),
            };
            if !claimed {
                let out = json!({
                    "ok": true,
                    "deduplicated": true,
                    "slot_id": slot_id,
                    "billed_seconds": billed_sec,
                    "recorded_usd": 0.0,
                });
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(out.to_string()))
                    .unwrap_or_else(|_| {
                        localized_error_response(
                            WireProtocol::OpenAiResponses,
                            500,
                            "internal_error",
                            "Failed to build Skydive usage response",
                        )
                    });
            }
            usage_log_id = deterministic_usage_log_id(&composite);
        }
        let sess_id = report_val
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let recorded_usd = record_skydive_supplier_usage(
            dp,
            &api_key,
            usage_log_id.as_str(),
            req_path.as_str(),
            usage_protocol,
            usage_via,
            &report_model,
            slot_id,
            &slot.account_id,
            200,
            1,
            started_at.elapsed().as_millis() as i64,
            billed_sec,
            sess_id,
        )
        .await;
        let out = json!({
            "ok": true,
            "slot_id": slot_id,
            "billed_seconds": billed_sec,
            "recorded_usd": recorded_usd,
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(out.to_string()))
            .unwrap_or_else(|_| {
                localized_error_response(
                    WireProtocol::OpenAiResponses,
                    500,
                    "internal_error",
                    "Failed to build Skydive usage response",
                )
            });
    }

    let payload = match validate_and_normalize_skydive_body(&plain_bytes) {
        Ok(v) => v,
        Err(msg) => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                400,
                "invalid_request_error",
                msg,
            );
        }
    };

    let explicit_model = payload
        .pointer("/session/model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let sched_model = if let Some(ref m) = explicit_model {
        match check_codex_key_scope(&api_key, Some(m.as_str()), SKYDIVE_DEFAULT_MODEL) {
            Ok(v) => v,
            Err(resp) => return resp,
        }
    } else {
        base_sched_model
    };

    let body_bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => {
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                500,
                "internal_error",
                "Failed to serialize Skydive signaling payload",
            );
        }
    };

    let upstream_url = effective_skydive_upstream_url();
    let (fb_timeout, _idle_timeout, max_attempts) = action_timeouts_for_codex(dp);
    let mut exclude_nodes = collect_non_codex_vm_exclusions(dp);
    let mut transient_tried: Vec<NodeKey> = Vec::new();
    let mut active_lease: Option<LeaseGuard> = None;
    let mut degraded_tier_exhausted = !prefer_degraded_codex_slots();
    let mut last_err_status: u16 = 502;
    let mut last_err_msg = String::from("No available Codex slot could establish Skydive session");

    for attempt_idx in 1..=max_attempts {
        let rem = action_deadline.saturating_duration_since(tokio::time::Instant::now());
        let rem_ms = rem.as_millis().min(u64::MAX as u128) as u64;
        if rem_ms == 0 {
            if let Some(guard) = active_lease.take() {
                let _ = guard.release_aborted(Some("skydive_deadline_exceeded".into()));
            }
            return localized_error_response(
                WireProtocol::OpenAiResponses,
                504,
                "worker_timeout",
                "Codex Skydive signaling deadline exceeded",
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
                &parts.headers,
                ActionAcquireSpec {
                    image_route: None,
                    request_id: req_id.clone(),
                    codex_body: None,
                    attempt_no: attempt_idx as u32,
                    model_family: ModelFamily::Openai,
                    protocol: "openai.skydive",
                    model: &sched_model,
                    default_pool: "__virtual_codex__",
                    jev_downgrade_pool_id: None,
                    exclude_nodes: excl,
                    transient_tried_nodes: transient_tried.clone(),
                    force_no_queue: no_queue,
                    session_id_override: header_trimmed(&parts.headers, "session-id")
                        .or_else(|| header_trimmed(&parts.headers, "x-session-id"))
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
                    "skipping Codex slot without OAuth credentials for Skydive"
                );
                last_err_status = status;
                last_err_msg = msg;
                exclude_nodes.push(node_key);
                continue;
            }
        };

        if slot_known_ineligible_for_skydive(&slot.vm) {
            last_err_status = 403;
            last_err_msg = format!("Codex slot {vm_id} plan does not include Skydive entitlement");
            exclude_nodes.push(node_key);
            continue;
        }

        if slot.proxy_url.is_none() && !slot.direct {
            last_err_status = 502;
            last_err_msg = format!("Codex slot {vm_id} has no configured egress proxy");
            exclude_nodes.push(node_key);
            continue;
        }

        let req_timeout = fb_timeout.min(rem).min(Duration::from_secs(25));
        let client = match cp.build_http_client(slot.proxy_url.as_deref(), req_timeout) {
            Ok(c) => c,
            Err(e) => {
                last_err_status = 502;
                last_err_msg = format!("Failed to build egress client for slot {vm_id}: {e}");
                exclude_nodes.push(node_key);
                continue;
            }
        };

        let skydive_preview = header_trimmed(&parts.headers, "x-skydive-preview");
        let mut refreshed = false;
        let send_result = loop {
            let hdrs = match build_skydive_headers(&slot.access, &slot.account_id, skydive_preview)
            {
                Ok(h) => h,
                Err(e) => break Err((502u16, e)),
            };
            let resp = match client
                .post(&upstream_url)
                .headers(hdrs)
                .body(body_bytes.clone())
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    let st = if e.is_timeout() { 504 } else { 502 };
                    break Err((st, format!("Skydive upstream transport error: {e}")));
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
                    Some(SKYDIVE_USER_AGENT),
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
                Ok(b) if b.len() <= MAX_SKYDIVE_RESPONSE_BYTES => b.to_vec(),
                Ok(_) => break Err((502, "Skydive upstream response exceeded size limit".into())),
                Err(e) => break Err((502, format!("Failed reading Skydive upstream body: {e}"))),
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
                let billed_sec = resolve_skydive_billed_seconds(
                    &parts.headers,
                    effective_skydive_initial_billed_sec(),
                );
                let sess_id = serde_json::from_slice::<Value>(&raw)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/session/id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        header_trimmed(&parts.headers, "session-id")
                            .or_else(|| header_trimmed(&parts.headers, "x-session-id"))
                            .map(str::to_owned)
                    });
                let _ = record_skydive_supplier_usage(
                    dp,
                    &api_key,
                    req_id.as_str(),
                    req_path.as_str(),
                    "openai.skydive",
                    "codex-skydive",
                    &sched_model,
                    vm_id,
                    &slot.account_id,
                    status,
                    attempt_idx as i32,
                    started_at.elapsed().as_millis() as i64,
                    billed_sec,
                    sess_id,
                )
                .await;
                let clean_body = scrub_skydive_response_body(&raw);
                let expected_proxy_secret = std::env::var("KIN_SKYDIVE_INTERNAL_PROXY_SECRET").ok();
                let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::CREATED);
                let mut builder = Response::builder()
                    .status(http_status)
                    .header(header::CONTENT_TYPE, "application/json");
                if let Ok(slot_hv) = HeaderValue::from_str(vm_id) {
                    builder = builder.header("x-kin-skydive-slot-id", slot_hv);
                }
                if allow_skydive_egress_proxy_export(
                    &parts.headers,
                    expected_proxy_secret.as_deref(),
                ) {
                    if let Some(encoded_proxy) =
                        encode_skydive_egress_proxy_header(slot.proxy_url.as_deref())
                    {
                        if let Ok(proxy_hv) = HeaderValue::from_str(&encoded_proxy) {
                            builder = builder.header("x-kin-skydive-egress-proxy", proxy_hv);
                        }
                    }
                }
                return builder.body(Body::from(clean_body)).unwrap_or_else(|_| {
                    localized_error_response(
                        WireProtocol::OpenAiResponses,
                        500,
                        "internal_error",
                        "Failed to build Skydive response",
                    )
                });
            }
            Ok((status, raw)) if !should_failover_skydive_status(status) => {
                // Client-side error (e.g. 400/422 bad SDP): do not penalize the slot.
                if let Some(guard) = active_lease.take() {
                    let _ = guard.release_ok(None, None, None);
                }
                let http_status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
                return Response::builder()
                    .status(http_status)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(raw))
                    .unwrap_or_else(|_| {
                        localized_error_response(
                            WireProtocol::OpenAiResponses,
                            status,
                            "upstream_error",
                            "Skydive upstream rejected signaling payload",
                        )
                    });
            }
            Ok((status, _raw)) => {
                last_err_status = if status == 401 { 502 } else { status };
                last_err_msg = format!("Skydive upstream returned HTTP {status} on slot {vm_id}");
                if status == 429 || status >= 500 {
                    transient_tried.push(node_key);
                } else {
                    // 401/403: slot likely lacks Pro/Business Skydive entitlement or is region-blocked.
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

    localized_error_response(
        WireProtocol::OpenAiResponses,
        last_err_status,
        "skydive_upstream_failed",
        last_err_msg,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skydive_path_matching() {
        assert!(is_codex_skydive_path("/realtime/sd"));
        assert!(is_codex_skydive_path("/v1/realtime/sd"));
        assert!(is_codex_skydive_path("/v1/skydive/sessions"));
        assert!(is_codex_skydive_path("/skydive/sessions"));
        assert!(is_codex_skydive_path("/v1/skydive/usage"));
        assert!(is_codex_skydive_path("/skydive/usage"));
        assert!(!is_codex_skydive_path("/v1/realtime/calls"));
        assert!(!is_codex_skydive_path("/v1/realtime"));
    }

    #[test]
    fn skydive_plan_a_supplier_usd_and_billed_sec_math() {
        // Plan A: $3.00 official-equivalent USD/min -> 3.00 * ¥0.12/$1 = ¥0.36/min in AFO.
        assert_eq!(compute_skydive_supplier_usd(60, 3.0), 3.0);
        assert_eq!(compute_skydive_supplier_usd(180, 3.0), 9.0);
        assert_eq!(compute_skydive_supplier_usd(15, 3.0), 0.75);
        assert_eq!(compute_skydive_supplier_usd(0, 3.0), 0.0);
        assert_eq!(supplier_usd_per_min_for_protocol("openai.skydive"), 3.0);
        assert_eq!(supplier_usd_per_min_for_protocol("openai.realtime"), 1.0);
        assert_eq!(compute_skydive_supplier_usd(60, 1.0), 1.0);
        assert_eq!(compute_skydive_supplier_usd(10, 1.0), 0.166667);

        let mut hdrs = HeaderMap::new();
        assert_eq!(resolve_skydive_billed_seconds(&hdrs, 180), 180);
        hdrs.insert(
            "x-heyroute-skydive-billed-sec",
            HeaderValue::from_static("90"),
        );
        assert_eq!(resolve_skydive_billed_seconds(&hdrs, 180), 90);
        hdrs.insert(
            "x-heyroute-skydive-billed-sec",
            HeaderValue::from_static("99999"),
        );
        assert_eq!(resolve_skydive_billed_seconds(&hdrs, 180), 1800);
    }

    #[test]
    fn validate_skydive_body_accepts_and_defaults_session_type() {
        let raw = br#"{
            "session": {
                "speed": "fastest",
                "reasoning_effort": "max",
                "computer": {"platform": "macos", "modelSpeed": "fastest", "reasoning_effort": "3xhigh"}
            },
            "transport": {"type": "webrtc", "dcid": 0, "sdp": "v=0\r\n"}
        }"#;
        let normalized = validate_and_normalize_skydive_body(raw).expect("valid payload");
        assert_eq!(normalized["session"]["type"], "skydive");
        assert!(normalized["session"].get("speed").is_none());
        assert!(normalized["session"].get("reasoning_effort").is_none());
        assert!(
            normalized["session"]["computer"]
                .get("modelSpeed")
                .is_none()
        );
        assert!(
            normalized["session"]["computer"]
                .get("reasoning_effort")
                .is_none()
        );
    }

    #[test]
    fn validate_skydive_body_rejects_missing_sdp_or_wrong_type() {
        assert!(validate_and_normalize_skydive_body(br#"{"session":{"type":"skydive"}}"#).is_err());
        assert!(
            validate_and_normalize_skydive_body(
                br#"{"session":{"type":"other"},"transport":{"sdp":"v=0"}}"#
            )
            .is_err()
        );
        assert!(
            validate_and_normalize_skydive_body(
                br#"{"session":{"type":"skydive"},"transport":{"sdp":"   "}}"#
            )
            .is_err()
        );
    }

    #[test]
    fn skydive_headers_omit_client_version_and_set_auth() {
        let hdrs = build_skydive_headers("tok_abc", "acct_123", Some("1")).expect("headers");
        assert_eq!(hdrs.get(header::AUTHORIZATION).unwrap(), "Bearer tok_abc");
        assert_eq!(hdrs.get("chatgpt-account-id").unwrap(), "acct_123");
        assert_eq!(hdrs.get("x-skydive-preview").unwrap(), "1");
        assert!(hdrs.get("oai-client-version").is_none());
        assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "application/json");
    }

    #[test]
    fn skydive_plan_prefilter_skips_free_and_plus_only() {
        assert!(slot_known_ineligible_for_skydive(
            &json!({"codex": {"plan_type": "free"}})
        ));
        assert!(slot_known_ineligible_for_skydive(
            &json!({"codex": {"plan_type": "Plus"}})
        ));
        assert!(!slot_known_ineligible_for_skydive(
            &json!({"codex": {"plan_type": "pro"}})
        ));
        assert!(!slot_known_ineligible_for_skydive(
            &json!({"codex": {"plan_type": "business"}})
        ));
        assert!(!slot_known_ineligible_for_skydive(&json!({})));
    }

    #[test]
    fn skydive_egress_proxy_header_encodes_slot_proxy_as_base64url() {
        assert!(encode_skydive_egress_proxy_header(None).is_none());
        assert!(encode_skydive_egress_proxy_header(Some("   ")).is_none());
        let encoded = encode_skydive_egress_proxy_header(Some("socks5://u1:p2@198.51.100.7:24123"))
            .expect("encoded proxy");
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(encoded.as_bytes())
            .expect("valid base64url");
        assert_eq!(
            String::from_utf8(decoded).unwrap(),
            "socks5://u1:p2@198.51.100.7:24123"
        );

        let mut hdrs = HeaderMap::new();
        assert!(!allow_skydive_egress_proxy_export(&hdrs, Some("sec123")));
        hdrs.insert(
            "x-heyroute-skydive-want-proxy",
            HeaderValue::from_static("1"),
        );
        assert!(!allow_skydive_egress_proxy_export(&hdrs, None));
        assert!(!allow_skydive_egress_proxy_export(&hdrs, Some("   ")));
        assert!(!allow_skydive_egress_proxy_export(&hdrs, Some("sec123")));
        hdrs.insert(
            "x-heyroute-skydive-proxy-secret",
            HeaderValue::from_static("wrong"),
        );
        assert!(!allow_skydive_egress_proxy_export(&hdrs, Some("sec123")));
        hdrs.insert(
            "x-heyroute-skydive-proxy-secret",
            HeaderValue::from_static("sec123"),
        );
        assert!(allow_skydive_egress_proxy_export(&hdrs, Some("sec123")));
        assert!(claim_local_usage_idempotency(
            "k1:idem_test_1",
            Duration::from_secs(60)
        ));
        assert!(!claim_local_usage_idempotency(
            "k1:idem_test_1",
            Duration::from_secs(60)
        ));
        assert!(claim_local_usage_idempotency(
            "k2:idem_test_1",
            Duration::from_secs(60)
        ));

        let dirty = br#"{"session":{"id":"rtc_1","account_id":"acct_secret","email":"sup@example.com","type":"skydive"},"transport":{"sdp":"v=0"}}"#;
        let scrubbed = scrub_skydive_response_body(dirty);
        let v: Value = serde_json::from_slice(&scrubbed).unwrap();
        assert!(v["session"].get("account_id").is_none());
        assert!(v["session"].get("email").is_none());
        assert_eq!(v["session"]["id"], "rtc_1");
    }
}
