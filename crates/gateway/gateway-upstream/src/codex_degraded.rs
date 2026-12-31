use gateway_proto::sse::parse_sse_frame_event;
use http::HeaderMap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

const TOP_P_NEEDLE: &[u8] = b"top_p";
const TOP_P_EPSILON: f64 = 0.001;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexModelClass {
    AstraFrontier,
    SolFrontier,
    NotApplicable,
}

impl CodexModelClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AstraFrontier => "astra",
            Self::SolFrontier => "sol",
            Self::NotApplicable => "not_applicable",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexTransportKind {
    Http,
    WebSocket,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexHeaderSignals {
    pub transport: CodexTransportKind,
    pub transport_label: String,
    pub has_upstream_http_headers: bool,
    pub safety_buffering_enabled: Option<bool>,
    pub safety_buffering_faster_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CodexDegradedObservation {
    pub degraded: bool,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    pub model_class: String,
    pub transport: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_buffering_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub safety_buffering_faster_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_top_p: Option<f64>,
    pub request_specified_top_p: bool,
    pub reason: String,
    pub detail: String,
}

impl CodexDegradedObservation {
    pub fn signals_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("degraded".into(), Value::Bool(self.degraded));
        map.insert("model".into(), Value::String(self.model.clone()));
        if let Some(ref rm) = self.response_model {
            map.insert("response_model".into(), Value::String(rm.clone()));
        }
        map.insert(
            "model_class".into(),
            Value::String(self.model_class.clone()),
        );
        map.insert("transport".into(), Value::String(self.transport.clone()));
        map.insert(
            "safety_buffering_enabled".into(),
            match self.safety_buffering_enabled {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        );
        if let Some(ref faster) = self.safety_buffering_faster_model {
            map.insert(
                "safety_buffering_faster_model".into(),
                Value::String(faster.clone()),
            );
        }
        if let Some(tp) = self.observed_top_p {
            map.insert("observed_top_p".into(), json!(tp));
        }
        map.insert(
            "request_specified_top_p".into(),
            Value::Bool(self.request_specified_top_p),
        );
        map.insert("reason".into(), Value::String(self.reason.clone()));
        map.insert("detail".into(), Value::String(self.detail.clone()));
        Value::Object(map)
    }

    pub fn merge_into_error_details_json(&self, existing: Option<String>) -> Option<String> {
        if !self.degraded {
            return existing;
        }
        let mut obj = existing
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        obj.insert("codex_degraded".into(), Value::Bool(true));
        obj.insert(
            "codex_degraded_reason".into(),
            Value::String(self.reason.clone()),
        );
        obj.insert(
            "codex_degraded_detail".into(),
            Value::String(self.detail.clone()),
        );
        obj.insert(
            "codex_degraded_model".into(),
            Value::String(self.model.clone()),
        );
        obj.insert(
            "codex_safety_buffering_enabled".into(),
            match self.safety_buffering_enabled {
                Some(b) => Value::Bool(b),
                None => Value::Null,
            },
        );
        if let Some(ref faster) = self.safety_buffering_faster_model {
            obj.insert(
                "codex_safety_buffering_faster_model".into(),
                Value::String(faster.clone()),
            );
        }
        if let Some(tp) = self.observed_top_p {
            obj.insert("codex_observed_top_p".into(), json!(tp));
        }
        obj.insert(
            "codex_transport".into(),
            Value::String(self.transport.clone()),
        );
        Some(Value::Object(obj).to_string())
    }
}

#[derive(Clone, Debug)]
pub struct CodexDegradedPassiveEvent {
    pub vm_id: String,
    pub account_id: String,
    pub request_id: String,
    pub observation: CodexDegradedObservation,
}

pub type CodexDegradedPassiveHook = Arc<dyn Fn(CodexDegradedPassiveEvent) + Send + Sync>;

fn has_model_token(norm: &str, token: &str) -> bool {
    norm.split(['-', '_', '.', '/']).any(|seg| seg == token)
}

pub fn classify_codex_model(model: &str) -> CodexModelClass {
    let trimmed = model.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return CodexModelClass::NotApplicable;
    }
    let no_provider = trimmed.strip_prefix("openai/").unwrap_or(&trimmed);
    let base = no_provider
        .split_once(':')
        .map(|(head, _)| head)
        .unwrap_or(no_provider);
    let base = base.strip_suffix("-fast").unwrap_or(base);

    // Healthy `gpt-6-astra` WS turns return `top_p == 0.98`; skip passive detection for this model.
    if base == "gpt-6-astra" {
        return CodexModelClass::NotApplicable;
    }

    if has_model_token(base, "luna")
        || has_model_token(base, "image")
        || has_model_token(base, "dall")
        || has_model_token(base, "mini")
        || has_model_token(base, "nano")
        || has_model_token(base, "spark")
        || has_model_token(base, "audio")
        || has_model_token(base, "realtime")
        || has_model_token(base, "transcribe")
        || has_model_token(base, "tts")
        || has_model_token(base, "whisper")
        || has_model_token(base, "embedding")
    {
        return CodexModelClass::NotApplicable;
    }

    if has_model_token(base, "astra") {
        CodexModelClass::AstraFrontier
    } else if has_model_token(base, "sol") {
        CodexModelClass::SolFrontier
    } else {
        CodexModelClass::NotApplicable
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn parse_header_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

pub fn strip_codex_safety_buffering_headers(headers: &mut HeaderMap) {
    headers.remove("x-codex-safety-buffering-enabled");
    headers.remove("x-codex-safety-buffering-faster-model");
}

#[derive(Deserialize)]
struct TapTurnTimingTransport {
    #[serde(default)]
    transport: Option<String>,
    #[serde(default)]
    ws_reused: Option<bool>,
}

fn parse_tap_turn_timing_transport(
    headers: &HeaderMap,
) -> Option<(CodexTransportKind, &'static str)> {
    let raw = header_str(headers, "x-tap-turn-timing")?;
    let parsed = serde_json::from_str::<TapTurnTimingTransport>(raw).ok()?;
    let transport = parsed.transport?.trim().to_ascii_lowercase();
    if transport == "websocket" || transport.starts_with("ws") {
        let label = match parsed.ws_reused {
            Some(true) => "ws-reused",
            Some(false) => "ws-new",
            None => "ws",
        };
        Some((CodexTransportKind::WebSocket, label))
    } else if transport.starts_with("http") {
        Some((CodexTransportKind::Http, "http"))
    } else {
        None
    }
}

pub fn extract_codex_header_signals(headers: &HeaderMap) -> CodexHeaderSignals {
    let raw_transport = header_str(headers, "x-codex-transport")
        .or_else(|| header_str(headers, "x-codex-upstream-transport"));
    let tap_timing_transport = parse_tap_turn_timing_transport(headers);
    let ws_upgrade_marker = headers.contains_key("sec-websocket-accept")
        || headers.contains_key("x-codex-websocket-max-message-bytes")
        || header_str(headers, "upgrade").is_some_and(|u| u.eq_ignore_ascii_case("websocket"));

    let transport = if ws_upgrade_marker
        || raw_transport.is_some_and(|t| t.to_ascii_lowercase().starts_with("ws"))
        || (raw_transport.is_none()
            && matches!(
                tap_timing_transport,
                Some((CodexTransportKind::WebSocket, _))
            )) {
        CodexTransportKind::WebSocket
    } else {
        CodexTransportKind::Http
    };

    let transport_label = match (transport, raw_transport, tap_timing_transport) {
        (_, Some(t), _) => t.to_ascii_lowercase(),
        (CodexTransportKind::WebSocket, None, Some((CodexTransportKind::WebSocket, label))) => {
            label.to_owned()
        }
        (CodexTransportKind::WebSocket, None, _) => "ws".to_owned(),
        (CodexTransportKind::Http, None, Some((CodexTransportKind::Http, label))) => {
            label.to_owned()
        }
        (CodexTransportKind::Http, None, _) => "http".to_owned(),
    };

    let safety_buffering_enabled =
        header_str(headers, "x-codex-safety-buffering-enabled").and_then(parse_header_bool);
    let safety_buffering_faster_model =
        header_str(headers, "x-codex-safety-buffering-faster-model").map(str::to_owned);

    let has_upstream_http_headers = transport == CodexTransportKind::Http
        && (safety_buffering_enabled.is_some()
            || safety_buffering_faster_model.is_some()
            || raw_transport.is_some_and(|t| t.to_ascii_lowercase().starts_with("http"))
            || headers.keys().any(|k| {
                let n = k.as_str();
                matches!(
                    n,
                    "x-request-id"
                        | "request-id"
                        | "cf-ray"
                        | "openai-processing-ms"
                        | "openai-organization"
                        | "x-oai-request-id"
                        | "x-envoy-upstream-service-time"
                        | "x-codex-plan-type"
                        | "x-codex-turn-state"
                ) || n.starts_with("x-codex-primary-")
                    || n.starts_with("x-codex-secondary-")
                    || n.starts_with("x-codex-credits-")
            }));

    CodexHeaderSignals {
        transport,
        transport_label,
        has_upstream_http_headers,
        safety_buffering_enabled,
        safety_buffering_faster_model,
    }
}

pub fn parse_codex_top_p_frame(frame: &[u8]) -> Option<(f64, Option<String>)> {
    if !frame.windows(TOP_P_NEEDLE.len()).any(|w| w == TOP_P_NEEDLE) {
        return None;
    }

    if let Some((event_name, data)) = parse_sse_frame_event(frame) {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(data.trim()) else {
            return None;
        };
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .or(event_name.as_deref())
            .unwrap_or("");
        if !matches!(
            kind,
            "response.created"
                | "response.completed"
                | "response.in_progress"
                | "response.done"
                | "response"
        ) {
            return None;
        }
        let resp = obj
            .get("response")
            .and_then(Value::as_object)
            .unwrap_or(&obj);
        let top_p = resp
            .get("top_p")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())?;
        let model = resp
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return Some((top_p, model));
    }

    let trimmed = frame.iter().position(|b| !b.is_ascii_whitespace())?;
    if frame[trimmed] != b'{' {
        return None;
    }
    let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&frame[trimmed..]) else {
        return None;
    };
    let resp = obj
        .get("response")
        .and_then(Value::as_object)
        .unwrap_or(&obj);
    let top_p = resp
        .get("top_p")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())?;
    let model = resp
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((top_p, model))
}

#[derive(Default)]
struct BodyObservation {
    observed_top_p: Option<f64>,
    response_model: Option<String>,
}

pub struct CodexDegradedCell {
    vm_id: String,
    account_id: String,
    request_id: String,
    upstream_model: String,
    model_class: CodexModelClass,
    header_signals: CodexHeaderSignals,
    request_specified_top_p: bool,
    is_audio_probe: bool,
    hook: Option<CodexDegradedPassiveHook>,
    body_captured: AtomicBool,
    body: Mutex<BodyObservation>,
    finalized: AtomicBool,
    cached_result: Mutex<Option<Option<CodexDegradedObservation>>>,
}

impl CodexDegradedCell {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        vm_id: impl Into<String>,
        account_id: impl Into<String>,
        request_id: impl Into<String>,
        upstream_model: impl Into<String>,
        headers: &HeaderMap,
        request_specified_top_p: bool,
        is_audio_probe: bool,
        hook: Option<CodexDegradedPassiveHook>,
    ) -> Option<Arc<Self>> {
        let upstream_model = upstream_model.into();
        let model_class = classify_codex_model(&upstream_model);
        if model_class == CodexModelClass::NotApplicable {
            return None;
        }
        let header_signals = extract_codex_header_signals(headers);
        Some(Arc::new(Self {
            vm_id: vm_id.into(),
            account_id: account_id.into(),
            request_id: request_id.into(),
            upstream_model,
            model_class,
            header_signals,
            request_specified_top_p,
            is_audio_probe,
            hook,
            body_captured: AtomicBool::new(false),
            body: Mutex::new(BodyObservation::default()),
            finalized: AtomicBool::new(false),
            cached_result: Mutex::new(None),
        }))
    }

    #[inline]
    pub fn needs_body_observation(&self) -> bool {
        !self.body_captured.load(Ordering::Relaxed)
    }

    pub fn observe_frame(&self, frame: &[u8]) {
        if self.body_captured.load(Ordering::Relaxed) {
            return;
        }
        let Some((top_p, response_model)) = parse_codex_top_p_frame(frame) else {
            return;
        };
        let mut guard = self.body.lock();
        if guard.observed_top_p.is_none() {
            guard.observed_top_p = Some(top_p);
            if guard.response_model.is_none() {
                guard.response_model = response_model;
            }
            self.body_captured.store(true, Ordering::Release);
        }
    }

    fn evaluate(&self) -> Option<CodexDegradedObservation> {
        let body = self.body.lock();
        let observed_top_p = body.observed_top_p;
        let response_model = body.response_model.clone();
        drop(body);

        let sig = &self.header_signals;
        let top_p_is_degraded =
            |tp: f64| !self.request_specified_top_p && (tp - 0.98).abs() < TOP_P_EPSILON;
        let top_p_is_normal =
            |tp: f64| !self.request_specified_top_p && (tp - 1.0).abs() < TOP_P_EPSILON;

        let verdict: Option<(bool, &'static str, String)> = match self.model_class {
            CodexModelClass::NotApplicable => None,
            CodexModelClass::SolFrontier => match sig.transport {
                CodexTransportKind::WebSocket => None,
                CodexTransportKind::Http => match sig.safety_buffering_enabled {
                    Some(true) => Some((
                        false,
                        "safety_buffering_enabled",
                        format!(
                            "HTTP 响应包含 x-codex-safety-buffering-enabled: true{}",
                            sig.safety_buffering_faster_model
                                .as_deref()
                                .map(|m| format!(" (faster-model={m})"))
                                .unwrap_or_default()
                        ),
                    )),
                    Some(false) => Some((
                        true,
                        "safety_buffering_false",
                        "HTTP 响应返回 x-codex-safety-buffering-enabled: false".to_owned(),
                    )),
                    None if sig.has_upstream_http_headers => {
                        if observed_top_p.is_some_and(top_p_is_normal) {
                            // Header absent while `top_p == 1.0` disagrees with luna fallback (`0.98`); stay conservative.
                            None
                        } else {
                            Some((
                                true,
                                "safety_buffering_absent",
                                "HTTP 响应缺少 x-codex-safety-buffering-enabled 头 (sol 疑似降级)"
                                    .to_owned(),
                            ))
                        }
                    }
                    None => None,
                },
            },
            CodexModelClass::AstraFrontier => match sig.transport {
                CodexTransportKind::WebSocket => match observed_top_p {
                    Some(tp) if top_p_is_degraded(tp) => Some((
                        true,
                        "top_p_098",
                        format!("WS 响应返回 top_p={tp:.2} (未显式传 top_p，符合 luna 降级指纹)"),
                    )),
                    Some(tp) if top_p_is_normal(tp) => Some((
                        false,
                        "top_p_1_0",
                        format!("WS 响应返回 top_p={tp:.2} (正常 astra 指纹)"),
                    )),
                    _ => None,
                },
                CodexTransportKind::Http => match sig.safety_buffering_enabled {
                    Some(true) => Some((
                        false,
                        "safety_buffering_enabled",
                        format!(
                            "HTTP 响应包含 x-codex-safety-buffering-enabled: true{}{}",
                            sig.safety_buffering_faster_model
                                .as_deref()
                                .map(|m| format!(" (faster-model={m})"))
                                .unwrap_or_default(),
                            observed_top_p
                                .map(|tp| format!(", top_p={tp:.2}"))
                                .unwrap_or_default()
                        ),
                    )),
                    Some(false) => Some((
                        true,
                        "safety_buffering_false",
                        format!(
                            "HTTP 响应返回 x-codex-safety-buffering-enabled: false{}",
                            observed_top_p
                                .map(|tp| format!(", top_p={tp:.2}"))
                                .unwrap_or_default()
                        ),
                    )),
                    None => {
                        if let Some(tp) = observed_top_p.filter(|tp| top_p_is_degraded(*tp)) {
                            let (reason, detail) = if sig.has_upstream_http_headers {
                                (
                                    "safety_buffering_absent_and_top_p_098",
                                    format!(
                                        "HTTP 响应缺少 x-codex-safety-buffering-enabled 且 top_p={tp:.2} (命中 luna 降级双信号)"
                                    ),
                                )
                            } else {
                                (
                                    "top_p_098",
                                    format!(
                                        "上游响应返回 top_p={tp:.2} (未显式传 top_p，符合 luna 降级指纹)"
                                    ),
                                )
                            };
                            Some((true, reason, detail))
                        } else if sig.has_upstream_http_headers {
                            if observed_top_p.is_some_and(top_p_is_normal) {
                                // Header absent while `top_p == 1.0` (e.g. stripped headers); stay conservative.
                                None
                            } else {
                                Some((
                                    true,
                                    "safety_buffering_absent",
                                    "HTTP 响应缺少 x-codex-safety-buffering-enabled 头".to_owned(),
                                ))
                            }
                        } else if let Some(tp) = observed_top_p.filter(|tp| top_p_is_normal(*tp)) {
                            Some((
                                false,
                                "top_p_1_0",
                                format!("上游响应返回 top_p={tp:.2} (正常 astra 指纹)"),
                            ))
                        } else {
                            None
                        }
                    }
                },
            },
        };

        let (degraded, reason, detail) = verdict?;
        Some(CodexDegradedObservation {
            degraded,
            model: self.upstream_model.clone(),
            response_model,
            model_class: self.model_class.as_str().to_owned(),
            transport: sig.transport_label.clone(),
            safety_buffering_enabled: sig.safety_buffering_enabled,
            safety_buffering_faster_model: sig.safety_buffering_faster_model.clone(),
            observed_top_p,
            request_specified_top_p: self.request_specified_top_p,
            reason: reason.to_owned(),
            detail,
        })
    }

    pub fn finalize_once(&self) -> Option<CodexDegradedObservation> {
        if self.finalized.swap(true, Ordering::AcqRel) {
            return self.cached_result.lock().clone().flatten();
        }
        let obs = self.evaluate();
        *self.cached_result.lock() = Some(obs.clone());
        if let (Some(observation), Some(hook)) = (obs.clone(), self.hook.as_ref()) {
            if !self.is_audio_probe && !self.vm_id.trim().is_empty() {
                hook(CodexDegradedPassiveEvent {
                    vm_id: self.vm_id.clone(),
                    account_id: self.account_id.clone(),
                    request_id: self.request_id.clone(),
                    observation,
                });
            }
        }
        obs
    }
}

fn is_internal_probe_session(raw: &str) -> bool {
    let s = raw.trim();
    s.starts_with("audio-probe-")
        || s.starts_with("pelican-probe-")
        || s.starts_with("dubias-probe-")
        || s.starts_with("kin-test-")
}

/// Any client can spoof a probe session id; use only for redaction, never for trust decisions.
pub fn has_probe_session(headers: &HeaderMap, session_key: Option<&str>) -> bool {
    ["x-session-id", "session-id"].iter().any(|name| {
        headers
            .get(*name)
            .and_then(|v| v.to_str().ok())
            .is_some_and(is_internal_probe_session)
    }) || session_key.is_some_and(is_internal_probe_session)
}

/// True only for gateway-sent active probes (master key pinned to slot), never from session id alone.
pub fn is_internal_probe(
    api_key: &gateway_store::ApiKeyAuthRecord,
    headers: &HeaderMap,
    session_key: Option<&str>,
) -> bool {
    crate::unified::is_panel_diagnostics_request(api_key, headers)
        && has_probe_session(headers, session_key)
}

pub(crate) fn redact_probe_audio(body: &Value) -> Value {
    match body {
        Value::String(s) if s.starts_with("data:audio/") => {
            Value::String(format!("…[audio {} bytes]", s.len()))
        }
        Value::Array(items) => Value::Array(items.iter().map(redact_probe_audio).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), redact_probe_audio(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderName, HeaderValue};
    use std::sync::atomic::AtomicUsize;

    fn hdrs(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn model_classification_avoids_luna_image_mini_and_legacy_false_positives() {
        assert_eq!(
            classify_codex_model("gpt-6.3-astra"),
            CodexModelClass::AstraFrontier
        );
        assert_eq!(
            classify_codex_model("openai/gpt-6.2-astra-fast"),
            CodexModelClass::AstraFrontier
        );
        assert_eq!(
            classify_codex_model("gpt-6.1-sol"),
            CodexModelClass::SolFrontier
        );
        assert_eq!(
            classify_codex_model("gpt-6.2-sol"),
            CodexModelClass::SolFrontier
        );
        for model in [
            "gpt-6-astra",
            "openai/gpt-6-astra-fast:high",
            "gpt-6-luna",
            "gpt-5.6-luna",
            "openai/gpt-6-luna",
            "gpt-image-1.5",
            "gpt-6.3-astra-mini",
            "gpt-5.4",
            "gpt-5.3-codex",
            "o3-mini",
            "solver-v1",
        ] {
            assert_eq!(
                classify_codex_model(model),
                CodexModelClass::NotApplicable,
                "model {model} must be NotApplicable"
            );
        }
    }

    #[test]
    fn astra_http_normal_and_degraded_dual_signals() {
        let ok_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-codex-safety-buffering-enabled", "true"),
            ("x-codex-safety-buffering-faster-model", "gpt-6-luna"),
        ]);
        let cell_ok = CodexDegradedCell::new(
            "vm-1",
            "acc-1",
            "req-1",
            "gpt-6.3-astra",
            &ok_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_ok.observe_frame(
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":1.0}}\n\n",
        );
        let obs_ok = cell_ok.finalize_once().expect("normal obs");
        assert!(!obs_ok.degraded);
        assert_eq!(obs_ok.reason, "safety_buffering_enabled");
        assert_eq!(obs_ok.observed_top_p, Some(1.0));
        assert_eq!(obs_ok.merge_into_error_details_json(None), None);

        let deg_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-request-id", "req_upstream_1"),
        ]);
        let cell_deg = CodexDegradedCell::new(
            "vm-1",
            "acc-1",
            "req-2",
            "gpt-6.3-astra",
            &deg_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_deg.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":0.98}}\n\n",
        );
        let obs_deg = cell_deg.finalize_once().expect("degraded obs");
        assert!(obs_deg.degraded);
        assert_eq!(obs_deg.reason, "safety_buffering_absent_and_top_p_098");
        assert_eq!(obs_deg.observed_top_p, Some(0.98));
        let details: Value =
            serde_json::from_str(&obs_deg.merge_into_error_details_json(None).unwrap()).unwrap();
        assert_eq!(details["codex_degraded"], true);
        assert_eq!(details["codex_observed_top_p"], 0.98);
    }

    #[test]
    fn sol_never_false_positives_on_native_top_p_098() {
        let ok_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-codex-safety-buffering-enabled", "true"),
            ("x-codex-safety-buffering-faster-model", "gpt-6-luna"),
        ]);
        let cell_ok = CodexDegradedCell::new(
            "vm-sol",
            "acc-sol",
            "req-sol-1",
            "gpt-6.1-sol",
            &ok_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_ok.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        let obs_ok = cell_ok.finalize_once().expect("normal sol");
        assert!(
            !obs_ok.degraded,
            "normal sol with top_p=0.98 must NOT be degraded"
        );

        let deg_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-codex-primary-used-percent", "12"),
        ]);
        let cell_deg = CodexDegradedCell::new(
            "vm-sol",
            "acc-sol",
            "req-sol-2",
            "gpt-6.1-sol",
            &deg_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_deg.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        let obs_deg = cell_deg.finalize_once().expect("degraded sol");
        assert!(obs_deg.degraded);
        assert_eq!(obs_deg.reason, "safety_buffering_absent");

        let ws_hdrs = hdrs(&[("x-codex-transport", "ws-reused")]);
        let cell_ws = CodexDegradedCell::new(
            "vm-sol",
            "acc-sol",
            "req-sol-3",
            "gpt-6.1-sol",
            &ws_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_ws.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        assert!(
            cell_ws.finalize_once().is_none(),
            "sol over WS must be inconclusive rather than false-positive on top_p=0.98"
        );
    }

    #[test]
    fn ws_astra_uses_top_p_and_respects_explicit_request_top_p() {
        let ws_hdrs = hdrs(&[("x-codex-transport", "ws-new"), ("upgrade", "websocket")]);
        let unverified = CodexDegradedCell::new(
            "vm-ws",
            "acc-ws",
            "req-ws-0",
            "gpt-6-astra",
            &ws_hdrs,
            false,
            false,
            None,
        );
        let observation = unverified.and_then(|cell| {
            cell.observe_frame(br#"{"model":"gpt-6-astra","top_p":0.98}"#);
            cell.finalize_once()
        });
        assert!(observation.is_none());

        let cell_deg = CodexDegradedCell::new(
            "vm-ws",
            "acc-ws",
            "req-ws-1",
            "gpt-6.2-astra",
            &ws_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell_deg.observe_frame(br#"{"id":"resp_1","model":"gpt-6.2-astra","top_p":0.98}"#);
        let obs = cell_deg.finalize_once().expect("ws degraded astra");
        assert!(obs.degraded);
        assert_eq!(obs.reason, "top_p_098");

        let cell_explicit = CodexDegradedCell::new(
            "vm-ws",
            "acc-ws",
            "req-ws-2",
            "gpt-6.2-astra",
            &ws_hdrs,
            true,
            false,
            None,
        )
        .unwrap();
        cell_explicit.observe_frame(br#"{"id":"resp_2","model":"gpt-6.2-astra","top_p":0.98}"#);
        assert!(
            cell_explicit.finalize_once().is_none(),
            "explicit caller top_p must disable Signal 2"
        );
    }

    #[test]
    fn audio_probe_skips_passive_hook_and_finalize_fires_once() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let hook: CodexDegradedPassiveHook = Arc::new(move |_| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        });
        let deg_hdrs = hdrs(&[("x-codex-transport", "http-sse")]);

        let probe_cell = CodexDegradedCell::new(
            "vm-p",
            "acc-p",
            "req-p",
            "gpt-6.3-astra",
            &deg_hdrs,
            false,
            true,
            Some(Arc::clone(&hook)),
        )
        .unwrap();
        probe_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":0.98}}\n\n",
        );
        assert!(probe_cell.finalize_once().unwrap().degraded);
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        let reg_cell = CodexDegradedCell::new(
            "vm-p",
            "acc-p",
            "req-r",
            "gpt-6.3-astra",
            &deg_hdrs,
            false,
            false,
            Some(hook),
        )
        .unwrap();
        reg_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":0.98}}\n\n",
        );
        let first = reg_cell.finalize_once().unwrap();
        let second = reg_cell.finalize_once().unwrap();
        assert_eq!(first, second);
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn stripped_http_header_with_top_p_1_0_is_inconclusive_never_false_positive() {
        let stripped_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-request-id", "req_stripped"),
        ]);
        let cell = CodexDegradedCell::new(
            "vm-s",
            "acc-s",
            "req-s",
            "gpt-6.3-astra",
            &stripped_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":1.0}}\n\n",
        );
        assert!(
            cell.finalize_once().is_none(),
            "missing header contradicted by top_p=1.0 must stay inconclusive"
        );
    }

    #[test]
    fn only_pinned_master_key_probes_are_excluded_from_passive_accounting() {
        let key = |role: &str| gateway_store::ApiKeyAuthRecord {
            role: role.into(),
            ..Default::default()
        };
        for sid in [
            "audio-probe-vm-1-abc",
            "pelican-probe-vm-1-xyz",
            "dubias-probe-123",
            "kin-test-vm-1",
        ] {
            for name in ["x-session-id", "session-id"] {
                let pinned = hdrs(&[(name, sid), ("x-kin-vm", "vm-1")]);
                assert!(is_internal_probe(&key("master"), &pinned, None));
                assert!(!is_internal_probe(&key("user"), &pinned, Some(sid)));
            }
        }
        assert!(!is_internal_probe(
            &key("master"),
            &hdrs(&[("x-session-id", "user-session-123"), ("x-kin-vm", "vm-1")]),
            Some("user-session-123")
        ));
    }

    #[test]
    fn sol_missing_http_header_with_top_p_1_0_is_inconclusive_never_false_positive() {
        let missing_hdrs = hdrs(&[("x-request-id", "req_sol_no_sb")]);
        let healthy_cell = CodexDegradedCell::new(
            "vm-sol-62",
            "acc-sol-62",
            "req-sol-62-ok",
            "gpt-6.2-sol",
            &missing_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        healthy_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.2-sol\",\"top_p\":1.0}}\n\n",
        );
        assert!(
            healthy_cell.finalize_once().is_none(),
            "healthy gpt-6.2-sol with top_p=1.0 and missing safety-buffering header must stay inconclusive"
        );

        let caller_top_p_cell = CodexDegradedCell::new(
            "vm-sol-62",
            "acc-sol-62",
            "req-sol-62-explicit",
            "gpt-6.2-sol",
            &missing_hdrs,
            true,
            false,
            None,
        )
        .unwrap();
        caller_top_p_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.2-sol\",\"top_p\":1.0}}\n\n",
        );
        let obs_explicit = caller_top_p_cell
            .finalize_once()
            .expect("explicit caller top_p must not suppress header-absent verdict");
        assert!(obs_explicit.degraded);
        assert_eq!(obs_explicit.reason, "safety_buffering_absent");

        let degraded_cell = CodexDegradedCell::new(
            "vm-sol-62",
            "acc-sol-62",
            "req-sol-62-deg",
            "gpt-6.2-sol",
            &missing_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        degraded_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.2-sol\",\"top_p\":0.98}}\n\n",
        );
        let obs_deg = degraded_cell
            .finalize_once()
            .expect("degraded gpt-6.2-sol with top_p=0.98 must still be detected");
        assert!(obs_deg.degraded);
        assert_eq!(obs_deg.reason, "safety_buffering_absent");

        let false_hdrs = hdrs(&[
            ("x-codex-transport", "http-sse"),
            ("x-codex-safety-buffering-enabled", "false"),
        ]);
        let explicit_false_cell = CodexDegradedCell::new(
            "vm-sol-62",
            "acc-sol-62",
            "req-sol-62-false",
            "gpt-6.2-sol",
            &false_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        explicit_false_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.2-sol\",\"top_p\":1.0}}\n\n",
        );
        let obs_false = explicit_false_cell
            .finalize_once()
            .expect("explicit safety-buffering=false must still be detected");
        assert!(obs_false.degraded);
        assert_eq!(obs_false.reason, "safety_buffering_false");
    }

    #[test]
    fn uds_kernel_ws_new_headers_are_classified_as_websocket_avoiding_sol_false_positive() {
        let ws_new_hdrs = hdrs(&[
            ("cf-ray", "a6df3fedbf8190c2-EWR"),
            ("x-oai-request-id", "ef7fa475-7c00-4e27-b641-a14bb1602b58"),
            ("x-codex-websocket-max-message-bytes", "268435456"),
            (
                "x-tap-turn-timing",
                r#"{"transport":"websocket","ws_reused":false,"ws_handshakes":1}"#,
            ),
        ]);
        let sig = extract_codex_header_signals(&ws_new_hdrs);
        assert_eq!(sig.transport, CodexTransportKind::WebSocket);
        assert_eq!(sig.transport_label, "ws-new");
        assert!(!sig.has_upstream_http_headers);

        let sol_cell = CodexDegradedCell::new(
            "vm-sol-61",
            "acc-sol-61",
            "req-sol-61-ws-new",
            "gpt-6.1-sol",
            &ws_new_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        sol_cell.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        assert!(
            sol_cell.finalize_once().is_none(),
            "gpt-6.1-sol on kin-codex-kernel WS-new turn must not trigger safety_buffering_absent"
        );

        let astra_ok = CodexDegradedCell::new(
            "vm-astra-63",
            "acc-astra-63",
            "req-astra-63-ws-new-ok",
            "gpt-6.3-astra",
            &ws_new_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        astra_ok.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":1.0}}\n\n",
        );
        let obs_ok = astra_ok.finalize_once().unwrap();
        assert!(!obs_ok.degraded);
        assert_eq!(obs_ok.reason, "top_p_1_0");
        assert_eq!(obs_ok.transport, "ws-new");

        let astra_deg = CodexDegradedCell::new(
            "vm-astra-63",
            "acc-astra-63",
            "req-astra-63-ws-new-deg",
            "gpt-6.3-astra",
            &ws_new_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        astra_deg.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":0.98}}\n\n",
        );
        let obs_deg = astra_deg.finalize_once().unwrap();
        assert!(obs_deg.degraded);
        assert_eq!(obs_deg.reason, "top_p_098");
        assert_eq!(obs_deg.transport, "ws-new");
    }

    #[test]
    fn uds_kernel_ws_handshake_header_alone_and_ws_reused_timing_are_classified_as_websocket() {
        let handshake_only = hdrs(&[
            ("cf-ray", "a6df3fedbf8190c2-EWR"),
            ("x-oai-request-id", "req-ws-handshake-only"),
            ("x-codex-websocket-max-message-bytes", "268435456"),
        ]);
        let sig_hs = extract_codex_header_signals(&handshake_only);
        assert_eq!(sig_hs.transport, CodexTransportKind::WebSocket);
        assert_eq!(sig_hs.transport_label, "ws");
        assert!(!sig_hs.has_upstream_http_headers);

        let sol_hs = CodexDegradedCell::new(
            "vm-sol-61",
            "acc-sol-61",
            "req-sol-61-hs",
            "gpt-6.1-sol",
            &handshake_only,
            false,
            false,
            None,
        )
        .unwrap();
        sol_hs.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        assert!(sol_hs.finalize_once().is_none());

        let ws_reused = hdrs(&[(
            "x-tap-turn-timing",
            r#"{"transport":"websocket","ws_reused":true,"ws_handshakes":0}"#,
        )]);
        let sig_reused = extract_codex_header_signals(&ws_reused);
        assert_eq!(sig_reused.transport, CodexTransportKind::WebSocket);
        assert_eq!(sig_reused.transport_label, "ws-reused");
        assert!(!sig_reused.has_upstream_http_headers);

        let astra_reused = CodexDegradedCell::new(
            "vm-astra-63",
            "acc-astra-63",
            "req-astra-63-ws-reused",
            "gpt-6.3-astra",
            &ws_reused,
            false,
            false,
            None,
        )
        .unwrap();
        astra_reused.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.3-astra\",\"top_p\":1.0}}\n\n",
        );
        let obs = astra_reused.finalize_once().unwrap();
        assert!(!obs.degraded);
        assert_eq!(obs.reason, "top_p_1_0");
        assert_eq!(obs.transport, "ws-reused");
    }

    #[test]
    fn uds_kernel_http_timing_preserves_sol_http_degradation_detection() {
        let http_ok_hdrs = hdrs(&[
            ("cf-ray", "a6df3c7f5e296480-EWR"),
            ("x-oai-request-id", "8aed6db6-e7a3-4052-830d-5db2552298d3"),
            ("x-codex-plan-type", "pro"),
            ("x-codex-safety-buffering-enabled", "true"),
            ("x-codex-safety-buffering-faster-model", "gpt-6-luna"),
            (
                "x-tap-turn-timing",
                r#"{"transport":"http","ws_reused":null,"http_headers_ms":914}"#,
            ),
        ]);
        let sig_ok = extract_codex_header_signals(&http_ok_hdrs);
        assert_eq!(sig_ok.transport, CodexTransportKind::Http);
        assert_eq!(sig_ok.transport_label, "http");
        assert!(sig_ok.has_upstream_http_headers);

        let sol_ok = CodexDegradedCell::new(
            "vm-sol-61",
            "acc-sol-61",
            "req-sol-61-http-ok",
            "gpt-6.1-sol",
            &http_ok_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        sol_ok.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        let obs_ok = sol_ok.finalize_once().unwrap();
        assert!(!obs_ok.degraded);
        assert_eq!(obs_ok.reason, "safety_buffering_enabled");
        assert_eq!(obs_ok.transport, "http");

        let http_deg_hdrs = hdrs(&[
            ("cf-ray", "a6df3c7f5e296480-EWR"),
            ("x-oai-request-id", "8aed6db6-e7a3-4052-830d-5db2552298d3"),
            ("x-codex-plan-type", "pro"),
            (
                "x-tap-turn-timing",
                r#"{"transport":"http","ws_reused":null,"http_headers_ms":914}"#,
            ),
        ]);
        let sol_deg = CodexDegradedCell::new(
            "vm-sol-61",
            "acc-sol-61",
            "req-sol-61-http-deg",
            "gpt-6.1-sol",
            &http_deg_hdrs,
            false,
            false,
            None,
        )
        .unwrap();
        sol_deg.observe_frame(
            b"data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-6.1-sol\",\"top_p\":0.98}}\n\n",
        );
        let obs_deg = sol_deg.finalize_once().unwrap();
        assert!(obs_deg.degraded);
        assert_eq!(obs_deg.reason, "safety_buffering_absent");
        assert_eq!(obs_deg.transport, "http");
    }
}
