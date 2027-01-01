use gateway_store::vm2_risk_repo::policy_device_cooldowns::CooldownRecord;
use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, sha256_hex, slice_head, w};
use vm2_review::jev::strike::StrikeIdentity;
use vm2_review::jev::verdict::Verdict;
use vm2_risk::copy::{Disposition, ErrorResult};
use vm2_risk::gate::BlockShape;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Action {
    #[default]
    Pass,
    Block,
    Skipped,
    Error,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Pass => "pass",
            Action::Block => "block",
            Action::Skipped => "skipped",
            Action::Error => "error",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeJevPassContext {
    pub judge_request_id: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Decision {
    pub action: Action,
    pub kind: Option<String>,
    pub via: Option<String>,
    pub final_state: Option<String>,
    pub error: Option<ErrorResult>,
    pub error_message: Option<JsString>,
    pub intercept: Option<JsString>,
    pub category: Option<String>,
    pub reason: Option<JsString>,
    pub device_id: Option<String>,
    pub fingerprint: Option<String>,
    pub signature: Option<Option<String>>,
    pub model: Option<Value>,
    pub preview: Option<JsString>,
    pub ban_device: Option<bool>,
    pub local_cooldown: Option<bool>,
    pub remember: Option<bool>,
    pub strike: Option<Option<StrikeIdentity>>,
    pub strike_skip: Option<String>,
    pub strike_exempt: Option<String>,
    pub error_details: Option<Value>,
    pub raw_verdict: Option<Verdict>,
    pub document_hash: Option<String>,
    pub source_request_id: Option<Option<String>>,
    pub expires_at: Option<Option<String>>,
    pub cooldown: Option<CooldownRecord>,
    pub confirm: Option<Value>,
    pub disposition: Option<Disposition>,
    pub policy_audit: Option<Value>,
    pub policy_document: Option<JsString>,
    /// Active review window; never log this.
    pub reviewed_window: Option<JsString>,
    pub shape: BlockShape,
    pub jev_margin: Option<f64>,
    pub safe_jev_pass: Option<SafeJevPassContext>,
}

pub fn gate_verdict(pass: bool, by: &str, keyword: &[u16], rule: &[u16]) -> JsString {
    let mut o = Object::new();
    o.set("kind", Value::str(if pass { "pass" } else { "block" }));
    o.set("by", Value::String(slice_head(&w(by), 40).to_vec()));
    o.set("keyword", Value::String(slice_head(keyword, 40).to_vec()));
    o.set("rule", Value::String(slice_head(rule, 120).to_vec()));
    vm2_jscompat::json::stringify(&Value::Object(o))
}

pub fn sha256_js(text: &[u16]) -> String {
    if text.is_empty() {
        String::new()
    } else {
        sha256_hex(text)
    }
}

fn opt_str(v: &Option<String>) -> Value {
    v.as_deref().map_or(Value::Null, Value::str)
}

fn opt_units(v: &Option<JsString>) -> Value {
    v.clone().map_or(Value::Null, Value::String)
}

fn opt_bool(v: Option<bool>) -> Value {
    v.map_or(Value::Null, Value::Bool)
}

fn opt_opt(v: &Option<Option<String>>) -> Value {
    match v {
        Some(Some(s)) => Value::str(s),
        _ => Value::Null,
    }
}

impl Decision {
    pub fn pass(by: &str, keyword: &[u16]) -> Self {
        Decision {
            action: Action::Pass,
            intercept: Some(gate_verdict(true, by, keyword, &[])),
            ..Decision::default()
        }
    }

    pub fn jev_only_exemption() -> Self {
        Self::pass("jev-only-key", &w("单 Key 仅豁免 JEV"))
    }

    pub fn is_block(&self) -> bool {
        self.action == Action::Block
    }

    pub fn is_pass(&self) -> bool {
        self.action == Action::Pass
    }

    fn kind_is(&self, k: &str) -> bool {
        self.kind.as_deref() == Some(k)
    }

    pub fn is_unavailable_block(&self) -> bool {
        self.is_block()
            && self.kind_is("jev")
            && (self.category.as_deref() == Some("unavailable")
                || self.reason.as_deref().is_some_and(|r| {
                    vm2_jscompat::string::eq_str(r, "unavailable")
                        || vm2_jscompat::string::eq_str(r, "jev:unavailable")
                }))
    }

    /// Incomplete reviews must not cause a downgrade or confirm a device penalty.
    pub fn is_jev_violation(&self) -> bool {
        self.is_block()
            && self.kind_is("jev")
            && !self.is_unavailable_block()
            && self.category.as_deref() != Some("review_incomplete")
    }

    pub fn strip_internal(&mut self) {
        self.raw_verdict = None;
        self.document_hash = None;
        self.strike = None;
        self.confirm = None;
        self.strike_exempt = None;
    }

    pub fn raw_policy_audit(&self) -> Option<&Value> {
        self.raw_verdict
            .as_ref()
            .and_then(|v| v.fields.get("policyAudit"))
    }

    pub fn summarize_audit(&self) -> Value {
        let s = |v: &Option<String>| {
            v.as_deref()
                .filter(|s| !s.is_empty())
                .map_or(Value::Null, Value::str)
        };
        let mut o = Object::new();
        o.set("action", Value::str(self.action.as_str()));
        o.set("kind", s(&self.kind));
        o.set("via", s(&self.via));
        o.set("category", s(&self.category));
        o.set(
            "reason",
            self.reason
                .clone()
                .filter(|r| !r.is_empty())
                .map_or(Value::Null, Value::String),
        );
        o.set("final_state", s(&self.final_state));
        o.set("document_hash", s(&self.document_hash));
        if let Some(a) = self.raw_policy_audit() {
            o.set("policyAudit", a.clone());
        }
        Value::Object(o)
    }

    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("action", Value::str(self.action.as_str()));
        o.set("kind", opt_str(&self.kind));
        o.set("via", opt_str(&self.via));
        o.set("final_state", opt_str(&self.final_state));
        o.set(
            "error",
            self.error.as_ref().map_or(Value::Null, |e| {
                let mut x = Object::new();
                x.set("status", Value::Number(f64::from(e.status)));
                x.set("body", e.body.clone());
                Value::Object(x)
            }),
        );
        o.set(
            "errorErrorDetails",
            self.error
                .as_ref()
                .and_then(|e| e.error_details.clone())
                .unwrap_or(Value::Null),
        );
        o.set("errorMessage", opt_units(&self.error_message));
        o.set("intercept", opt_units(&self.intercept));
        o.set("category", opt_str(&self.category));
        o.set("reason", opt_units(&self.reason));
        o.set("deviceId", opt_str(&self.device_id));
        o.set("fingerprint", opt_str(&self.fingerprint));
        o.set("signature", opt_opt(&self.signature));
        o.set("model", self.model.clone().unwrap_or(Value::Null));
        o.set("preview", opt_units(&self.preview));
        o.set("banDevice", opt_bool(self.ban_device));
        o.set("localCooldown", opt_bool(self.local_cooldown));
        o.set("remember", opt_bool(self.remember));
        o.set("strikeSkip", opt_str(&self.strike_skip));
        o.set(
            "errorDetails",
            self.error_details.clone().unwrap_or(Value::Null),
        );
        o.set("sourceRequestId", opt_opt(&self.source_request_id));
        o.set("expiresAt", opt_opt(&self.expires_at));
        o.set(
            "cooldown",
            self.cooldown
                .as_ref()
                .map_or(Value::Null, vm2_risk::index::cooldown_record_value),
        );
        o.set(
            "disposition",
            self.disposition
                .as_ref()
                .map_or(Value::Null, Disposition::to_value),
        );
        o.set(
            "policyAudit",
            self.policy_audit.clone().map_or(Value::Null, |mut a| {
                if let Value::Object(x) = &mut a {
                    x.remove("run_hash");
                }
                a
            }),
        );
        o.set(
            "policyDocument",
            self.policy_document
                .as_ref()
                .map_or(Value::Null, |d| Value::str(&sha256_js(d))),
        );
        o.set(
            "reviewedWindow",
            self.reviewed_window
                .as_ref()
                .map_or(Value::Null, |d| Value::str(&sha256_js(d))),
        );
        Value::Object(o)
    }
}

pub fn to_gate_decision(decision: &Decision, request_id: &str, backend: &str) -> Value {
    let mut o = Object::new();
    if decision.action == Action::Pass {
        o.set("action", Value::str("allow"));
        if !backend.is_empty() {
            o.set("backend", Value::str(backend));
        }
        o.set("jev_state", Value::str(""));
        o.set("scores", Value::Null);
        o.set("audit_id", Value::str(request_id));
        o.set(
            "intercept",
            decision
                .intercept
                .clone()
                .filter(|i| !i.is_empty())
                .map_or(Value::Null, Value::String),
        );
        o.set("jev_passed", Value::Bool(false));
        return Value::Object(o);
    }
    // Non-pass actions (block, skipped, error) all take the block branch.
    let status = decision
        .error
        .as_ref()
        .map(|e| e.status)
        .filter(|s| *s != 0)
        .unwrap_or(400);
    let err = decision.error.as_ref().and_then(ErrorResult::error);
    let code = err
        .and_then(|e| e.get("code"))
        .filter(|c| c.truthy())
        .cloned()
        .unwrap_or_else(|| Value::str("policy_blocked"));
    let message = decision
        .error_message
        .clone()
        .filter(|m| !m.is_empty())
        .map(Value::String)
        .or_else(|| {
            err.and_then(|e| e.get("message"))
                .filter(|m| m.truthy())
                .cloned()
        })
        .unwrap_or_else(|| Value::str("请求被协议拦截"));
    o.set("action", Value::str("block"));
    o.set("status", Value::Number(f64::from(status)));
    o.set("error_code", code);
    o.set("message", message);
    if let Some(e) = &decision.error {
        o.set("error", e.to_value());
    }
    o.set(
        "via",
        Value::str(
            decision
                .via
                .as_deref()
                .filter(|v| !v.is_empty())
                .unwrap_or("jev"),
        ),
    );
    o.set(
        "final_state",
        Value::str(
            decision
                .final_state
                .as_deref()
                .filter(|v| !v.is_empty())
                .unwrap_or("policy_blocked"),
        ),
    );
    o.set(
        "intercept",
        decision
            .intercept
            .clone()
            .filter(|i| !i.is_empty())
            .map_or(Value::Null, Value::String),
    );
    o.set("jev_state", Value::Null);
    o.set(
        "error_details",
        decision
            .error_details
            .clone()
            .filter(Value::truthy)
            .unwrap_or(Value::Null),
    );
    Value::Object(o)
}

pub fn client_block_error(decision: &Decision) -> Option<(u16, Value)> {
    if !decision.is_block() {
        return None;
    }
    let e = decision.error.as_ref()?;
    Some((if e.status == 0 { 400 } else { e.status }, e.body.clone()))
}
