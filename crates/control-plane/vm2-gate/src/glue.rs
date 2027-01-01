use vm2_review::jev::strike::StrikeIdentity as ReviewStrike;
use vm2_risk::gate::StrikeIdentity as RiskStrike;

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
