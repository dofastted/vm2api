//! The request as the gate sees it (the `ctx` of `runProtocolIntercept`).

use vm2_jscompat::json::Value;
use vm2_risk::gate::RequestView;

/// `classifyClaudeRequestPurpose(...)?.purpose` (only the auto-mode classifier changes the gate).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClassifierPurpose {
    #[default]
    None,
    AutoModeClassifier,
}

/// The module switches of the two hard guards (both off in Node since 2026-10-22).
#[derive(Clone, Copy, Debug, Default)]
pub struct Guards {
    pub population: bool,
    pub capture: bool,
}

/// One review request.
#[derive(Clone, Debug)]
pub struct GateRequest {
    /// The client body (`inbound`).
    pub inbound: Value,
    /// The converted body when it is a different object (`body`); `None` = `body = inbound`.
    pub body: Option<Value>,
    /// `policyBody` (`undefined` = `None`): the classifier/title copy reviewed instead of inbound.
    pub policy_body: Option<Value>,
    /// Lower-cased request headers as a JS object (device id comes from them).
    pub headers: Option<Value>,
    pub official: bool,
    pub classifier: ClassifierPurpose,
    pub zero_inject: bool,
    pub request_id: String,
    /// The scheduled account (`scopeAccountFromVm(...)`) when the scope waits for one.
    pub account: Option<Value>,
    pub scope_matched: bool,
    /// The key's pool is `bypass_trusted` (fork 1.5.106.2).
    pub trusted_pool: bool,
    /// `refusalFingerprint(body, inbound)` computed by the caller (`logBag.refusal_fingerprint`).
    pub refusal_fp: Option<String>,
    /// A refusal-guard repository is present (`repo && typeof repo.get === 'function'`).
    pub repo_present: bool,
    pub guards: Guards,
}

impl GateRequest {
    /// A request with Node's defaults (no body copy, no policy body, no account).
    pub fn new(inbound: Value, request_id: impl Into<String>) -> Self {
        GateRequest {
            inbound,
            body: None,
            policy_body: None,
            headers: None,
            official: false,
            classifier: ClassifierPurpose::None,
            zero_inject: false,
            request_id: request_id.into(),
            account: None,
            scope_matched: false,
            trusted_pool: false,
            refusal_fp: None,
            repo_present: true,
            guards: Guards::default(),
        }
    }

    /// `body ?? inbound`.
    pub fn body(&self) -> &Value {
        self.body.as_ref().unwrap_or(&self.inbound)
    }

    /// The risk-layer view (`{ inbound, body, headers }`).
    pub fn view(&self) -> RequestView<'_> {
        RequestView {
            inbound: &self.inbound,
            body: self.body.as_ref(),
            headers: self.headers.as_ref(),
        }
    }

    /// `policyBody === undefined ? inbound : policyBody`.
    pub fn policy_source(&self) -> &Value {
        self.policy_body.as_ref().unwrap_or(&self.inbound)
    }

    /// `policyBody !== undefined ? policyBody : inbound ?? body` (strike identity source).
    pub fn strike_source(&self) -> Option<&Value> {
        Some(self.policy_body.as_ref().unwrap_or(&self.inbound))
    }
}
