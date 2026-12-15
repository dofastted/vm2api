//! `gateway-sanitize` — Zero-IO per-attempt pre-sanitizers operating on [`gateway_ir::AttemptDraft`].
//!
//! Hard boundaries enforced at this layer:
//! - **API-Direct exemption (C2/C4)**: all `TargetChannel::ApiDirect(_)` requests bypass brand
//!   scrubbing, persona injection, and Gemini WAF v2.
//! - **Official CC passthrough exemption**: verified official CC traffic (when `!fixed_official`)
//!   bypasses third-party brand scrubbing and persona replacement, while still running
//!   `session_switch_purify` and cross-account signature filtering when `slot_switched` (C1).
//! - **Fail-Closed redaction**: when `ctx.redaction_enabled` is true, [`redactor::NativeRedactor`]
//!   must succeed or reject the request — never silently forwarding unredacted text.

pub mod anthropic;
pub mod codex;
pub mod gemini_waf;
pub mod redactor;

use gateway_ir::{AttemptDraft, SlotContext};
use thiserror::Error;

#[derive(Debug, Error, Eq, PartialEq)]
pub enum SanitizeError {
    #[error("fail-closed redaction gate blocked dispatch: {0}")]
    RedactionFailedClosed(String),
    #[error("invalid request during pre-sanitization: {0}")]
    InvalidRequest(String),
    #[error("pre-sanitizer not yet implemented: {0}")]
    Unimplemented(&'static str),
}

/// Step 3 per-platform pre-sanitizer operating strictly on a per-attempt [`AttemptDraft`].
pub trait PlatformPreSanitizer: Send + Sync {
    fn sanitizer_name(&self) -> &'static str;

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redactor::{LiteralRedactionRule, NativeRedactor};
    use gateway_ir::{FlatItem, NormalizedFlatRequest, RoutingFacts, TargetChannel, WireProtocol};
    use std::sync::Arc;

    #[test]
    fn native_redactor_fails_closed_when_enabled_but_unconfigured() {
        let req = Arc::new(NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        )));
        let mut draft = AttemptDraft::from_shared(req);
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.redaction_enabled = true;

        let unconfigured = NativeRedactor::unconfigured();
        let err = unconfigured.sanitize(&mut draft, &ctx).unwrap_err();
        assert!(matches!(err, SanitizeError::RedactionFailedClosed(_)));
    }

    #[test]
    fn native_redactor_masks_and_records_reversible_mapping_when_configured() {
        let mut raw_req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-4-6",
            false,
        ));
        raw_req
            .items
            .push(FlatItem::user_text(0, "My key is sk-prod-12345"));
        raw_req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(raw_req));
        let mut ctx = SlotContext::new(TargetChannel::CcNativeCrag, "slot-1");
        ctx.redaction_enabled = true;

        let redactor = NativeRedactor::with_literal_rules(vec![LiteralRedactionRule {
            label: "APIKEY".to_owned(),
            secret: "sk-prod-12345".to_owned(),
        }]);
        redactor.sanitize(&mut draft, &ctx).unwrap();

        assert_eq!(
            draft.items()[0].block,
            gateway_ir::FlatBlock::text("My key is [REDACTED_APIKEY_1]")
        );
        assert_eq!(
            draft
                .id_map
                .unmask_redacted_text("Echo [REDACTED_APIKEY_1]"),
            "Echo sk-prod-12345"
        );
    }
}
