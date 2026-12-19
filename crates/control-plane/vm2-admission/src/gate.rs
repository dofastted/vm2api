//! The admission decision and its two call sites.
//!
//! * `admitClaudeClient` (claude-code-only.mjs:358) -> [`admit_claude_client`].
//! * `/v1/messages` (handle-protocol.mjs:1826-1900) -> [`MessagesAdmission`]. Node's order there, which the
//!   caller must keep: evaluate (this may consume a relay nonce) -> desktop-probe acknowledgement ->
//!   `rejectKeyModel` -> claude_code_only rejection (with the health-probe-shape veto) -> blocked clients.
//! * `/v1/messages/count_tokens` (user-count-tokens.mjs:494-505) -> [`count_tokens_rejection`], then
//!   [`blocked_client_rejection`].

use crate::blocked::blocked_client_for;
use crate::classify::{ClientClass, classify_allowed_claude_client};
use crate::errors::{ErrorResult, blocked_client_error, claude_code_only_error};
use crate::headers::NodeHeaders;
use crate::policy::{AdmissionRouting, ClaudeClientPolicy};
use crate::relay::RelayVerdict;
use serde_json::{Map, Value, json};

/// `req.apiKeyKind === 'master' && !!pinnedVmIdFromRequest(req)` (admin/resource-owner.mjs:168): a master key
/// pinning a valid slot id is the panel's own diagnostics, not an inbound client.
pub fn panel_diagnostics(is_master_key: bool, headers: &NodeHeaders) -> bool {
    if !is_master_key {
        return false;
    }
    let pin = ["x-kin-pin-vm", "x-kin-vm-id", "x-kin-vm", "x-vm2api-pin-vm"]
        .into_iter()
        .find_map(|name| {
            headers
                .get(name)
                .map(crate::js::trim)
                .filter(|v| !v.is_empty())
        })
        .unwrap_or("");
    // isValidVmId: filename-safe and not reserved (vm/vm-file.mjs:23-33).
    let lower = pin.to_lowercase();
    !pin.is_empty()
        && pin
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !["active", "create", "create-options", "import", "package"].contains(&lower.as_str())
        && !lower.ends_with("-chat")
}

/// `detectInboundPlatform(model).platform === 'anthropic'` (protocol/platform-detect.mjs:6).
pub fn is_anthropic_model(model: Option<&Value>) -> bool {
    let raw = if crate::js::truthy(model) {
        crate::js::to_string(model)
    } else {
        String::new()
    };
    let raw = crate::js::trim(&raw);
    if raw.is_empty() {
        return false;
    }
    // raw.split('/').filter(Boolean).pop() || raw
    let id = raw.split('/').rfind(|s| !s.is_empty()).unwrap_or(raw);
    let lower = id.to_lowercase();
    const SKIP_GPT: [&str; 11] = [
        "whisper",
        "tts-",
        "dall-e",
        "chatgpt-image",
        "gpt-image",
        "text-embedding",
        "text-moderation",
        "omni-moderation",
        "davinci",
        "babbage",
        "curie",
    ];
    if SKIP_GPT.iter().any(|p| lower.starts_with(p)) {
        return false;
    }
    // isGptSeriesId(id): /^gpt/i on the trimmed id.
    if crate::js::trim(id)
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("gpt"))
    {
        return false;
    }
    if lower.starts_with("claude-") || lower.starts_with("anthropic.claude-") {
        return true;
    }
    ["sonnet", "opus", "haiku", "fable"].iter().any(|name| {
        lower
            .strip_prefix(name)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
    })
}

/// `admitClaudeClient` result: `{ allowed, client, relay_reject? }`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdmissionResult {
    pub allowed: bool,
    pub client: Option<ClientClass>,
    /// A refused relay assertion ([`crate::RelayReject::as_str`]) or "missing" when a trusted relay is required.
    pub relay_reject: Option<&'static str>,
}

/// `admitClaudeClient(req, body, routing, { countTokens, verifyRelay })`. `verify_relay` runs only when the
/// policy is not `off` (so a nonce is consumed only then), exactly once.
pub fn admit_claude_client(
    headers: &NodeHeaders,
    body: &Value,
    routing: &AdmissionRouting,
    count_tokens: bool,
    verify_relay: impl FnOnce() -> RelayVerdict,
) -> AdmissionResult {
    let policy = routing.policy;
    if policy == ClaudeClientPolicy::Off {
        return AdmissionResult {
            allowed: true,
            client: None,
            relay_reject: None,
        };
    }
    let client = match verify_relay() {
        // Invalid signed assertions never fall back to caller-controlled features.
        RelayVerdict::Rejected(reason) => {
            return AdmissionResult {
                allowed: false,
                client: None,
                relay_reject: Some(reason.as_str()),
            };
        }
        RelayVerdict::Absent if routing.require_trusted_relay => {
            return AdmissionResult {
                allowed: false,
                client: None,
                relay_reject: Some("missing"),
            };
        }
        RelayVerdict::Accepted(client) => Some(client),
        RelayVerdict::Absent => classify_allowed_claude_client(headers, body, count_tokens),
    };
    let allowed = match client {
        Some(ClientClass::DesktopProbe) => !count_tokens,
        Some(ClientClass::ClaudeCode | ClientClass::ClaudeDesktop) => true,
        Some(ClientClass::Omp) => policy == ClaudeClientPolicy::ClaudeCodeOrOmp,
        None => false,
    };
    AdmissionResult {
        allowed,
        client,
        relay_reject: None,
    }
}

/// A gate refusal: the response plus the access-log fields Node sets with it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejection {
    pub error: ErrorResult,
    /// `logBag.final_state` ("claude_code_only" / "client_blocked").
    pub final_state: &'static str,
}

impl Rejection {
    /// `logBag.error_code`.
    pub fn error_code(&self) -> &str {
        self.error.code()
    }

    /// `logBag.error_message` (`body.error.message || null`).
    pub fn error_message(&self) -> Option<&str> {
        Some(self.error.message()).filter(|m| !m.is_empty())
    }
}

/// Inputs of the `/v1/messages` gate.
#[derive(Clone, Copy, Debug)]
pub struct MessagesGateInput<'a> {
    pub headers: &'a NodeHeaders,
    /// The parsed request body (`inbound`).
    pub body: &'a Value,
    /// The panel-wide routing (`routingNow`), before any pool override.
    pub routing: &'a AdmissionRouting,
    /// [`crate::policy::pool_client_policy`] for the calling key.
    pub pool_policy: Option<ClaudeClientPolicy>,
    /// Master key with a valid `x-kin-vm` pin (`pinnedVmIdFromRequest`): the panel's own test chat / health
    /// monitor, which is never an inbound client.
    pub panel_diagnostics: bool,
    /// `detectInboundPlatform(inbound.model).platform === 'anthropic'`.
    pub anthropic_model: bool,
}

/// The `/v1/messages` admission state for one request.
#[derive(Clone, Debug, PartialEq)]
pub struct MessagesAdmission {
    /// `clientRouting`: the routing with the pool override applied.
    pub client_routing: AdmissionRouting,
    /// `restrictedClient`.
    pub restricted: bool,
    /// `clientAdmission` (`None` when not restricted).
    pub admission: Option<AdmissionResult>,
}

impl MessagesAdmission {
    pub fn evaluate(
        input: &MessagesGateInput<'_>,
        verify_relay: impl FnOnce() -> RelayVerdict,
    ) -> Self {
        let client_routing = input.routing.clone().with_pool_policy(input.pool_policy);
        let restricted =
            client_routing.restricts_clients() && !input.panel_diagnostics && input.anthropic_model;
        let admission = restricted.then(|| {
            admit_claude_client(
                input.headers,
                input.body,
                &client_routing,
                false,
                verify_relay,
            )
        });
        Self {
            client_routing,
            restricted,
            admission,
        }
    }

    /// `logBag.client_admission`: `{ client: client || 'unknown', allowed, relay_reject? }`.
    pub fn log(&self) -> Option<Value> {
        let a = self.admission?;
        let mut out = Map::new();
        out.insert(
            "client".into(),
            a.client.map_or("unknown", ClientClass::as_str).into(),
        );
        out.insert("allowed".into(), a.allowed.into());
        if let Some(reason) = a.relay_reject {
            out.insert("relay_reject".into(), reason.into());
        }
        Some(Value::Object(out))
    }

    /// `fp.client_class = 'oh_my_pi'` (set whenever the class is omp, allowed or not).
    pub fn client_class_oh_my_pi(&self) -> bool {
        self.admission
            .is_some_and(|a| a.client == Some(ClientClass::Omp))
    }

    /// Answer locally with [`desktop_probe_response`]; never schedule or call a model.
    pub fn desktop_probe_ack(&self) -> bool {
        self.admission
            .is_some_and(|a| a.allowed && a.client == Some(ClientClass::DesktopProbe))
    }

    /// The claude_code_only refusal, if any. `health_shape` is `isHealthShape(headers, inbound, healthConfig,
    /// 'anthropic.messages', { officialTraffic })` (admin/health-probe.mjs:852; Rust: gateway-proto
    /// `health_probe::is_health_shape`, still to be re-checked against the fork) with `officialTraffic` from
    /// [`crate::system::official_traffic`]; it is evaluated only for restricted requests. A health-probe shape
    /// is refused even when its client was admitted (the CLI-banner account test, a bare "ping").
    pub fn claude_code_only_rejection(
        &self,
        request_id: Option<&str>,
        health_shape: impl FnOnce() -> bool,
    ) -> Option<Rejection> {
        let admission = self.admission?;
        if !(health_shape() || !admission.allowed) {
            return None;
        }
        Some(Rejection {
            error: claude_code_only_error(self.client_routing.policy, request_id),
            final_state: "claude_code_only",
        })
    }
}

/// The blocked-clients refusal (`blockedClientFor` + `blockedClientError`), for both endpoints. `skip` is
/// `panelDiagnostics || !anthropicModel` on Messages and `!anthropicModel` on count_tokens.
pub fn blocked_client_rejection(
    body: &Value,
    routing: &AdmissionRouting,
    skip: bool,
) -> Option<Rejection> {
    if skip {
        return None;
    }
    let client = blocked_client_for(body, &routing.blocked_clients)?;
    Some(Rejection {
        error: blocked_client_error(client),
        final_state: "client_blocked",
    })
}

/// count_tokens: `claudeCodeOnlyFromRouting(routing) && anthropic && !admitClaudeClient(.., {countTokens:
/// true}).allowed`. `routing` already carries the pool override; there is no panel-diagnostics exemption here.
pub fn count_tokens_rejection(
    headers: &NodeHeaders,
    body: &Value,
    routing: &AdmissionRouting,
    anthropic_model: bool,
    request_id: Option<&str>,
    verify_relay: impl FnOnce() -> RelayVerdict,
) -> Option<ErrorResult> {
    if !routing.restricts_clients() || !anthropic_model {
        return None;
    }
    if admit_claude_client(headers, body, routing, true, verify_relay).allowed {
        return None;
    }
    Some(claude_code_only_error(routing.policy, request_id))
}

/// The local acknowledgement for an admitted Desktop sign-in probe (handle-protocol.mjs:1854): status 200.
/// `model` is `inbound.model` (`None` = undefined, which JSON.stringify omits).
pub fn desktop_probe_response(request_id: &str, model: Option<&Value>) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), format!("msg_probe_{request_id}").into());
    out.insert("type".into(), "message".into());
    out.insert("role".into(), "assistant".into());
    if let Some(model) = model {
        out.insert("model".into(), model.clone());
    }
    out.insert("content".into(), json!([{ "type": "text", "text": "OK" }]));
    out.insert("stop_reason".into(), "end_turn".into());
    out.insert("stop_sequence".into(), Value::Null);
    out.insert(
        "usage".into(),
        json!({ "input_tokens": 0, "output_tokens": 0 }),
    );
    Value::Object(out)
}

/// Access-log fields Node sets for the probe acknowledgement: via, attempt_count, usage, stop_reason, final_state.
pub fn desktop_probe_log() -> Value {
    json!({
        "via": "desktop-connection-probe",
        "attempt_count": 0,
        "usage": { "input_tokens": 0, "output_tokens": 0 },
        "stop_reason": "end_turn",
        "final_state": "verified",
    })
}

#[cfg(test)]
mod tests {
    use super::panel_diagnostics;
    use crate::headers::NodeHeaders;

    #[test]
    fn panel_diagnostics_accepts_all_valid_pin_header_aliases_for_master_only() {
        for hdr in ["x-kin-pin-vm", "x-kin-vm-id", "x-kin-vm", "x-vm2api-pin-vm"] {
            let mut headers = NodeHeaders::new();
            headers.insert(hdr, "gemini-01");
            assert!(panel_diagnostics(true, &headers), "expected {hdr} accepted");
            assert!(!panel_diagnostics(false, &headers), "non-master must fail");
        }
        for invalid in ["", "create", "vm-chat", "../escape"] {
            let mut headers = NodeHeaders::new();
            headers.insert("x-kin-pin-vm", invalid);
            assert!(
                !panel_diagnostics(true, &headers),
                "expected invalid pin {invalid:?} rejected"
            );
        }
    }
}
