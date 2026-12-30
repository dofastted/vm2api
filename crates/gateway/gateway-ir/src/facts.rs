//! Lightweight Step 1 routing facts and slot/channel execution context (`gateway-ir`).
//!
//! Designed for zero full-history allocation before slot acquisition while still
//! feeding `UnifiedPreDispatchGate` (`system_preview` + bounded `tail_text_8kb`, C4)
//! and enforcing post-acquire `RawFastPath` switch guards (C1).

use compact_str::CompactString;
use serde::{Deserialize, Serialize};

/// Hard byte ceiling for `RoutingFacts::tail_text_8kb` (C4: aligns with `MAX_TAIL_TEXT_BYTES`).
pub const MAX_TAIL_TEXT_BYTES: usize = 8 * 1024;

/// Default byte ceiling for `RoutingFacts::system_preview`.
pub const MAX_SYSTEM_PREVIEW_BYTES: usize = 8 * 1024;

/// Inbound or outbound client wire protocol.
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

    /// OpenAI Chat & Responses treat a trailing `assistant` message as a completed turn,
    /// whereas Anthropic treats a trailing `assistant` message as continuation prefill.
    pub fn trailing_assistant_is_completed_turn(self) -> bool {
        matches!(self, Self::OpenAiChat | Self::OpenAiResponses)
    }
}

/// Verified tier for official Claude Code inbound traffic.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OfficialCcOriginTier {
    OfficialDirect,
    OfficialAuxiliary,
    OfficialProxied,
}

/// Identified caller harness / client origin.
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

/// Step 1 lightweight routing and risk-gate facts (extracted before full IR allocation).
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RoutingFacts {
    pub inbound_proto: WireProtocol,
    pub requested_model: String,
    pub stream: bool,
    pub client_origin: ClientOrigin,
    pub session_key: Option<String>,
    /// Bounded preview of leading system/developer text for hard policy & routing checks (C4).
    pub system_preview: String,
    /// UTF-8 safe tail preview truncated to at most [`MAX_TAIL_TEXT_BYTES`] (8192B) for
    /// zero-slot-hold `UnifiedPreDispatchGate` (Distill / MinHash / JEV, C4).
    pub tail_text_8kb: String,
    /// True when inbound payload contains HTTP(S) image URLs requiring async materialization (C4).
    pub has_remote_images: bool,
    pub has_media: bool,
    pub has_tools: bool,
    /// True when request carries non-translatable vendor-sealed reasoning/compaction state.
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

    /// Sets `tail_text_8kb`, keeping at most the trailing [`MAX_TAIL_TEXT_BYTES`] bytes on a valid
    /// UTF-8 character boundary.
    pub fn set_tail_text_truncated(&mut self, raw: &str) {
        self.tail_text_8kb = truncate_utf8_tail(raw, MAX_TAIL_TEXT_BYTES).to_owned();
    }

    #[cfg(test)]
    /// Builder-style helper for setting bounded `tail_text_8kb`.
    pub fn with_tail_text(mut self, raw: &str) -> Self {
        self.set_tail_text_truncated(raw);
        self
    }

    /// Sets `system_preview`, keeping at most the leading [`MAX_SYSTEM_PREVIEW_BYTES`] bytes on a
    /// valid UTF-8 character boundary.
    pub fn set_system_preview_truncated(&mut self, raw: &str) {
        self.system_preview = truncate_utf8_head(raw, MAX_SYSTEM_PREVIEW_BYTES).to_owned();
    }
}

/// Truncate `s` to at most `max_bytes` from the **end** without splitting a UTF-8 codepoint.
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

/// Truncate `s` to at most `max_bytes` from the **start** without splitting a UTF-8 codepoint.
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

/// Outbound execution channel selected by `SchedulerEngine::acquire()`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetChannel {
    /// Managed Claude Code slot via stateless `kin-kernel` (`crag_prompt_spec` v1).
    CcNativeCrag,
    /// Managed Claude Code slot via full native `claude` SHM process.
    CcNativeShm,
    /// Managed Codex OAuth slot via `kin-codex-kernel` UDS.
    CodexOAuth,
    /// Managed SIWC slot via the official OpenAI Responses API and the slot's own proxy.
    Siwc,
    /// Managed Gemini Antigravity slot via `CRAGGemini` UDS/HTTP.
    GeminiCrag,
    /// Official Google AI Plan (`pi` protocol / Google Interactions `:createPerUserQuota` with ES256 DPoP OAuth).
    GoogleAiPlan,
    /// Direct upstream API endpoint (exempt from brand scrub & Gemini WAF v2, C2/C4).
    ApiDirect(WireProtocol),
}

impl TargetChannel {
    /// Hard exemption check: all API-Direct channels bypass brand scrubbing,
    /// persona injection, and Gemini WAF v2.
    pub fn is_api_direct(self) -> bool {
        matches!(self, Self::ApiDirect(_))
    }

    /// True if this channel routes to official Google AI Plan Interactions API.
    pub fn is_google_ai_plan(self) -> bool {
        matches!(self, Self::GoogleAiPlan)
    }
}

/// Per-attempt slot and policy context passed into `PlatformPreSanitizer` and `PlatformBuilder`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SlotContext {
    pub channel: TargetChannel,
    pub slot_id: CompactString,
    pub account_id: CompactString,
    /// 1-based attempt number in `FailoverRunner` (`attempt > 1` forbids `RawFastPath`, C1).
    pub attempt: u32,
    /// True when sticky binding switched slots or recovered from reset (forbids `RawFastPath`, C1).
    pub slot_switched: bool,
    /// True when this session has switched accounts or reset (`slot_switched || sticky_generation > 1 || reset_generation > 0`),
    /// keeping post-switch turns purified so residual history from prior accounts cannot leak back in.
    #[serde(default)]
    pub session_purified: bool,
    /// Monotonic reset generation from `scheduler-core` (`> 0` after explicit reset/recovery),
    /// used to isolate outbound session/conversation IDs and sanitizer prefix caches.
    #[serde(default)]
    pub reset_generation: u64,
    /// True when caller passed verified official CC gate.
    pub official_passthrough: bool,
    /// True when pool/slot enforces fixed official template override.
    pub fixed_official: bool,
    /// True when `routing.redaction.enabled` is active (must run fail-closed redactor).
    pub redaction_enabled: bool,
    /// True when slot requires virtual CWD / Feistel tool_id / Git SHA boundary rewrite.
    pub slot_rewrite_required: bool,
    /// True when cross-account thinking signature filtering is needed.
    pub needs_signature_strip: bool,
    /// True on the same-slot 1-shot retry after Anthropic 400 `Advisor tool result content could
    /// not be processed`: strip every replayed `advisor_tool_result` with its paired
    /// `server_tool_use(name="advisor")`.
    #[serde(default)]
    pub needs_advisor_strip: bool,
    /// Sticky-rejected beta tokens learned for this account/slot.
    pub sticky_rejected_betas: Vec<String>,
    /// Optional Feistel seed for `tool_use_id` mapping.
    pub tool_id_seed: Option<CompactString>,
    /// Optional virtual workspace path in the target slot.
    pub virtual_cwd: Option<String>,
    /// Target slot's effective OS family (`"linux" | "darwin" | "win32"`), derived from
    /// `computer_os` / `target_computer_os` / `machine_profile.os_family` (preserving non-Linux
    /// KVM profiles when configured, defaulting to `"linux"` for legacy KVM slots).
    #[serde(default)]
    pub slot_os_family: Option<CompactString>,
    /// Target slot's effective workspace root (e.g. `/home/<user>/work`, `/Users/<user>/work`,
    /// `C:\Users\<user>\work`), used to auto-derive `<effective_work_root>/<project_slug>`
    /// when a cross-OS `caller_cwd` arrives without an explicit `virtual_cwd`.
    #[serde(default)]
    pub effective_work_root: Option<String>,
    /// Actual Linux guest/container `HOME` derived from `fingerprint.username` (`/home/<user>`),
    /// which may differ from `effective_work_root`'s `machine_profile` persona username.
    #[serde(default)]
    pub slot_guest_home: Option<String>,
    /// True when the target CRAG kernel advertises `caller_cwd_memory_align_v1` (deriving
    /// `# Memory` from `caller_cwd` rather than legacy slot `effective_work_root`), allowing
    /// same-OS under-home requests to skip legacy memory reverse aliases and keep the
    /// zero-JSON-parse SSE fast path.
    #[serde(default)]
    pub crag_memory_aligns_to_caller_cwd: bool,
    /// True only when the running CRAG worker reported `caller_paths_verbatim_v1` in its live
    /// health (vm2api#4806): it shows the forwarded caller cwd verbatim on every OS pairing and
    /// takes `# Memory` from a forwarded client memory dir, so the gateway forwards the client cwd
    /// unmapped and records no slot-path reverse aliases. False = old (or unknown) kernel.
    #[serde(default)]
    pub crag_caller_paths_verbatim: bool,
    /// True when VM/KVM 2-layer home-path unification is enabled for this slot
    /// (`routing.compatibility.home_path_unify == true`), unifying inbound caller home paths
    /// (macOS, Linux, Windows, WSL) into the target slot's OS account directory and restoring
    /// them symmetrically in responses and tool calls.
    #[serde(default)]
    pub home_path_unify: bool,
    /// Optional persona preset (`official` | `official_full` | `zero` | `custom`).
    pub persona_preset: Option<CompactString>,
    /// Optional target model override (e.g. from `Downgrade` gate or `endpoint.model_map`).
    pub model_override: Option<String>,
    /// Optional previous Anthropic `message.id` (`msg_...`) for `--resume` / multi-turn `diagnostics.previous_message_id`.
    #[serde(default)]
    pub previous_message_id: Option<String>,
    /// Optional pool-level override for Anthropic thinking-signature pool replacement
    /// (populated only for `zero_inject` pools):
    /// - `None`: inherit global `routing.anthropic.thinking_signature_pool` (`enabled` + `account_ids`)
    /// - `Some(true)`: force enable when global signature library is non-empty
    /// - `Some(false)`: force disable even when global `enabled` is true
    #[serde(default)]
    pub thinking_signature_replace_override: Option<bool>,
    /// The API key and session this request belongs to, hashed. Empty without a stable session.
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

    /// Hard exemption 1: API-Direct never runs brand scrubbing or Gemini WAF v2.
    pub fn is_exempt_api_direct(&self) -> bool {
        self.channel.is_api_direct()
    }

    /// Hard exemption 2: Verified official CC passthrough (when not in `fixed_official` mode)
    /// never runs third-party brand scrubbing or persona replacement.
    pub fn is_exempt_official_cc_passthrough(&self) -> bool {
        matches!(
            self.channel,
            TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
        ) && self.official_passthrough
            && !self.fixed_official
    }

    /// C1 binding guard: `RawFastPath` zero-clone forwarding may ONLY be evaluated *after*
    /// `acquire()` and MUST fall back to `AttemptDraft` if `attempt > 1` or `slot_switched`.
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
