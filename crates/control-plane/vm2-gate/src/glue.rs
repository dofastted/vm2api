//! Type glue between vm2-review and vm2-risk.

use vm2_review::jev::strike::StrikeIdentity as ReviewStrike;
use vm2_risk::gate::StrikeIdentity as RiskStrike;

/// `vm2_review::jev::strike::StrikeIdentity` (what `requestStrikeIdentity` returns) →
/// `vm2_risk::gate::StrikeIdentity` (what `commitProtocolBlock` reads). Node passes one object;
/// `heads` is a JSON array of strings in the cooldown row, hence `serde_json::Value`.
pub fn risk_strike(s: &ReviewStrike) -> RiskStrike {
    RiskStrike {
        fingerprint: Some(s.fingerprint.clone()),
        signature: s.signature.clone(),
        grams: s.grams.clone(),
        ask: s.ask.clone(),
        heads: Some(
            s.heads
                .iter()
                .map(|h| serde_json::Value::String(h.clone()))
                .collect(),
        ),
        session_title: s.session_title,
    }
}
