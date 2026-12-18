//! protocol/unified-pre-dispatch.mjs `runUnifiedPreDispatch` (:221) as the Gemini public route
//! calls it (gemini/routes.mjs:8284-8313), over the one review implementation of this crate
//! ([`crate::Gate`] = `runProtocolIntercept`), plus `toGateDecision` (:163, [`to_gate_decision`])
//! and `clientBlockErrorOf` (:37, [`client_block_error_of`]).
//!
//! What `runUnifiedPreDispatch` really does in 2.0.148.2 (see DIFFERENCES.md D15): it resolves
//! the JEV config (`readRuntimeJevConfig(settings)`), the refusal policy and the risk repositories
//! from the same settings / tables the Claude gate reads, then calls `runProtocolIntercept` with
//! a context of which the gate reads only `inbound`, `body`, `headers`, `official` (false),
//! `classifier` (null), `zeroInject`, `distillRules`, `policy`, `jev`, `repo`, `devices`,
//! `requestId`, `account` (null) and `scopeMatched` (false). Everything that makes the Gemini call
//! look different from a Claude review — `channel: 'gemini'`, the derived `enforceHardAndJev:
//! true` / `skipDistill: false`, `preDispatch`, `jevProfile`, `backend`, `openaiPlatform: false`,
//! `identity`, `sessions`, `candidateAccounts`, `bodyCtx`, `interceptSession`, `mandatoryOnly`,
//! `skipMandatory` — is passed but never read. In particular:
//!
//! - hard rules and JEV run exactly as configured (`hard_regex_enabled`, `jev.enabled`), they are
//!   not forced on; distill detection runs (not skipped); an `ag-gpt-*` model that the platform
//!   detector calls OpenAI still takes the `openai_platform_enabled` / scope skip;
//! - a pool with `jev_profile = bypass_trusted` is **not** trusted here (`trustedPool` is not
//!   passed), unlike the Claude route;
//! - no `refusalFp` and no `policyBody` are passed (the stored-refusal lookup computes its own
//!   fingerprint; the document is built from the client body);
//! - `cooldowns` is not passed, so `runProtocolIntercept` falls back to the default
//!   `PolicyDeviceCooldownsRepo` — the same table the risk backend reads;
//! - penalties follow `KIN_JEV_PENALTY` exactly as for Claude (off in production: a JEV or
//!   hard-rule finding only blocks; distill blocks and stored-refusal hits keep their counters).

use std::sync::Arc;

use vm2_jscompat::json::{Object, Value};

use crate::config::GateConfig;
use crate::decision::to_gate_decision;
use crate::request::{ClassifierPurpose, GateRequest};
use crate::run::GateOutcome;

/// errors.mjs:150 `CLIENT_POOL_BUSY_MESSAGE`.
pub const CLIENT_POOL_BUSY_MESSAGE: &str = "号池负载过高，稍后再试";

/// What the Gemini route hands `runUnifiedPreDispatch` (routes.mjs:8284-8308).
#[derive(Clone, Debug)]
pub struct GeminiPreDispatchInput {
    /// The client body as read (`inbound: body`).
    pub inbound: Value,
    /// `parsed.model` (the route's target model).
    pub target_model: String,
    /// `req.headers` (lower-case names).
    pub headers: Value,
    /// `activeLogCtx?.request_id || ''`.
    pub request_id: String,
    /// `resolveCragGeminiPromptPolicy(getRoutingConfig()).preset === 'zero'`.
    pub zero_inject: bool,
}

/// The `GateRequest` of a Gemini pre-dispatch review: `body` is `{ ...body, model: targetModel }`
/// when the client body is a plain object without a truthy `model` (Gemini-native bodies carry
/// the model in the path), else the same object as `inbound`; every other field keeps
/// `runProtocolIntercept`'s default because the route does not pass it.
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
    req.scope_matched = false;
    // `trustedPool` is not passed by runUnifiedPreDispatch (fork 1.5.106.2 wired it for the
    // Claude route only), so a bypass_trusted pool is still reviewed here.
    req.trusted_pool = false;
    req.refusal_fp = None;
    // resolveRiskRepos: `new RefusalGuardsRepo()` (null only when the database is closed).
    req.repo_present = true;
    req
}

/// The result of one pre-dispatch review.
#[derive(Clone, Debug)]
pub struct PreDispatch {
    pub outcome: GateOutcome,
    /// `toGateDecision(rawDecision, { requestId, backend })` without the `raw` back-reference.
    pub gate_decision: Value,
}

/// `clientBlockErrorOf(decision)`: what the client may see of a block.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientBlockError {
    pub status: u16,
    pub r#type: Value,
    pub code: Value,
    pub message: Value,
    /// `undefined` when the error has no non-empty `details` object.
    pub details: Option<Value>,
    pub request_id: Option<Value>,
    pub body: Value,
}

impl ClientBlockError {
    /// The JSON shape the goldens compare (`undefined` fields absent).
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

/// `Number(x) || fallback` (NaN and 0 fall through).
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

/// `Object.keys(x).length` for an object-like value (array indices count).
fn has_keys(v: &Value) -> bool {
    match v {
        Value::Object(o) => !o.is_empty(),
        Value::Array(a) => !a.is_empty(),
        _ => false,
    }
}

/// errors.mjs:443 `makePolicyOverloadError({ requestId, retryAfterSec })` (`{status, body}`).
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

/// unified-pre-dispatch.mjs:37 `clientBlockErrorOf(decision)` over a `toGateDecision` value.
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
    // The fallback: a disguised 429 (never reached by the gate, whose blocks always carry an
    // error body; kept for the `skipped` / `error` actions that toGateDecision also calls blocks).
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
    /// `gateDecision?.action === 'block'`.
    pub fn is_block(&self) -> bool {
        self.gate_decision
            .get_str("action")
            .is_some_and(|a| vm2_jscompat::string::eq_str(a, "block"))
    }

    /// `clientBlockErrorOf(gateDecision)` on a block.
    pub fn client_block_error(&self) -> Option<ClientBlockError> {
        self.is_block()
            .then(|| client_block_error_of(&self.gate_decision))
    }

    /// `gateDecision.retry_after_sec || gateDecision.error?.retryAfterSec` (routes.mjs:8327): the
    /// gate's error constructors never set either, so this is `None` for every gate decision.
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

/// `runUnifiedPreDispatch(input)` → `toGateDecision(..)`, through the one review gate.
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
