use std::sync::Arc;

use vm2_jscompat::json::{Object, Value};

use crate::config::GateConfig;
use crate::decision::to_gate_decision;
use crate::request::{ClassifierPurpose, GateRequest};
use crate::run::GateOutcome;

pub const CLIENT_POOL_BUSY_MESSAGE: &str = "号池负载过高，稍后再试";

#[derive(Clone, Debug)]
pub struct GeminiPreDispatchInput {
    pub inbound: Value,
    pub target_model: String,
    pub headers: Value,
    pub request_id: String,
    pub zero_inject: bool,
}

/// Inject `target_model` only when client body is a plain object without a truthy `model`.
pub fn gemini_gate_request(i: GeminiPreDispatchInput) -> GateRequest {
    let body = match &i.inbound {
        Value::Object(o)
            if !i.target_model.is_empty() && !o.get("model").is_some_and(Value::truthy) =>
        {
            let mut copy = o.clone();
            copy.set("model", Value::str(&i.target_model));
            Some(Value::Object(copy))
        }
        _ => None,
    };
    let mut req = GateRequest::new(i.inbound, i.request_id);
    req.body = body;
    req.headers = Some(i.headers);
    req.official = false;
    req.classifier = ClassifierPurpose::None;
    req.zero_inject = i.zero_inject;
    req.account = None;
    // `bypass_trusted` pools are not exempted on Gemini pre-dispatch.
    req.trusted_pool = false;
    req.refusal_fp = None;
    req.repo_present = true;
    req
}

#[derive(Clone, Debug)]
pub struct PreDispatch {
    pub outcome: GateOutcome,
    pub gate_decision: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClientBlockError {
    pub status: u16,
    pub r#type: Value,
    pub code: Value,
    pub message: Value,
    pub details: Option<Value>,
    pub request_id: Option<Value>,
    pub body: Value,
}

impl ClientBlockError {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("status", Value::Number(f64::from(self.status)));
        o.set("type", self.r#type.clone());
        o.set("code", self.code.clone());
        o.set("message", self.message.clone());
        if let Some(d) = &self.details {
            o.set("details", d.clone());
        }
        if let Some(r) = &self.request_id {
            o.set("requestId", r.clone());
        }
        o.set("body", self.body.clone());
        Value::Object(o)
    }
}

fn js_number(v: Option<&Value>) -> f64 {
    v.map_or(f64::NAN, vm2_jscompat::json::to_number)
}

fn num_or(v: Option<&Value>, fallback: impl FnOnce() -> f64) -> f64 {
    let n = js_number(v);
    if n == 0.0 || n.is_nan() {
        fallback()
    } else {
        n
    }
}

fn or_str(v: Option<&Value>, fallback: &str) -> Value {
    v.filter(|x| x.truthy())
        .cloned()
        .unwrap_or_else(|| Value::str(fallback))
}

fn has_keys(v: &Value) -> bool {
    match v {
        Value::Object(o) => !o.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

fn policy_overload_error(request_id: Option<&Value>) -> (u16, Value) {
    let mut err = Object::new();
    err.set("type", Value::str("overloaded_error"));
    err.set("code", Value::str("pool_overloaded"));
    err.set("message", Value::str(CLIENT_POOL_BUSY_MESSAGE));
    if let Some(r) = request_id.filter(|r| r.truthy()) {
        err.set("request_id", r.clone());
    }
    let mut body = Object::new();
    body.set("error", Value::Object(err));
    (429, Value::Object(body))
}

pub fn client_block_error_of(decision: &Value) -> ClientBlockError {
    let error = decision.get("error");
    let err = error
        .and_then(|e| e.get("body"))
        .and_then(|b| b.get("error"))
        .filter(|e| e.is_object_like());
    if let Some(err) = err {
        let details = err.get("details").filter(|d| has_keys(d)).cloned();
        let status = num_or(error.and_then(|e| e.get("status")), || {
            num_or(decision.get("status"), || 400.0)
        });
        return ClientBlockError {
            status: status as u16,
            r#type: or_str(err.get("type"), "api_error"),
            code: or_str(err.get("code"), "api_error"),
            message: or_str(err.get("message"), CLIENT_POOL_BUSY_MESSAGE),
            details,
            request_id: err.get("request_id").filter(|r| r.truthy()).cloned(),
            body: error
                .and_then(|e| e.get("body"))
                .cloned()
                .unwrap_or(Value::Null),
        };
    }
    let (status, body) = policy_overload_error(decision.get("audit_id"));
    let e = body.get("error").cloned().unwrap_or(Value::Null);
    ClientBlockError {
        status,
        r#type: e.get("type").cloned().unwrap_or(Value::Null),
        code: e.get("code").cloned().unwrap_or(Value::Null),
        message: e.get("message").cloned().unwrap_or(Value::Null),
        details: None,
        request_id: e.get("request_id").filter(|r| r.truthy()).cloned(),
        body,
    }
}

impl PreDispatch {
    pub fn is_block(&self) -> bool {
        self.gate_decision
            .get_str("action")
            .is_some_and(|a| vm2_jscompat::string::eq_str(a, "block"))
    }

    pub fn client_block_error(&self) -> Option<ClientBlockError> {
        self.is_block()
            .then(|| client_block_error_of(&self.gate_decision))
    }

    pub fn retry_after(&self) -> Option<Value> {
        self.gate_decision
            .get("retry_after_sec")
            .filter(|v| v.truthy())
            .or_else(|| {
                self.gate_decision
                    .get("error")
                    .and_then(|e| e.get("retryAfterSec"))
                    .filter(|v| v.truthy())
            })
            .cloned()
    }
}

pub async fn run_unified_pre_dispatch(
    gate: &dyn crate::ReviewGate,
    cfg: &Arc<GateConfig>,
    req: GateRequest,
    backend: &str,
) -> PreDispatch {
    let request_id = req.request_id.clone();
    let outcome = gate.review(cfg, &Arc::new(req)).await;
    let gate_decision = to_gate_decision(&outcome.decision, &request_id, backend);
    PreDispatch {
        outcome,
        gate_decision,
    }
}
