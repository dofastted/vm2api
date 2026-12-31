use vm2_jscompat::json::Value;
use vm2_risk::gate::RequestView;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClassifierPurpose {
    #[default]
    None,
    AutoModeClassifier,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Guards {
    pub population: bool,
    pub capture: bool,
}

#[derive(Clone, Debug)]
pub struct GateRequest {
    pub inbound: Value,
    pub body: Option<Value>,
    pub policy_body: Option<Value>,
    pub headers: Option<Value>,
    pub official: bool,
    pub classifier: ClassifierPurpose,
    pub zero_inject: bool,
    pub request_id: String,
    /// Scheduled account; without one, nothing is in review scope.
    pub account: Option<Value>,
    pub trusted_pool: bool,
    /// Confirmed by the gateway against the authenticated key, never client input.
    pub jev_only_exempt: bool,
    pub refusal_fp: Option<String>,
    pub repo_present: bool,
    pub guards: Guards,
}

impl GateRequest {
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
            trusted_pool: false,
            jev_only_exempt: false,
            refusal_fp: None,
            repo_present: true,
            guards: Guards::default(),
        }
    }

    pub fn body(&self) -> &Value {
        self.body.as_ref().unwrap_or(&self.inbound)
    }

    pub fn view(&self) -> RequestView<'_> {
        RequestView {
            inbound: &self.inbound,
            body: self.body.as_ref(),
            headers: self.headers.as_ref(),
        }
    }

    pub fn policy_source(&self) -> &Value {
        self.policy_body.as_ref().unwrap_or(&self.inbound)
    }

    pub fn strike_source(&self) -> Option<&Value> {
        Some(self.policy_body.as_ref().unwrap_or(&self.inbound))
    }
}
