use compact_str::CompactString;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::collections::BTreeSet;

/// 1:1 parity with `evaluateRawSseFastPathParity` in `src/lib/protocol/handle-protocol.mjs:431-496`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawSseBlocker {
    NonStreamingRequest,
    ProtocolNotAnthropicMessages,
    ReplayTrackingActive,
    SlotRewriteActive,
    ToolIdRestoreActive,
    ToolNameRestoreActive,
    PersonaMaskActive,
    PersonaTokenHideActive,
    ErrorRemapperActive,
    RedactionActive,
}

impl RawSseBlocker {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NonStreamingRequest => "non_streaming_request",
            Self::ProtocolNotAnthropicMessages => "protocol_not_anthropic_messages",
            Self::ReplayTrackingActive => "replay_tracking_active",
            Self::SlotRewriteActive => "slot_rewrite_active",
            Self::ToolIdRestoreActive => "tool_id_restore_active",
            Self::ToolNameRestoreActive => "tool_name_restore_active",
            Self::PersonaMaskActive => "persona_mask_active",
            Self::PersonaTokenHideActive => "persona_token_hide_active",
            Self::ErrorRemapperActive => "error_remapper_active",
            Self::RedactionActive => "redaction_active",
        }
    }

    pub fn capability_key(&self) -> Option<&'static str> {
        match self {
            Self::NonStreamingRequest => None,
            Self::ProtocolNotAnthropicMessages => Some("protocol_transcode"),
            Self::ReplayTrackingActive => Some("replay_tracking"),
            Self::SlotRewriteActive => Some("slot_rewrite"),
            Self::ToolIdRestoreActive => Some("tool_id_restore"),
            Self::ToolNameRestoreActive => Some("tool_name_restore"),
            Self::PersonaMaskActive => Some("persona_mask"),
            Self::PersonaTokenHideActive => Some("persona_token_hide"),
            Self::ErrorRemapperActive => Some("error_remapper"),
            Self::RedactionActive => Some("redaction"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RawSseGateInput {
    pub stream: bool,
    pub protocol: CompactString,
    pub api_non_anthropic: bool,
    pub replay_tracking_active: bool,
    pub slot_rewrite_active: bool,
    pub tool_id_restore_active: bool,
    pub tool_name_restore_active: bool,
    pub persona_mask_active: bool,
    pub persona_hide_tokens: u64,
    pub error_remapper_active: bool,
    pub strict_passthrough: bool,
    pub panel_diagnostics: bool,
    pub redaction_enabled: bool,
    pub rust_capabilities: BTreeSet<CompactString>,
}

impl Default for RawSseGateInput {
    fn default() -> Self {
        Self {
            stream: true,
            protocol: CompactString::const_new("anthropic.messages"),
            api_non_anthropic: false,
            replay_tracking_active: false,
            slot_rewrite_active: false,
            tool_id_restore_active: false,
            tool_name_restore_active: false,
            persona_mask_active: false,
            persona_hide_tokens: 0,
            error_remapper_active: false,
            strict_passthrough: false,
            panel_diagnostics: false,
            redaction_enabled: false,
            rust_capabilities: BTreeSet::new(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawSseGateDecision {
    pub eligible: bool,
    pub blockers: SmallVec<[RawSseBlocker; 4]>,
}

pub fn evaluate_raw_sse_gate(input: &RawSseGateInput) -> RawSseGateDecision {
    let mut raw: SmallVec<[RawSseBlocker; 4]> = SmallVec::new();
    if !input.stream {
        raw.push(RawSseBlocker::NonStreamingRequest);
    }
    if input.protocol.as_str() != "anthropic.messages" || input.api_non_anthropic {
        raw.push(RawSseBlocker::ProtocolNotAnthropicMessages);
    }
    if input.replay_tracking_active {
        raw.push(RawSseBlocker::ReplayTrackingActive);
    }
    if input.slot_rewrite_active {
        raw.push(RawSseBlocker::SlotRewriteActive);
    }
    if input.tool_id_restore_active {
        raw.push(RawSseBlocker::ToolIdRestoreActive);
    }
    if input.tool_name_restore_active {
        raw.push(RawSseBlocker::ToolNameRestoreActive);
    }
    if input.persona_mask_active {
        raw.push(RawSseBlocker::PersonaMaskActive);
    }
    if input.persona_hide_tokens > 0 {
        raw.push(RawSseBlocker::PersonaTokenHideActive);
    }
    let remapper_needed =
        input.error_remapper_active && !(input.strict_passthrough && input.panel_diagnostics);
    if remapper_needed {
        raw.push(RawSseBlocker::ErrorRemapperActive);
    }
    if input.redaction_enabled {
        raw.push(RawSseBlocker::RedactionActive);
    }

    let mut blockers: SmallVec<[RawSseBlocker; 4]> = SmallVec::new();
    for b in raw {
        let covered = b
            .capability_key()
            .is_some_and(|cap| input.rust_capabilities.contains(cap));
        if !covered {
            blockers.push(b);
        }
    }

    RawSseGateDecision {
        eligible: blockers.is_empty(),
        blockers,
    }
}

/// Exact 9-gate parity alias matching `evaluateRawSseFastPathParity` in
/// `src/lib/protocol/handle-protocol.mjs:431-496`.
pub fn evaluate_raw_sse_fast_path_parity(input: &RawSseGateInput) -> RawSseGateDecision {
    evaluate_raw_sse_gate(input)
}
