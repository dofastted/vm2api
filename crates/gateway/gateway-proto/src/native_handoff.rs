//! `native_handoff_v1` and `provider_result_v2` validation, merging, authoritative
//! billing usage extraction, and tool batch acceptance (`src/lib/protocol/native-handoff.mjs`).

use crate::error::ProtoError;
use crate::sse::TokenUsage;
use compact_str::CompactString;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

pub const RESULT_HEADER: &str = "x-kin-provider-result";
pub const MAX_METADATA_BYTES: usize = 32 * 1024;
pub const MAX_BUFFER_BYTES: usize = 64 * 1024 * 1024;

const VALID_STOPS: &[&str] = &[
    "end_turn",
    "max_tokens",
    "stop_sequence",
    "tool_use",
    "pause_turn",
    "refusal",
    "model_context_window_exceeded",
    "compaction",
];

static MSG_ID_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^msg_[A-Za-z0-9_-]+$").unwrap());

fn is_valid_identity(v: &str) -> bool {
    !v.is_empty() && v.len() <= 256 && !v.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn validate_usage_value(val: &Value, complete: bool) -> bool {
    if val.is_null() {
        return !complete;
    }
    let Some(obj) = val.as_object() else {
        return false;
    };
    fn walk(item: &Value, depth: usize) -> bool {
        if depth > 8 {
            return false;
        }
        match item {
            Value::Null | Value::String(_) | Value::Bool(_) => true,
            Value::Number(n) => n.as_u64().is_some(),
            Value::Array(arr) => arr.iter().all(|c| walk(c, depth + 1)),
            Value::Object(map) => map.iter().all(|(k, c)| {
                !matches!(k.as_str(), "__proto__" | "constructor" | "prototype")
                    && walk(c, depth + 1)
            }),
        }
    }
    if !walk(val, 0) {
        return false;
    }
    for key in [
        "input_tokens",
        "output_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ] {
        if let Some(v) = obj.get(key) {
            if v.as_u64().is_none() {
                return false;
            }
        }
    }
    if complete {
        obj.get("input_tokens").and_then(Value::as_u64).is_some()
            && obj.get("output_tokens").and_then(Value::as_u64).is_some()
    } else {
        true
    }
}

pub fn token_usage_from_value(val: &Value) -> TokenUsage {
    let Some(obj) = val.as_object() else {
        return TokenUsage::default();
    };
    TokenUsage {
        input_tokens: obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
        output_tokens: obj
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_input_tokens: obj
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_creation_input_tokens: obj
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
    }
}

pub fn merge_usage_values(base: Option<&Value>, next: Option<&Value>) -> Option<Value> {
    match (base, next) {
        (None, None) => None,
        (Some(b), None) => Some(b.clone()),
        (None, Some(n)) => Some(n.clone()),
        (Some(Value::Object(b)), Some(Value::Object(n))) => {
            let mut out = b.clone();
            for (k, v) in n {
                if !v.is_null() {
                    out.insert(k.clone(), v.clone());
                }
            }
            Some(Value::Object(out))
        }
        (Some(_), Some(n)) => Some(n.clone()),
    }
}

pub fn merge_authoritative_usage(
    observed: Option<&Value>,
    authoritative: Option<&Value>,
) -> Option<Value> {
    let Some(auth) = authoritative.and_then(Value::as_object) else {
        return observed.cloned();
    };
    let Some(obs) = observed.and_then(Value::as_object) else {
        return Some(Value::Object(auth.clone()));
    };
    let need_cache_breakdown = auth.get("cache_creation").is_none_or(Value::is_null)
        && obs.get("cache_creation").is_some_and(Value::is_object);
    let need_iterations = auth
        .get("iterations")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
        && obs
            .get("iterations")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
    if !need_cache_breakdown && !need_iterations {
        return Some(Value::Object(auth.clone()));
    }
    let mut out = auth.clone();
    if need_cache_breakdown {
        if let Some(cc) = obs.get("cache_creation") {
            out.insert("cache_creation".to_owned(), cc.clone());
        }
    }
    if need_iterations {
        if let Some(iters) = obs.get("iterations") {
            out.insert("iterations".to_owned(), iters.clone());
        }
    }
    Some(Value::Object(out))
}

fn handoff_err(code: &'static str, msg: impl Into<String>) -> ProtoError {
    ProtoError::NativeHandoff {
        code,
        message: msg.into(),
        status: 502,
    }
}

/// Validate a raw `kin_provider_result` JSON object (schema v1 or v2).
pub fn parse_provider_result(value: &Value) -> Result<Map<String, Value>, ProtoError> {
    let Some(obj) = value.as_object() else {
        return Err(handoff_err(
            "native_handoff_invalid",
            "Invalid native provider result metadata",
        ));
    };
    if obj.get("type").and_then(Value::as_str) != Some("kin_provider_result") {
        return Err(handoff_err(
            "native_handoff_invalid",
            "Invalid native provider result type",
        ));
    }
    for forbidden in ["__proto__", "constructor", "prototype"] {
        if obj.contains_key(forbidden) {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Forbidden prototype key in provider result",
            ));
        }
    }

    let schema_ver = match obj.get("schema_version") {
        None | Some(Value::Null) => 1u64,
        Some(v) => match v.as_u64() {
            Some(1) => 1,
            Some(2) => 2,
            _ => {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Unsupported provider result schema_version",
                ));
            }
        },
    };
    let v2 = schema_ver == 2;
    let provider_complete = if v2 {
        match obj.get("provider_complete").and_then(Value::as_bool) {
            Some(b) => b,
            None => {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "provider_complete boolean required for v2",
                ));
            }
        }
    } else {
        false
    };
    let usage_complete = match obj.get("usage_complete").and_then(Value::as_bool) {
        Some(b) => b,
        None => {
            return Err(handoff_err(
                "native_handoff_invalid",
                "usage_complete boolean required",
            ));
        }
    };
    let usage_val = obj.get("usage").unwrap_or(&Value::Null);
    if !validate_usage_value(usage_val, usage_complete) {
        return Err(handoff_err(
            "native_handoff_invalid",
            "Invalid native provider usage",
        ));
    }

    let has_error = obj.get("error").is_some_and(|v| !v.is_null());
    let complete = if v2 {
        provider_complete && !has_error
    } else {
        usage_complete
    };

    let msg_id = obj.get("message_id").filter(|v| !v.is_null());
    let model = obj.get("model").filter(|v| !v.is_null());
    let stop_reason = obj.get("stop_reason").filter(|v| !v.is_null());

    if complete {
        let id_ok = msg_id
            .and_then(Value::as_str)
            .is_some_and(|s| MSG_ID_RE.is_match(s));
        let model_ok = model.and_then(Value::as_str).is_some_and(is_valid_identity);
        let stop_ok = stop_reason
            .and_then(Value::as_str)
            .is_some_and(|s| VALID_STOPS.contains(&s));
        if !id_ok || !model_ok || !stop_ok {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid native provider identity, stop reason or usage",
            ));
        }
    } else {
        if let Some(v) = msg_id {
            if !v.as_str().is_some_and(|s| MSG_ID_RE.is_match(s)) {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Invalid message_id format",
                ));
            }
        }
        if let Some(v) = model {
            if !v.as_str().is_some_and(is_valid_identity) {
                return Err(handoff_err("native_handoff_invalid", "Invalid model id"));
            }
        }
        if let Some(v) = stop_reason {
            if !v.as_str().is_some_and(|s| VALID_STOPS.contains(&s)) {
                return Err(handoff_err("native_handoff_invalid", "Invalid stop_reason"));
            }
        }
    }

    if let Some(v) = obj.get("stop_sequence").filter(|v| !v.is_null()) {
        if !v.is_string() {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid stop_sequence",
            ));
        }
    }
    if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
        let valid_err = err.as_object().is_some_and(|e| {
            e.get("type")
                .and_then(Value::as_str)
                .is_some_and(is_valid_identity)
                && e.get("message").is_some_and(Value::is_string)
        });
        if !valid_err {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid provider error payload",
            ));
        }
    }
    for key in ["http_status", "public_status"] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            let ok = v.as_u64().is_some_and(|s| (100..=599).contains(&s));
            if !ok {
                return Err(handoff_err("native_handoff_invalid", "Invalid status code"));
            }
        }
    }
    for key in ["handoff_complete", "delivery_complete", "response_valid"] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            if !v.is_boolean() {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Invalid boolean flag in provider result",
                ));
            }
        }
    }
    for key in [
        "request_id",
        "source",
        "run_id",
        "turn_id",
        "execution_mode",
    ] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            if !v.as_str().is_some_and(is_valid_identity) {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Invalid identity field in provider result",
                ));
            }
        }
    }
    if let Some(v) = obj.get("attempt_id").filter(|v| !v.is_null()) {
        if v.as_u64().is_none() {
            return Err(handoff_err("native_handoff_invalid", "Invalid attempt_id"));
        }
    }

    if v2 {
        return Ok(obj.clone());
    }

    let mut result = Map::new();
    result.insert(
        "type".to_owned(),
        Value::String("kin_provider_result".to_owned()),
    );
    result.insert(
        "message_id".to_owned(),
        obj.get("message_id").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "model".to_owned(),
        obj.get("model").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "stop_reason".to_owned(),
        obj.get("stop_reason").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "stop_sequence".to_owned(),
        obj.get("stop_sequence").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "usage".to_owned(),
        obj.get("usage").cloned().unwrap_or(Value::Null),
    );
    result.insert("usage_complete".to_owned(), Value::Bool(usage_complete));
    for key in [
        "stop_details",
        "error",
        "http_status",
        "request_id",
        "run_id",
        "turn_id",
        "attempt_id",
    ] {
        if let Some(v) = obj.get(key) {
            result.insert(key.to_owned(), v.clone());
        }
    }
    Ok(result)
}

fn merge_provider_result(
    previous: Option<Map<String, Value>>,
    next: Map<String, Value>,
) -> Result<Map<String, Value>, ProtoError> {
    let Some(prev) = previous else {
        return Ok(next);
    };
    let prev_v2 = prev.get("schema_version").and_then(Value::as_u64) == Some(2);
    let next_v2 = next.get("schema_version").and_then(Value::as_u64) == Some(2);
    if !prev_v2 || !next_v2 {
        if prev == next {
            return Ok(prev);
        }
        return Err(handoff_err(
            "native_handoff_conflict",
            "Conflicting native provider result metadata",
        ));
    }

    let mut merged = prev.clone();
    for (key, value) in &next {
        let prev_val = prev.get(key);
        if value.is_null() && prev_val.is_some_and(|v| !v.is_null()) {
            continue;
        }
        if prev_val.is_none_or(Value::is_null) || prev_val == Some(value) {
            merged.insert(key.clone(), value.clone());
            continue;
        }
        let advanced = (matches!(
            key.as_str(),
            "provider_complete" | "usage_complete" | "handoff_complete" | "delivery_complete"
        ) && prev_val == Some(&Value::Bool(false))
            && value == &Value::Bool(true))
            || (key == "response_valid" && value == &Value::Bool(false))
            || (key == "usage"
                && prev.get("usage_complete") != Some(&Value::Bool(true))
                && validate_usage_value(
                    value,
                    next.get("usage_complete") == Some(&Value::Bool(true)),
                ))
            || (key == "public_status"
                && next.get("delivery_error").and_then(|d| d.get("status")) == Some(value));
        if !advanced {
            return Err(handoff_err(
                "native_handoff_conflict",
                "Conflicting native provider result metadata",
            ));
        }
        if key == "usage" {
            if let Some(combined) = merge_usage_values(prev.get("usage"), Some(value)) {
                merged.insert(key.clone(), combined);
            }
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    Ok(merged)
}

/// Authenticated per-response state for `native_handoff_v1` / `provider_result_v2`.
#[derive(Clone, Debug)]
pub struct NativeHandoffState {
    pub native_handoff: bool,
    pub strict_passthrough: bool,
    provider_result: Option<Map<String, Value>>,
    result_index: Option<Map<String, Value>>,
    failure: Option<(&'static str, String)>,
    observed_usage: Option<Value>,
    observed_model: Option<CompactString>,
    observed_stop: Option<CompactString>,
    observed_error: Option<Value>,
    message_ids: HashSet<String>,
    models: HashSet<String>,
    stops: HashSet<String>,
    stop_sequences: HashSet<String>,
}

impl NativeHandoffState {
    pub fn new(native_handoff: bool, strict_passthrough: bool) -> Self {
        Self {
            native_handoff,
            strict_passthrough,
            provider_result: None,
            result_index: None,
            failure: None,
            observed_usage: None,
            observed_model: None,
            observed_stop: None,
            observed_error: None,
            message_ids: HashSet::new(),
            models: HashSet::new(),
            stops: HashSet::new(),
            stop_sequences: HashSet::new(),
        }
    }

    pub fn provider_result(&self) -> Option<&Map<String, Value>> {
        if self.failure.is_some() {
            None
        } else {
            self.provider_result.as_ref()
        }
    }

    pub fn failure(&self) -> Option<(&'static str, &str)> {
        self.failure.as_ref().map(|(c, m)| (*c, m.as_str()))
    }

    pub fn authoritative_usage_value(&self) -> Option<Value> {
        let validated = self.provider_result();
        if !self.native_handoff {
            return validated
                .and_then(|pr| pr.get("usage"))
                .cloned()
                .or_else(|| self.observed_usage.clone());
        }
        let usage_complete = validated
            .and_then(|pr| pr.get("usage_complete"))
            .and_then(Value::as_bool)
            == Some(true);
        if usage_complete {
            merge_authoritative_usage(
                self.observed_usage.as_ref(),
                validated.and_then(|pr| pr.get("usage")),
            )
        } else {
            merge_usage_values(
                self.observed_usage.as_ref(),
                validated.and_then(|pr| pr.get("usage")),
            )
        }
    }

    pub fn authoritative_usage(&self) -> TokenUsage {
        self.authoritative_usage_value()
            .as_ref()
            .map(token_usage_from_value)
            .unwrap_or_default()
    }

    pub fn authoritative_model(&self) -> Option<CompactString> {
        self.provider_result()
            .and_then(|pr| pr.get("model"))
            .and_then(Value::as_str)
            .map(CompactString::from)
            .or_else(|| self.observed_model.clone())
    }

    pub fn authoritative_stop_reason(&self) -> Option<CompactString> {
        self.provider_result()
            .and_then(|pr| pr.get("stop_reason"))
            .and_then(Value::as_str)
            .map(CompactString::from)
            .or_else(|| self.observed_stop.clone())
    }

    pub fn error_body(&self) -> Option<Value> {
        if self.failure.is_none() && self.native_handoff {
            if let Some(pr) = self.provider_result.as_ref() {
                let is_v2 = pr.get("schema_version").and_then(Value::as_u64) == Some(2);
                if (!is_v2 || self.strict_passthrough)
                    && pr.get("error").is_some_and(|v| !v.is_null())
                {
                    let mut out = Map::new();
                    out.insert("type".to_owned(), Value::String("error".to_owned()));
                    out.insert("error".to_owned(), pr.get("error").unwrap().clone());
                    if let Some(req_id) = pr.get("request_id").and_then(Value::as_str) {
                        out.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
                    }
                    return Some(Value::Object(out));
                }
            }
        }
        if let Some(ref err) = self.observed_error {
            return Some(err.clone());
        }
        if self.failure.is_none() && self.native_handoff {
            if let Some(pr) = self.provider_result.as_ref() {
                if pr.get("error").is_some_and(|v| !v.is_null()) {
                    let mut out = Map::new();
                    out.insert("type".to_owned(), Value::String("error".to_owned()));
                    out.insert(
                        "error".to_owned(),
                        serde_json::json!({
                            "type": "api_error",
                            "code": "native_handoff_incomplete",
                            "message": "Provider request failed without a public error projection"
                        }),
                    );
                    if let Some(req_id) = pr.get("request_id").and_then(Value::as_str) {
                        out.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
                    }
                    return Some(Value::Object(out));
                }
            }
        }
        None
    }

    pub fn observe_error(&mut self, body: &Value) {
        if body.get("type").and_then(Value::as_str) == Some("error") {
            self.observed_error = Some(body.clone());
        } else if let Some(err) = body.get("error").filter(|v| !v.is_null()) {
            let mut out = Map::new();
            out.insert("type".to_owned(), Value::String("error".to_owned()));
            out.insert("error".to_owned(), err.clone());
            if let Some(req_id) = body.get("request_id").and_then(Value::as_str) {
                out.insert("request_id".to_owned(), Value::String(req_id.to_owned()));
            }
            self.observed_error = Some(Value::Object(out));
        }
    }

    pub fn observe_result(&mut self, value: &Value) {
        match parse_provider_result(value) {
            Ok(next) => {
                let replace_attempt = !self.native_handoff
                    && self.provider_result.as_ref().is_some_and(|prev| {
                        match (
                            prev.get("attempt_id").and_then(Value::as_u64),
                            next.get("attempt_id").and_then(Value::as_u64),
                        ) {
                            (Some(p), Some(n)) => {
                                n > p
                                    && next.get("run_id") == prev.get("run_id")
                                    && next.get("turn_id") == prev.get("turn_id")
                            }
                            _ => false,
                        }
                    });
                if replace_attempt {
                    self.provider_result = Some(next);
                    self.result_index = None;
                } else {
                    match merge_provider_result(self.provider_result.take(), next) {
                        Ok(merged) => self.provider_result = Some(merged),
                        Err(ProtoError::NativeHandoff { code, message, .. }) => {
                            if self.failure.is_none() {
                                self.failure = Some((code, message));
                            }
                            return;
                        }
                        Err(e) => {
                            if self.failure.is_none() {
                                self.failure = Some(("native_handoff_invalid", e.to_string()));
                            }
                            return;
                        }
                    }
                }
                if let Err(ProtoError::NativeHandoff { code, message, .. }) = self.check_identity()
                {
                    if self.failure.is_none() {
                        self.failure = Some((code, message));
                    }
                }
            }
            Err(ProtoError::NativeHandoff { code, message, .. }) => {
                if self.failure.is_none() {
                    self.failure = Some((code, message));
                }
            }
            Err(e) => {
                if self.failure.is_none() {
                    self.failure = Some(("native_handoff_invalid", e.to_string()));
                }
            }
        }
    }

    pub fn observe_header_value(&mut self, raw: &str) {
        if raw.len() > MAX_METADATA_BYTES {
            if self.failure.is_none() {
                self.failure = Some((
                    "native_handoff_invalid",
                    "Invalid provider result index".to_owned(),
                ));
            }
            return;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
            if self.failure.is_none() {
                self.failure = Some((
                    "native_handoff_invalid",
                    "Invalid provider result index".to_owned(),
                ));
            }
            return;
        };
        if parsed.get("schema_version").and_then(Value::as_u64) != Some(2) {
            self.observe_result(&parsed);
            return;
        }
        let Some(obj) = parsed.as_object() else {
            if self.failure.is_none() {
                self.failure = Some((
                    "native_handoff_invalid",
                    "Invalid provider result index".to_owned(),
                ));
            }
            return;
        };
        if let Err(ProtoError::NativeHandoff { code, message, .. }) =
            validate_provider_result_v2_index(obj)
        {
            if self.failure.is_none() {
                self.failure = Some((code, message));
            }
            return;
        }
        if obj.get("summary_truncated").and_then(Value::as_bool) == Some(true) {
            return;
        }
        if let Some(ref mut prev_idx) = self.result_index {
            for key in [
                "run_id",
                "turn_id",
                "attempt_id",
                "message_id",
                "model",
                "stop_reason",
                "http_status",
            ] {
                if let (Some(iv), Some(nv)) = (prev_idx.get(key), obj.get(key)) {
                    if !iv.is_null() && !nv.is_null() && iv != nv {
                        if self.failure.is_none() {
                            self.failure = Some((
                                "native_handoff_conflict",
                                "Conflicting provider result index metadata".to_owned(),
                            ));
                        }
                        return;
                    }
                }
            }
            for (k, v) in obj {
                if !v.is_null() {
                    prev_idx.insert(k.clone(), v.clone());
                }
            }
        } else {
            self.result_index = Some(obj.clone());
        }
        if let Err(ProtoError::NativeHandoff { code, message, .. }) = self.check_identity() {
            if self.failure.is_none() {
                self.failure = Some((code, message));
            }
        }
    }

    pub fn observe_message_fields(
        &mut self,
        id: Option<&str>,
        model: Option<&str>,
        stop_reason: Option<&str>,
        stop_sequence: Option<&str>,
        usage: Option<&Value>,
    ) {
        if let Some(id) = id {
            self.message_ids.insert(id.to_owned());
        }
        if let Some(model) = model {
            self.models.insert(model.to_owned());
            if is_valid_identity(model) {
                self.observed_model = Some(CompactString::from(model));
            }
        }
        if let Some(stop) = stop_reason {
            self.stops.insert(stop.to_owned());
            if VALID_STOPS.contains(&stop) {
                self.observed_stop = Some(CompactString::from(stop));
            }
        }
        if let Some(seq) = stop_sequence {
            self.stop_sequences.insert(seq.to_owned());
        }
        if let Some(u) = usage {
            if !u.is_null() {
                if validate_usage_value(u, false) {
                    self.observed_usage = merge_usage_values(self.observed_usage.as_ref(), Some(u));
                } else if self.failure.is_none() {
                    self.failure = Some((
                        "native_handoff_invalid",
                        "Invalid observed native usage".to_owned(),
                    ));
                }
            }
        }
        if let Err(ProtoError::NativeHandoff { code, message, .. }) = self.check_identity() {
            if self.failure.is_none() {
                self.failure = Some((code, message));
            }
        }
    }

    fn check_identity(&self) -> Result<(), ProtoError> {
        let Some(ref pr) = self.provider_result else {
            return Ok(());
        };
        if let Some(ref idx) = self.result_index {
            for key in [
                "run_id",
                "turn_id",
                "attempt_id",
                "message_id",
                "model",
                "stop_reason",
                "http_status",
            ] {
                if let (Some(iv), Some(pv)) = (idx.get(key), pr.get(key)) {
                    if !iv.is_null() && !pv.is_null() && iv != pv {
                        return Err(handoff_err(
                            "native_handoff_conflict",
                            "Provider result index conflicts with the complete facts",
                        ));
                    }
                }
            }
        }
        if !self.native_handoff {
            return Ok(());
        }
        if let Some(pr_id) = pr.get("message_id").and_then(Value::as_str) {
            if self.message_ids.iter().any(|id| id != pr_id) {
                return Err(handoff_err(
                    "native_handoff_conflict",
                    "Native provider result message_id conflicts with delivered message",
                ));
            }
        }
        if let Some(pr_model) = pr.get("model").and_then(Value::as_str) {
            if self.models.iter().any(|m| m != pr_model) {
                return Err(handoff_err(
                    "native_handoff_conflict",
                    "Native provider result model conflicts with delivered message",
                ));
            }
        }
        if let Some(pr_stop) = pr.get("stop_reason").and_then(Value::as_str) {
            if self.stops.iter().any(|s| s != pr_stop) {
                return Err(handoff_err(
                    "native_handoff_conflict",
                    "Native provider result stop_reason conflicts with delivered message",
                ));
            }
        }
        if !self.stop_sequences.is_empty() {
            let pr_seq = pr.get("stop_sequence").and_then(Value::as_str);
            if self
                .stop_sequences
                .iter()
                .any(|s| Some(s.as_str()) != pr_seq)
            {
                return Err(handoff_err(
                    "native_handoff_conflict",
                    "Native provider result stop_sequence conflicts with delivered message",
                ));
            }
        }
        Ok(())
    }

    /// Validate final native handoff completion (including v2 `handoff_complete`
    /// and tool batch acceptance).
    pub fn validate_stream_completion(
        &self,
        saw_message_stop: bool,
        has_tool_blocks: bool,
        all_tool_inputs_valid: bool,
        has_open_blocks: bool,
    ) -> Result<bool, ProtoError> {
        if let Some((code, ref msg)) = self.failure {
            return Err(handoff_err(code, msg.clone()));
        }
        if !self.native_handoff {
            return Ok(saw_message_stop);
        }
        let Some(ref pr) = self.provider_result else {
            return Err(handoff_err(
                "native_handoff_missing",
                "Native provider result metadata is missing",
            ));
        };
        let is_v2 = pr.get("schema_version").and_then(Value::as_u64) == Some(2);
        let complete = if is_v2 {
            pr.get("provider_complete").and_then(Value::as_bool) == Some(true)
        } else {
            pr.get("usage_complete").and_then(Value::as_bool) == Some(true)
        };
        if !complete
            || pr.get("response_valid") == Some(&Value::Bool(false))
            || pr.get("delivery_error").is_some_and(|v| !v.is_null())
        {
            return Ok(false);
        }
        if !saw_message_stop {
            return Err(handoff_err(
                "native_handoff_incomplete",
                "Native provider response ended before its message terminal",
            ));
        }
        let stop = pr.get("stop_reason").and_then(Value::as_str).unwrap_or("");
        if stop == "tool_use" {
            if !has_tool_blocks {
                return Err(handoff_err(
                    "native_handoff_conflict",
                    "Native tool_use stop has no complete tool batch",
                ));
            }
            if is_v2 && pr.get("handoff_complete") != Some(&Value::Bool(true)) {
                return Err(handoff_err(
                    "native_handoff_incomplete",
                    "Native tool callback reconciliation is incomplete",
                ));
            }
            if has_open_blocks {
                return Err(handoff_err(
                    "native_handoff_incomplete",
                    "Native tool batch is incomplete",
                ));
            }
            if !all_tool_inputs_valid {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Native tool arguments are not a complete JSON object",
                ));
            }
        }
        Ok(true)
    }
}

fn validate_provider_result_v2_index(obj: &Map<String, Value>) -> Result<(), ProtoError> {
    for forbidden in ["__proto__", "constructor", "prototype"] {
        if obj.contains_key(forbidden) {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Forbidden prototype key in provider result index",
            ));
        }
    }
    if let Some(t) = obj.get("type").filter(|v| !v.is_null()) {
        if t.as_str() != Some("kin_provider_result") {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid provider result index type",
            ));
        }
    }
    if let Some(st) = obj.get("summary_truncated").filter(|v| !v.is_null()) {
        if !st.is_boolean() {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid summary_truncated flag in provider result index",
            ));
        }
    }
    if let Some(v) = obj.get("message_id").filter(|v| !v.is_null()) {
        if !v.as_str().is_some_and(|s| MSG_ID_RE.is_match(s)) {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid message_id in provider result index",
            ));
        }
    }
    for key in [
        "model",
        "request_id",
        "source",
        "run_id",
        "turn_id",
        "execution_mode",
    ] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            if !v.as_str().is_some_and(is_valid_identity) {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Invalid identity field in provider result index",
                ));
            }
        }
    }
    if let Some(v) = obj.get("stop_reason").filter(|v| !v.is_null()) {
        if !v.as_str().is_some_and(|s| VALID_STOPS.contains(&s)) {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid stop_reason in provider result index",
            ));
        }
    }
    if let Some(v) = obj.get("attempt_id").filter(|v| !v.is_null()) {
        if v.as_u64().is_none() {
            return Err(handoff_err(
                "native_handoff_invalid",
                "Invalid attempt_id in provider result index",
            ));
        }
    }
    for key in ["http_status", "public_status"] {
        if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
            if !v.as_u64().is_some_and(|s| (100..=599).contains(&s)) {
                return Err(handoff_err(
                    "native_handoff_invalid",
                    "Invalid status code in provider result index",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compaction_stop_requires_a_valid_complete_handoff() {
        let mut value = json!({
            "type":"kin_provider_result", "schema_version":2, "provider_complete":true,
            "message_id":"msg_compact", "model":"claude-sonnet-4-6", "stop_reason":"compaction",
            "usage_complete":true, "usage":{"input_tokens":120,"output_tokens":7}
        });
        let mut state = NativeHandoffState::new(true, false);
        state.observe_result(&value);
        assert_eq!(
            state.authoritative_stop_reason().as_deref(),
            Some("compaction")
        );
        assert!(
            state
                .validate_stream_completion(true, false, true, false)
                .unwrap()
        );
        assert!(
            state
                .validate_stream_completion(false, false, true, false)
                .is_err()
        );
        value["stop_reason"] = json!("unexpected_stop");
        assert!(parse_provider_result(&value).is_err());
    }

    #[test]
    fn v2_result_index_rejects_invalid_fields_and_conflicting_duplicate_headers() {
        let mut bad_proto = NativeHandoffState::new(true, false);
        bad_proto.observe_header_value(r#"{"schema_version":2,"__proto__":{}}"#);
        assert_eq!(
            bad_proto.failure().map(|(c, _)| c),
            Some("native_handoff_invalid")
        );

        let mut bad_msg = NativeHandoffState::new(true, false);
        bad_msg.observe_header_value(
            r#"{"schema_version":2,"type":"kin_provider_result","message_id":"not_a_msg"}"#,
        );
        assert_eq!(
            bad_msg.failure().map(|(c, _)| c),
            Some("native_handoff_invalid")
        );

        let mut conflict = NativeHandoffState::new(true, false);
        conflict.observe_header_value(
            r#"{"schema_version":2,"type":"kin_provider_result","message_id":"msg_first1"}"#,
        );
        assert!(conflict.failure().is_none());
        conflict.observe_header_value(
            r#"{"schema_version":2,"type":"kin_provider_result","message_id":"msg_second2"}"#,
        );
        assert_eq!(
            conflict.failure().map(|(c, _)| c),
            Some("native_handoff_conflict")
        );
    }

    #[test]
    fn v2_incomplete_error_body_preserves_request_id() {
        let mut state = NativeHandoffState::new(true, false);
        state.observe_result(&json!({
            "type": "kin_provider_result",
            "schema_version": 2,
            "provider_complete": false,
            "usage_complete": false,
            "request_id": "req_v2_incomplete_1",
            "error": {
                "type": "api_error",
                "message": "internal slot error"
            }
        }));
        let body = state.error_body().expect("error body projected");
        assert_eq!(
            body.get("request_id").and_then(Value::as_str),
            Some("req_v2_incomplete_1")
        );
        assert_eq!(
            body.pointer("/error/code").and_then(Value::as_str),
            Some("native_handoff_incomplete")
        );
    }
}
