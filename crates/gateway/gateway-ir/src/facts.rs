use compact_str::CompactString;
use serde::{Deserialize, Serialize};

pub const MAX_TAIL_TEXT_BYTES: usize = 8 * 1024;

pub const MAX_SYSTEM_PREVIEW_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    #[default]
    Anthropic,
    OpenAiChat,
    OpenAiResponses,
    Gemini,
}

impl WireProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::Gemini => "gemini",
        }
    }

    pub fn trailing_assistant_is_completed_turn(self) -> bool {
        matches!(self, Self::OpenAiChat | Self::OpenAiResponses)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficialCcOriginTier {
    OfficialDirect,
    OfficialAuxiliary,
    OfficialProxied,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClientOrigin {
    OfficialClaudeCode {
        tier: OfficialCcOriginTier,
        version: Option<CompactString>,
    },
    OfficialCodex {
        version: Option<CompactString>,
    },
    AgyCli {
        version: Option<CompactString>,
    },
    SpoofedClaudeCode {
        reason: Option<CompactString>,
    },
    #[default]
    ThirdParty,
    ThirdPartyAgent {
        agent_hint: CompactString,
    },
}

impl ClientOrigin {
    pub fn is_verified_official_cc(&self) -> bool {
        matches!(self, Self::OfficialClaudeCode { .. })
    }

    pub fn is_agy_cli(&self) -> bool {
        matches!(self, Self::AgyCli { .. })
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RoutingFacts {
    pub inbound_proto: WireProtocol,
    pub requested_model: String,
    pub stream: bool,
    pub client_origin: ClientOrigin,
    pub session_key: Option<String>,
    pub system_preview: String,
    pub tail_text_8kb: String,
    pub has_remote_images: bool,
    pub has_media: bool,
    pub has_tools: bool,
    pub has_sealed_context: bool,
}

impl RoutingFacts {
    pub fn new(
        inbound_proto: WireProtocol,
        requested_model: impl Into<String>,
        stream: bool,
    ) -> Self {
        Self {
            inbound_proto,
            requested_model: requested_model.into(),
            stream,
            ..Self::default()
        }
    }

    pub fn set_tail_text_truncated(&mut self, raw: &str) {
        self.tail_text_8kb = truncate_utf8_tail(raw, MAX_TAIL_TEXT_BYTES).to_owned();
    }

    #[cfg(test)]
    pub fn with_tail_text(mut self, raw: &str) -> Self {
        self.set_tail_text_truncated(raw);
        self
    }

    pub fn set_system_preview_truncated(&mut self, raw: &str) {
        self.system_preview = truncate_utf8_head(raw, MAX_SYSTEM_PREVIEW_BYTES).to_owned();
    }
}

pub fn truncate_utf8_tail(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

pub fn truncate_utf8_head(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetChannel {
    CcNativeCrag,
    CcNativeShm,
    CodexOAuth,
    Siwc,
    GeminiCrag,
    GoogleAiPlan,
    ApiDirect(WireProtocol),
}

impl TargetChannel {
    pub fn is_api_direct(self) -> bool {
        matches!(self, Self::ApiDirect(_))
    }

    pub fn is_google_ai_plan(self) -> bool {
        matches!(self, Self::GoogleAiPlan)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolServiceTierPolicy {
    #[default]
    FollowClient,
    ForceFast,
    ForceStandard,
}

impl PoolServiceTierPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FollowClient => "follow_client",
            Self::ForceFast => "force_fast",
            Self::ForceStandard => "force_standard",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SlotContext {
    pub channel: TargetChannel,
    pub slot_id: CompactString,
    pub account_id: CompactString,
    pub attempt: u32,
    pub slot_switched: bool,
    #[serde(default)]
    pub session_purified: bool,
    #[serde(default)]
    pub reset_generation: u64,
    pub official_passthrough: bool,
    pub fixed_official: bool,
    pub redaction_enabled: bool,
    pub slot_rewrite_required: bool,
    pub needs_signature_strip: bool,
    #[serde(default)]
    pub needs_advisor_strip: bool,
    pub sticky_rejected_betas: Vec<String>,
    pub tool_id_seed: Option<CompactString>,
    pub virtual_cwd: Option<String>,
    #[serde(default)]
    pub slot_os_family: Option<CompactString>,
    #[serde(default)]
    pub effective_work_root: Option<String>,
    #[serde(default)]
    pub slot_guest_home: Option<String>,
    #[serde(default)]
    pub crag_memory_aligns_to_caller_cwd: bool,
    #[serde(default)]
    pub crag_caller_paths_verbatim: bool,
    #[serde(default)]
    pub home_path_unify: bool,
    pub persona_preset: Option<CompactString>,
    pub model_override: Option<String>,
    #[serde(default)]
    pub previous_message_id: Option<String>,
    #[serde(default)]
    pub thinking_signature_replace_override: Option<bool>,
    #[serde(default)]
    pub service_tier_policy: PoolServiceTierPolicy,
    #[serde(default)]
    pub service_tier_priority_supported: Option<bool>,
    #[serde(default)]
    pub service_tier_fallback_reason: Option<CompactString>,
    #[serde(default)]
    pub ciphertext_scope: CompactString,
}

impl Default for SlotContext {
    fn default() -> Self {
        Self {
            channel: TargetChannel::CcNativeCrag,
            slot_id: CompactString::default(),
            account_id: CompactString::default(),
            attempt: 1,
            slot_switched: false,
            session_purified: false,
            reset_generation: 0,
            official_passthrough: false,
            fixed_official: false,
            redaction_enabled: false,
            slot_rewrite_required: false,
            needs_signature_strip: false,
            needs_advisor_strip: false,
            sticky_rejected_betas: Vec::new(),
            tool_id_seed: None,
            virtual_cwd: None,
            slot_os_family: None,
            effective_work_root: None,
            slot_guest_home: None,
            crag_memory_aligns_to_caller_cwd: false,
            crag_caller_paths_verbatim: false,
            home_path_unify: false,
            persona_preset: None,
            model_override: None,
            previous_message_id: None,
            thinking_signature_replace_override: None,
            service_tier_policy: PoolServiceTierPolicy::FollowClient,
            service_tier_priority_supported: None,
            service_tier_fallback_reason: None,
            ciphertext_scope: CompactString::default(),
        }
    }
}

impl SlotContext {
    pub fn new(channel: TargetChannel, slot_id: impl Into<CompactString>) -> Self {
        Self {
            channel,
            slot_id: slot_id.into(),
            ..Self::default()
        }
    }

    pub fn is_exempt_api_direct(&self) -> bool {
        self.channel.is_api_direct()
    }

    pub fn is_exempt_official_cc_passthrough(&self) -> bool {
        matches!(
            self.channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        ) && self.official_passthrough
            && !self.fixed_official
    }

    pub fn allows_raw_fast_path(&self, facts: &RoutingFacts) -> bool {
        self.attempt == 1
            && self.official_passthrough
            && !self.fixed_official
            && !self.redaction_enabled
            && !self.slot_switched
            && !self.session_purified
            && self.reset_generation == 0
            && !self.slot_rewrite_required
            && !self.home_path_unify
            && !self.needs_signature_strip
            && !self.needs_advisor_strip
            && self.thinking_signature_replace_override != Some(true)
            && self.sticky_rejected_betas.is_empty()
            && !facts.has_remote_images
    }
}
