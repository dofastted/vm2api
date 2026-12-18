//! Codex OAuth Native Responses Builder (`CodexOAuthBuilder`), `kin-codex-kernel` UDS envelope,
//! and upstream Responses SSE event decoder (`ResponsesUpstreamEventDecoder`).
//!
//! Physically separated from [`crate::api_direct::OpenAiApiDirectBuilder`] per C2:
//! - Hard-omits `max_tokens` / `max_output_tokens` / `max_completion_tokens` / `temperature` /
//!   `prompt_cache_retention`.
//! - Coerces `input` to a flat JSON array (never a string).
//! - Maps `-fast` model aliases to base model + `service_tier: "priority"`.
//! - Normalizes `reasoning.effort` against the Codex whitelist (`low`/`medium`/`high`/`xhigh`/
//!   `max`/`ultra`, default `"medium"`, omitting `reasoning` on `none`/`off`).
//! - Downgrades tools with `"strict": false` when [`UnfitFeatureCache`] records an
//!   `UnsatisfiableToolSchema` hit.
//! - Locks `stream: true` and `store: false`.
//! - Builds the `/internal/v1/codex/responses` UDS envelope (`13` allowlisted headers +
//!   `x-codex-routing-hint` + `session` + `account{ref,env_generation}` + `options`).

use crate::{
    BuildError, DecodeError, OutboundRequest, PlatformBuilder, UnfitFeatureCache, UnfitFeatureKey,
    UpstreamEventDecoder,
};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CanonicalStreamError, DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock,
    FlatMedia, FlatRole, FlatStopReason, FlatStreamEvent, FlatToolDef, FlatUsage, MediaKind,
    MediaSource, OfficialHarnessKind, SealedBlob, SlotContext, SystemDirective, ThinkingMode,
    ToolChoice, VendorProto, WireProtocol, extract_custom_tool_raw_input,
};
use gateway_proto::wire::error_localize::is_context_length_exceeded_message;
use gateway_proto::wire::openai_responses::{
    codex_encrypted_content_allowed_on_account, is_responses_video_item,
    record_codex_encrypted_content_owner, sanitize_codex_client_metadata_map,
    serialize_ascii_json_string,
};
use http::{HeaderMap, HeaderName, HeaderValue};
use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::json;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, LazyLock};

/// Allowlisted downstream headers forwarded to `kin-codex-kernel` (aligned with `codex-proxy-rs`
/// `transport/headers.rs` & `kin-codex-kernel/crates/upstream/src/headers.rs`).
/// Authorization and installation identity are attached inside `kin-codex-kernel` itself and never
/// forwarded verbatim from callers.
pub const CODEX_KERNEL_HEADER_ALLOWLIST: [&str; 21] = [
    "openai-beta",
    "session-id",
    "thread-id",
    "traceparent",
    "tracestate",
    "x-client-request-id",
    "x-codex-beta-features",
    "x-codex-exclude",
    "x-codex-exclude-stream-fields",
    "x-codex-guardian",
    "x-codex-guardian-role",
    "x-codex-installation-id",
    "x-codex-parent-thread-id",
    "x-codex-turn-id",
    "x-codex-turn-metadata",
    "x-codex-turn-state",
    "x-codex-window-id",
    "x-openai-internal-codex-responses-lite",
    "x-openai-memgen-request",
    "x-openai-subagent",
    "x-responsesapi-include-timing-metrics",
];

/// Supported active Codex reasoning effort levels (`src/lib/protocol/codex-convert.mjs`).
pub const CODEX_ACTIVE_REASONING_EFFORTS: [&str; 6] =
    ["low", "medium", "high", "xhigh", "max", "ultra"];

/// Default Codex reasoning effort when caller omits or supplies an unknown non-disabled effort.
pub const DEFAULT_CODEX_REASONING_EFFORT: &str = "medium";

/// Official Codex sends the persistent tier as `reasoning.effort: "disabled"`. It is a wire
/// level, not an omission like `none` / `off`, so the native Responses dialect keeps it.
pub const PERSISTENT_CODEX_REASONING_EFFORT: &str = "disabled";

/// Standard UDS endpoint path on `kin-codex-kernel`.
pub const CODEX_KERNEL_RESPONSES_PATH: &str = "/internal/v1/codex/responses";

/// Packed UDS endpoint path on `kin-codex-kernel`.
pub const CODEX_KERNEL_RESPONSES_PACKED_PATH: &str = "/internal/v1/codex/responses/packed";

/// Official Codex WebSocket v2 beta header value (`codex-kernel/upstream/headers.rs`).
pub const WEBSOCKET_BETA: &str = "responses_websockets=2026-02-06";

/// Official Codex Responses default excluded response fields (`codex-rs/core/src/client.rs`).
pub const DEFAULT_CODEX_EXCLUDE: &str = "tools,usage.attribution";

/// Official Codex Responses default excluded stream fields (`codex-rs/core/src/client.rs`).
pub const DEFAULT_CODEX_EXCLUDE_STREAM_FIELDS: &str =
    "delta.sequence_number,reasoning.added.encrypted_content";

/// Official Codex interactive TUI originator & wire version baseline.
pub const DEFAULT_CODEX_ORIGINATOR: &str = "codex-tui";
pub const DEFAULT_CODEX_VERSION: &str = "0.177.4";
pub const DEFAULT_CODEX_USER_AGENT: &str =
    "codex-tui/0.177.4 (Debian 12.0.0; x86_64) xterm-256color (codex-tui; 0.177.4)";

/// O(1) lookup set of managed identity, auth, and transport headers that MUST NEVER be forwarded
/// verbatim from downstream callers (`codex-proxy-rs/transport/headers.rs` + `codex-kernel`).
static MANAGED_CODEX_HEADERS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        "authorization",
        "x-api-key",
        "x-openai-actor-authorization",
        "cookie",
        "cookie2",
        "chatgpt-account-id",
        "chatgpt-project-id",
        "openai-organization",
        "openai-project",
        "x-codex-installation-id",
        "x-openai-internal-codex-residency",
        "x-openai-account-routing-override",
        "x-oai-attestation",
        "x-oai-is",
        "x-oai-is-update",
        "originator",
        "user-agent",
        "version",
        "openai-beta",
        "x-codex-routing-hint",
    ])
});

/// Returns `true` if `name` is a gateway-managed identity/auth/transport header that must be
/// stripped from downstream callers and synthesized strictly from the selected slot/account.
#[inline]
pub fn is_managed_codex_header(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    MANAGED_CODEX_HEADERS.contains(lower.as_str())
}

/// Strongly-typed Codex OAuth `/v1/responses` payload (excludes `temperature` & `max_*tokens`, C2).
///
/// When `raw_passthrough` is `Some`, serialization emits that order-preserving JSON map verbatim
/// so native OpenAI Responses / Responses Lite requests retain 1:1 official Codex CLI wire layout
/// (`developer` message array, `input[].additional_tools`, `configuration_update`, `tool_choice`,
/// `client_metadata`, `generate: false`, etc.), while the typed fields act as synchronized views
/// for logging, header derivation, and metadata helpers.
#[derive(Clone, Debug, Deserialize)]
pub struct CodexOAuthPayload {
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub input: Vec<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tools: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_choice: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub parallel_tool_calls: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reasoning: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub text: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub prompt_cache_key: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub include: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub client_metadata: Option<Value>,
    #[serde(default)]
    pub store: bool,
    #[serde(default)]
    pub stream: bool,
    /// Order-preserving native OpenAI Responses / Responses Lite JSON object when passthrough
    /// succeeded without IR reconstruction.
    #[serde(skip)]
    pub raw_passthrough: Option<Map<String, Value>>,
}

impl Serialize for CodexOAuthPayload {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Some(raw) = &self.raw_passthrough {
            return raw.serialize(serializer);
        }
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("model", &self.model)?;
        if let Some(ref v) = self.instructions {
            map.serialize_entry("instructions", v)?;
        }
        map.serialize_entry("input", &self.input)?;
        if !self.tools.is_empty() {
            map.serialize_entry("tools", &self.tools)?;
        }
        if let Some(ref v) = self.tool_choice {
            map.serialize_entry("tool_choice", v)?;
        }
        if let Some(ref v) = self.parallel_tool_calls {
            map.serialize_entry("parallel_tool_calls", v)?;
        }
        if let Some(ref v) = self.reasoning {
            map.serialize_entry("reasoning", v)?;
        }
        if let Some(ref v) = self.text {
            map.serialize_entry("text", v)?;
        }
        if let Some(ref v) = self.service_tier {
            map.serialize_entry("service_tier", v)?;
        }
        if let Some(ref v) = self.prompt_cache_key {
            map.serialize_entry("prompt_cache_key", v)?;
        }
        if !self.include.is_empty() {
            map.serialize_entry("include", &self.include)?;
        }
        if let Some(ref v) = self.client_metadata {
            map.serialize_entry("client_metadata", v)?;
        }
        map.serialize_entry("store", &self.store)?;
        map.serialize_entry("stream", &self.stream)?;
        map.end()
    }
}

impl CodexOAuthPayload {
    #[inline]
    pub fn is_raw_passthrough(&self) -> bool {
        self.raw_passthrough.is_some()
    }

    /// Synchronizes `prompt_cache_key` into both the typed field and `raw_passthrough` (if active),
    /// optionally stripping legacy `conversation_id` / `session_id` aliases.
    pub fn set_prompt_cache_key(&mut self, key: Option<String>, strip_session_aliases: bool) {
        self.prompt_cache_key = key.clone();
        if let Some(raw) = self.raw_passthrough.as_mut() {
            match key {
                Some(k) if !k.trim().is_empty() => {
                    raw.insert("prompt_cache_key".to_owned(), Value::String(k));
                }
                _ => {
                    raw.remove("prompt_cache_key");
                }
            }
            if strip_session_aliases {
                raw.remove("conversation_id");
                raw.remove("session_id");
            }
        }
    }

    /// Returns a trimmed non-empty string value from `client_metadata[key]` across either
    /// `raw_passthrough` or the typed `client_metadata` field.
    pub fn client_metadata_str(&self, key: &str) -> Option<&str> {
        let cm = self
            .raw_passthrough
            .as_ref()
            .and_then(|raw| raw.get("client_metadata"))
            .or(self.client_metadata.as_ref())
            .and_then(Value::as_object)?;
        cm.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Returns `true` if the payload declares tools either at top-level `tools[]` or via
    /// `input[].type == "additional_tools"`.
    pub fn has_any_tools(&self) -> bool {
        if !self.tools.is_empty() {
            return true;
        }
        if let Some(raw) = self.raw_passthrough.as_ref() {
            if raw
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                return true;
            }
            if raw
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("type").and_then(Value::as_str) == Some("additional_tools")
                            && item
                                .get("tools")
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty())
                    })
                })
            {
                return true;
            }
        }
        false
    }

    /// Returns the effective `reasoning` object for logging/telemetry, honoring the latest
    /// `input[].type == "configuration_update"` override before top-level `reasoning`.
    pub fn effective_reasoning(&self) -> Option<&Value> {
        if let Some(raw) = self.raw_passthrough.as_ref() {
            if let Some(items) = raw.get("input").and_then(Value::as_array) {
                for item in items.iter().rev() {
                    if item.get("type").and_then(Value::as_str) == Some("configuration_update") {
                        if let Some(r) = item.get("reasoning").filter(|v| v.is_object()) {
                            return Some(r);
                        }
                    }
                }
            }
            if let Some(r) = raw.get("reasoning").filter(|v| v.is_object()) {
                return Some(r);
            }
        }
        self.reasoning.as_ref()
    }

    /// Returns `true` if forwarding `x-openai-internal-codex-responses-lite: true` is consistent
    /// with this outbound body:
    /// - Always `true` when `raw_passthrough` preserved the native Responses Lite body verbatim.
    /// - For IR-rebuilt payloads, only `true` on native `OpenAiResponses` inputs where IR did NOT
    ///   collapse `developer` messages into top-level `instructions` or hoist `additional_tools`
    ///   into top-level `tools`.
    pub fn is_responses_lite_consistent(&self, inbound_proto: WireProtocol) -> bool {
        if let Some(raw) = &self.raw_passthrough {
            let top_tools_empty = raw
                .get("tools")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty);
            return self.instructions.is_none() && top_tools_empty;
        }
        inbound_proto == WireProtocol::OpenAiResponses
            && self.instructions.is_none()
            && self.tools.is_empty()
    }
}

/// Session continuity block inside [`CodexKernelEnvelope`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodexKernelSession {
    pub session_id: Option<String>,
    pub previous_response_id: Option<String>,
}

/// Shared ABI2 account generation block inside [`CodexKernelEnvelope`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodexKernelAccount {
    #[serde(rename = "ref")]
    pub account_ref: String,
    pub env_generation: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub binding_generation: Option<u64>,
}

/// Runtime slot identity, telemetry, & WebSocket replay options inside [`CodexKernelEnvelope`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodexKernelOptions {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub installation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub client_environment: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub telemetry_runtime: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub upstream_transport: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub client_features: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub analytics: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ws_replay: Option<Value>,
}

impl CodexKernelOptions {
    pub fn is_empty(&self) -> bool {
        self.installation_id.is_none()
            && self.client_environment.is_none()
            && self.telemetry_runtime.is_none()
            && self.user_agent.is_none()
            && self.upstream_transport.is_none()
            && self.client_features.is_none()
            && self.analytics.is_none()
            && self.ws_replay.is_none()
    }
}

/// Strongly-typed UDS request envelope sent to `kin-codex-kernel` (`/internal/v1/codex/responses`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CodexKernelEnvelope {
    pub body: CodexOAuthPayload,
    pub headers: BTreeMap<String, String>,
    pub stream: bool,
    pub session: CodexKernelSession,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub request_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub account: Option<CodexKernelAccount>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub options: Option<CodexKernelOptions>,
}

/// Per-attempt configuration for assembling [`CodexKernelEnvelope`] alongside [`CodexOAuthPayload`].
#[derive(Clone, Debug, Default)]
pub struct CodexKernelEnvelopeConfig {
    pub inbound_headers: HeaderMap,
    pub session_id: Option<String>,
    pub request_id: Option<String>,
    pub account: Option<CodexKernelAccount>,
    pub options: CodexKernelOptions,
    pub use_packed: bool,
    /// Original parsed inbound JSON body for native OpenAI Responses / Responses Lite 1:1
    /// passthrough (used only when `inbound_proto == OpenAiResponses` and `!responses_prev_expanded`).
    pub raw_inbound_body: Option<Value>,
}

/// Step 4 Codex OAuth native Responses builder (exclusively for `kin-codex-kernel` OAuth slots, C2).
#[derive(Clone, Debug, Default)]
pub struct CodexOAuthBuilder {
    /// When `true` (`instructions_kept`), leading directives are emitted as a leading
    /// `role: "developer"` message item inside `input[]` (preserving native Responses item layout)
    /// instead of collapsing all leading directives into top-level `instructions`.
    pub instructions_kept: bool,
    /// Optional shared TTL-bounded capability downgrade cache (`UnsatisfiableToolSchema` -> `strict: false`).
    pub unfit_cache: Option<Arc<UnfitFeatureCache>>,
    /// Optional `kin-codex-kernel` UDS envelope parameters.
    pub envelope_config: CodexKernelEnvelopeConfig,
}

impl CodexOAuthBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_instructions_kept(mut self, instructions_kept: bool) -> Self {
        self.instructions_kept = instructions_kept;
        self
    }

    pub fn with_unfit_cache(mut self, cache: Arc<UnfitFeatureCache>) -> Self {
        self.unfit_cache = Some(cache);
        self
    }

    pub fn with_envelope_config(mut self, envelope_config: CodexKernelEnvelopeConfig) -> Self {
        self.envelope_config = envelope_config;
        self
    }

    /// Assembles a strongly-typed [`CodexKernelEnvelope`] for `/internal/v1/codex/responses`.
    pub fn build_kernel_envelope(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
        payload: CodexOAuthPayload,
    ) -> CodexKernelEnvelope {
        let session_id = self
            .envelope_config
            .session_id
            .clone()
            .or_else(|| {
                draft
                    .passthrough()
                    .extra_fields
                    .get("outbound_session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| draft.passthrough().prompt_cache_key.clone())
            .or_else(|| draft.facts().session_key.clone());

        let switched_or_purified = ctx.slot_switched || ctx.session_purified;
        let session = CodexKernelSession {
            session_id,
            previous_response_id: if switched_or_purified {
                None
            } else {
                draft.passthrough().previous_response_id.clone()
            },
        };

        let mut payload = payload;
        let mut headers = build_codex_kernel_headers_for_slot_with_proto(
            &self.envelope_config.inbound_headers,
            &draft.passthrough().extra_fields,
            &payload,
            &session,
            Some(ctx),
            draft.facts().inbound_proto,
        );

        let account = self.envelope_config.account.clone().or_else(|| {
            let extra = &draft.passthrough().extra_fields;
            let env_gen = extra.get("env_generation").and_then(Value::as_u64)?;
            if env_gen == 0 {
                return None;
            }
            let acct_ref = extra
                .get("account_ref")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .or_else(|| (!ctx.slot_id.is_empty()).then(|| ctx.slot_id.to_string()))
                .or_else(|| (!ctx.account_id.is_empty()).then(|| ctx.account_id.to_string()))?;
            let binding_gen = extra.get("binding_generation").and_then(Value::as_u64);
            Some(CodexKernelAccount {
                account_ref: acct_ref,
                env_generation: env_gen,
                binding_generation: binding_gen,
            })
        });

        let extra = &draft.passthrough().extra_fields;
        let request_id = self
            .envelope_config
            .request_id
            .clone()
            .or_else(|| {
                extra
                    .get("request_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| headers.get("x-client-request-id").cloned());

        let mut opts = self.envelope_config.options.clone();
        if opts.installation_id.is_none() && !switched_or_purified {
            opts.installation_id = extra
                .get("installation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned);
        }
        if opts.client_environment.is_none() {
            opts.client_environment = extra.get("client_environment").cloned();
        }
        if opts.telemetry_runtime.is_none() {
            opts.telemetry_runtime = extra.get("telemetry_runtime").cloned();
        }
        if opts
            .user_agent
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            opts.user_agent = extra
                .get("user_agent")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if opts
            .upstream_transport
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            opts.upstream_transport = extra
                .get("upstream_transport")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
        }
        if opts.client_features.is_none() {
            opts.client_features = extra.get("client_features").and_then(Value::as_bool);
        }
        if opts.analytics.is_none() {
            opts.analytics = extra.get("analytics").and_then(Value::as_bool);
        }
        if switched_or_purified {
            opts.ws_replay = None;
        } else if opts.ws_replay.is_none() {
            opts.ws_replay = extra.get("ws_replay").cloned();
        }

        // When `client_features` is explicitly enabled and we have a UUID installation_id,
        // synthesize `client_metadata` and rewrite `x-codex-turn-metadata.installation_id`.
        // Note: intentionally leave `client_environment` / `telemetry_runtime` as `None` when
        // unset so `codex_uds.rs::inject_codex_identity_options` can fill per-slot
        // `computer-profile.json` values instead of stomping them with hardcoded Debian defaults.
        if opts.client_features == Some(true) {
            let seed = if !ctx.slot_id.is_empty() {
                ctx.slot_id.as_str()
            } else if !ctx.account_id.is_empty() {
                ctx.account_id.as_str()
            } else {
                "codex-default-slot"
            };
            let device_uuid = ensure_uuid_v4_installation_id(opts.installation_id.as_deref(), seed);
            opts.installation_id = Some(device_uuid.clone());
            inject_codex_client_metadata(
                &mut payload,
                &mut headers,
                &device_uuid,
                DEFAULT_CODEX_ORIGINATOR,
                session.session_id.as_deref(),
                request_id.as_deref(),
                true,
            );
        } else if opts.client_features == Some(false) {
            inject_codex_client_metadata(
                &mut payload,
                &mut headers,
                "",
                DEFAULT_CODEX_ORIGINATOR,
                session.session_id.as_deref(),
                request_id.as_deref(),
                false,
            );
        }

        CodexKernelEnvelope {
            body: payload,
            headers,
            stream: true,
            session,
            request_id,
            account,
            options: (!opts.is_empty()).then_some(opts),
        }
    }

    /// Attempts to construct a 1:1 native OpenAI Responses / Responses Lite passthrough payload
    /// from `envelope_config.raw_inbound_body`, preserving exact wire order, separate `developer`
    /// messages, `input[].additional_tools`, `configuration_update`, `compaction_trigger`,
    /// `tool_choice`, `client_metadata`, `generate: false`, and unknown fields without rebuilding
    /// through the flat IR.
    #[allow(clippy::too_many_arguments)]
    fn try_build_native_responses_passthrough(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
        resolved_model: &str,
        service_tier: Option<&str>,
        target_scope: &str,
        force_compatible_tools: bool,
        responses_lite_header: bool,
    ) -> Option<CodexOAuthPayload> {
        if draft.facts().inbound_proto != WireProtocol::OpenAiResponses
            || draft.passthrough().responses_prev_expanded
            || ctx.redaction_enabled
            || !draft.id_map.tool_name_restore_map().is_empty()
            || draft.id_map.has_tool_param_rewrites()
            || draft.id_map.has_text_rewrites()
            || draft
                .params()
                .response_format
                .as_ref()
                .and_then(crate::enum_response_format_values)
                .is_some()
            || draft
                .passthrough()
                .extra_fields
                .contains_key("pool_prompt_text")
            || draft.directives().iter().any(|d| {
                d.origin
                    == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
                    && d.text
                        .trim_start()
                        .starts_with("x-anthropic-billing-header:")
            })
        {
            return None;
        }
        let raw_val = self.envelope_config.raw_inbound_body.as_ref()?;
        let mut obj = unwrap_native_responses_object(raw_val)?;
        let is_native_responses_shape = obj.contains_key("input")
            || obj.contains_key("previous_response_id")
            || obj.get("generate").and_then(Value::as_bool) == Some(false);
        if !is_native_responses_shape {
            return None;
        }

        let switched_or_purified = ctx.slot_switched || ctx.session_purified;

        // 1. Model & service_tier normalization (including `-fast` -> `priority`).
        obj.insert("model".to_owned(), Value::String(resolved_model.to_owned()));
        if let Some(tier) = service_tier.map(str::trim).filter(|s| !s.is_empty()) {
            obj.insert("service_tier".to_owned(), Value::String(tier.to_owned()));
        } else if obj
            .get("service_tier")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("fast"))
        {
            obj.insert(
                "service_tier".to_owned(),
                Value::String("priority".to_owned()),
            );
        }

        // 2. Strip caller-sensitive, internal control, and Codex-rejected top-level keys.
        obj.retain(|k, _| !is_codex_passthrough_stripped_key(k));
        if let Some(Value::Object(meta_obj)) = obj.get_mut("metadata") {
            meta_obj.retain(|k, _| {
                !matches!(
                    k.trim().to_ascii_lowercase().as_str(),
                    "user_id" | "device_id" | "installation_id"
                )
            });
            if meta_obj.is_empty() {
                obj.remove("metadata");
            }
        }
        if let Some(Value::Object(so)) = obj.get_mut("stream_options") {
            so.remove("include_usage");
            if so.is_empty() {
                obj.remove("stream_options");
            }
        }
        if obj
            .get("truncation")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("disabled"))
        {
            obj.remove("truncation");
        }
        if obj
            .get("stop_sequences")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            obj.remove("stop_sequences");
        }
        if obj
            .get("prompt_cache_options")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            obj.remove("prompt_cache_options");
        }

        // 3. Session continuity & failover hygiene (`client_metadata`, `previous_response_id`,
        //    `prompt_cache_key`).
        if switched_or_purified {
            obj.remove("previous_response_id");
            obj.remove("conversation_id");
            obj.remove("session_id");
            obj.remove("thread_id");
        }
        if let Some(pck) = draft
            .passthrough()
            .prompt_cache_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("prompt_cache_key".to_owned(), Value::String(pck.to_owned()));
        }
        if obj.get("client_metadata").is_some_and(|v| !v.is_object()) {
            obj.remove("client_metadata");
        }
        if let Some(Value::Object(cm_obj)) = obj.get_mut("client_metadata") {
            sanitize_codex_client_metadata_map(cm_obj, switched_or_purified);
            if cm_obj.is_empty() {
                obj.remove("client_metadata");
            }
        }

        // 4. Normalize `input` in-place while preserving item types, ordering, and unmerged
        //    `developer` / `user` / `additional_tools` / `configuration_update` items.
        if let Some(input_val) = obj.get_mut("input") {
            if let Some(text) = input_val.as_str() {
                *input_val = Value::Array(vec![json!({
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": text }]
                })]);
            }
            if let Some(items) = input_val.as_array_mut() {
                sanitize_native_codex_input_items(
                    items,
                    ctx,
                    switched_or_purified,
                    self.unfit_cache.as_deref(),
                    target_scope,
                    force_compatible_tools,
                );
            }
        }

        // 5. Normalize `web_search_preview*` aliases and compensate missing `web_search` tool
        //    declarations when `web_search_call` appears in `input[]`.
        if let Some(Value::Array(tools_arr)) = obj.get_mut("tools") {
            normalize_search_tool_aliases_in_array(tools_arr);
            apply_unfit_strict_downgrade_in_tool_array(
                tools_arr,
                self.unfit_cache.as_deref(),
                target_scope,
                force_compatible_tools,
            );
        }
        if let Some(tc_val) = obj.get_mut("tool_choice") {
            normalize_search_tool_choice_value(tc_val);
        }
        let lite_from_cm = obj
            .get("client_metadata")
            .and_then(Value::as_object)
            .and_then(|cm| cm.get("ws_request_header_x_openai_internal_codex_responses_lite"))
            .and_then(Value::as_str)
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
        compensate_missing_web_search_tool(&mut obj, responses_lite_header || lite_from_cm);

        // 6. Reasoning capability downgrade & `none`/`off` omission (preserving official
        //    `effort: "disabled"`, `summary`, omitted `reasoning`, and `configuration_update`).
        let reasoning_unfit = self.unfit_cache.as_deref().is_some_and(|cache| {
            [target_scope, "codex_vm"].iter().any(|scope| {
                ["reasoning", "reasoning_effort"].iter().any(|field| {
                    cache.is_unfit(&UnfitFeatureKey::UnsupportedField {
                        target_scope: CompactString::new(*scope),
                        model: CompactString::new(resolved_model),
                        field_name: CompactString::const_new(field),
                    })
                })
            })
        });
        let reasoning_explicit_omit = obj
            .get("reasoning")
            .and_then(Value::as_object)
            .and_then(|r| r.get("effort"))
            .and_then(Value::as_str)
            .is_some_and(|e| {
                let t = e.trim();
                t.eq_ignore_ascii_case("none") || t.eq_ignore_ascii_case("off")
            });
        if reasoning_unfit || reasoning_explicit_omit {
            obj.remove("reasoning");
            if let Some(Value::Array(inc)) = obj.get_mut("include") {
                inc.retain(|v| v.as_str().map(str::trim) != Some("reasoning.encrypted_content"));
                if inc.is_empty() {
                    obj.remove("include");
                }
            }
        }

        // 7. C2 hard invariants: Codex OAuth always locks `store: false` and `stream: true`.
        obj.insert("store".to_owned(), Value::Bool(false));
        obj.insert("stream".to_owned(), Value::Bool(true));

        // 8. Populate synchronized typed shadow fields on `CodexOAuthPayload`.
        let effective_service_tier = obj
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let effective_pck = obj
            .get("prompt_cache_key")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let effective_instructions = obj
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let effective_reasoning = obj.get("reasoning").cloned();
        let effective_text = obj.get("text").cloned();
        let effective_tool_choice = obj.get("tool_choice").cloned();
        let effective_ptc = obj.get("parallel_tool_calls").and_then(Value::as_bool);
        let effective_client_metadata = obj.get("client_metadata").cloned();
        let effective_include = obj
            .get("include")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        Some(CodexOAuthPayload {
            model: resolved_model.to_owned(),
            instructions: effective_instructions,
            input: Vec::new(),
            tools: Vec::new(),
            tool_choice: effective_tool_choice,
            parallel_tool_calls: effective_ptc,
            reasoning: effective_reasoning,
            text: effective_text,
            service_tier: effective_service_tier,
            prompt_cache_key: effective_pck,
            include: effective_include,
            client_metadata: effective_client_metadata,
            store: false,
            stream: true,
            raw_passthrough: Some(obj),
        })
    }
}

impl PlatformBuilder for CodexOAuthBuilder {
    type NativePayload = CodexOAuthPayload;

    fn builder_name(&self) -> &'static str {
        "codex_oauth_responses"
    }

    fn fill(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<OutboundRequest<Self::NativePayload>, BuildError> {
        let raw_model = ctx
            .model_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| draft.effective_model())
            .trim();
        if raw_model.is_empty() {
            return Err(BuildError::InvalidDraft(
                "CodexOAuthBuilder requires a non-empty target model".to_owned(),
            ));
        }

        let (resolved_model, fast_tier) = resolve_codex_fast_alias(raw_model);
        let service_tier = fast_tier.or_else(|| normalize_codex_service_tier(draft));

        let target_scope = if !ctx.slot_id.is_empty() {
            ctx.slot_id.as_str()
        } else {
            "codex_vm"
        };

        let force_compatible_tools = draft
            .passthrough()
            .extra_fields
            .get("codex_compatible_tools")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let responses_lite = has_codex_responses_lite_header(
            &self.envelope_config.inbound_headers,
            &draft.passthrough().extra_fields,
        );

        let payload = if let Some(native_payload) = self.try_build_native_responses_passthrough(
            draft,
            ctx,
            &resolved_model,
            service_tier.as_deref(),
            target_scope,
            force_compatible_tools,
            responses_lite,
        ) {
            native_payload
        } else {
            let instructions_kept = self.instructions_kept
                || draft
                    .passthrough()
                    .extra_fields
                    .get("instructions_kept")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

            let (instructions, mut input) = build_responses_instructions_and_input_for_slot(
                draft,
                instructions_kept,
                Some(ctx),
            );
            normalize_codex_input_items_compat(&mut input);

            let mut tools = build_codex_function_tools(
                draft,
                self.unfit_cache.as_deref(),
                target_scope,
                force_compatible_tools,
            )?;
            normalize_search_tool_aliases_in_array(&mut tools);
            let mut tool_choice =
                build_responses_tool_choice(draft, !tools.is_empty() || responses_lite);
            if let Some(tc) = tool_choice.as_mut() {
                normalize_search_tool_choice_value(tc);
            }
            let parallel_tool_calls = draft
                .params()
                .parallel_tool_calls
                .filter(|ptc| !tools.is_empty() || (responses_lite && !*ptc));

            let reasoning = build_codex_reasoning(
                draft,
                self.unfit_cache.as_deref(),
                target_scope,
                &resolved_model,
            );
            let text = build_responses_text_config(draft);

            let include = filter_codex_includes(&draft.passthrough().responses_include, &reasoning);
            let client_metadata = draft
                .passthrough()
                .extra_fields
                .get("client_metadata")
                .filter(|v| v.is_object())
                .cloned();

            CodexOAuthPayload {
                model: resolved_model,
                instructions,
                input,
                tools,
                tool_choice,
                parallel_tool_calls,
                reasoning,
                text,
                service_tier,
                prompt_cache_key: draft.passthrough().prompt_cache_key.clone(),
                include,
                client_metadata,
                // C2 hard invariants: Codex OAuth always locks `store: false` and `stream: true`,
                // and physically omits `temperature`, `max_tokens`, and `prompt_cache_retention`.
                store: false,
                stream: true,
                raw_passthrough: None,
            }
        };

        let envelope = self.build_kernel_envelope(draft, ctx, payload);
        let payload = envelope.body.clone();
        let wire_headers = btree_headers_to_header_map(&envelope.headers);
        let endpoint_path = if self.envelope_config.use_packed {
            CompactString::const_new(CODEX_KERNEL_RESPONSES_PACKED_PATH)
        } else {
            CompactString::const_new(CODEX_KERNEL_RESPONSES_PATH)
        };
        let transport_envelope = Some(serde_json::to_value(&envelope)?);

        Ok(OutboundRequest {
            payload,
            headers: wire_headers,
            endpoint_path,
            transport_envelope,
        })
    }
}

/// Computes a deterministic 16-hex FNV-1a signature for `(tool_name, parameters)` so
/// [`UnfitFeatureCache`] can remember tools requiring `"strict": false` across attempts.
pub fn codex_tool_signature_hash(name: &str, parameters: &Value) -> CompactString {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;

    let mut hash = FNV_OFFSET;
    for b in name.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash ^= 0xff;
    hash = hash.wrapping_mul(FNV_PRIME);
    if let Ok(canon) = serde_json::to_vec(parameters) {
        for b in canon {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }
    CompactString::from(format!("{hash:016x}"))
}

/// Records an `UnsatisfiableToolSchema` downgrade entry in `cache` for `(target_scope, name, parameters)`.
pub fn mark_unsatisfiable_tool_schema(
    cache: &UnfitFeatureCache,
    target_scope: &str,
    name: &str,
    parameters: &Value,
) {
    cache.mark_unfit(UnfitFeatureKey::UnsatisfiableToolSchema {
        target_scope: CompactString::new(target_scope),
        tool_signature_hash: codex_tool_signature_hash(name, parameters),
    });
}

fn extract_unsatisfiable_tool_name(error_text: &str) -> Option<String> {
    let lower = error_text.to_ascii_lowercase();
    for marker in [
        "invalid schema for function '",
        "invalid schema for function \"",
        "invalid schema for function `",
        "for function '",
        "for function \"",
        "for function `",
    ] {
        if let Some(pos) = lower.find(marker) {
            let quote = marker.as_bytes()[marker.len() - 1] as char;
            let rest = &error_text[pos + marker.len()..];
            if let Some(end) = rest.find(quote) {
                let name = rest[..end].trim();
                if !name.is_empty() && !name.starts_with("tools[") {
                    return Some(name.to_owned());
                }
            }
        }
    }
    None
}

fn extract_unsatisfiable_tool_index(error_text: &str) -> Option<usize> {
    let lower = error_text.to_ascii_lowercase();
    let start = lower.find("tools[")?;
    let rest = &lower[start + "tools[".len()..];
    let end = rest.find(']')?;
    rest[..end].trim().parse::<usize>().ok()
}

/// Marks offending tool(s) in `cache` using the exact same normalized parameters and
/// per-tool FNV-1a [`codex_tool_signature_hash`] queried by [`build_codex_function_tools`].
///
/// If `error_text` pinpoints a specific tool name or non-namespace `tools[N]` index, only that
/// tool is marked; otherwise every non-custom function tool whose `strict` is not already `false`
/// is marked so the immediate retry downgrades to `"strict": false`.
pub fn mark_unsatisfiable_tools_for_draft(
    cache: &UnfitFeatureCache,
    target_scope: &str,
    draft: &AttemptDraft,
    error_text: &str,
) -> usize {
    struct Candidate {
        trimmed_name: String,
        wire_name: String,
        qualified_upstream_name: String,
        parameters: Value,
        strict_is_false: bool,
        outbound_index: usize,
        inside_namespace: bool,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut ns_positions: HashMap<CompactString, usize> = HashMap::new();
    let mut outbound_len = 0usize;

    for tool in draft.tools() {
        if let Some(srv_ty) = tool.server_tool_type.as_deref() {
            if srv_ty.starts_with("web_search")
                || (tool.raw_server_spec.is_some() && !srv_ty.contains("_202"))
            {
                outbound_len += 1;
            }
            continue;
        }
        let trimmed_name = tool.name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(trimmed_name);
        let ns_opt = tool
            .namespace
            .as_ref()
            .filter(|s| !s.trim().is_empty() && upstream_name == trimmed_name);
        let (wire_name, outbound_index, inside_namespace) = if let Some(ns) = ns_opt {
            let raw_name = tool
                .namespace_raw_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let prefix = format!("{ns}__");
                    trimmed_name.strip_prefix(&prefix).unwrap_or(trimmed_name)
                });
            let pos = if let Some(&existing) = ns_positions.get(ns) {
                existing
            } else {
                let p = outbound_len;
                outbound_len += 1;
                ns_positions.insert(ns.clone(), p);
                p
            };
            (raw_name.to_owned(), pos, true)
        } else {
            let p = outbound_len;
            outbound_len += 1;
            (upstream_name.to_owned(), p, false)
        };

        if tool.custom_tool || wire_name.trim().is_empty() {
            continue;
        }

        let parameters =
            crate::normalize_outbound_tool_input_schema(trimmed_name, &tool.input_schema)
                .unwrap_or_else(|_| {
                    if tool.input_schema.is_object() {
                        tool.input_schema.clone()
                    } else {
                        json!({ "type": "object", "properties": {} })
                    }
                });

        candidates.push(Candidate {
            trimmed_name: trimmed_name.to_owned(),
            wire_name,
            qualified_upstream_name: upstream_name.to_owned(),
            parameters,
            strict_is_false: tool.strict == Some(false),
            outbound_index,
            inside_namespace,
        });
    }

    let mark_candidate = |c: &Candidate| {
        mark_unsatisfiable_tool_schema(cache, target_scope, &c.wire_name, &c.parameters);
        if c.qualified_upstream_name != c.wire_name {
            mark_unsatisfiable_tool_schema(
                cache,
                target_scope,
                &c.qualified_upstream_name,
                &c.parameters,
            );
        }
    };

    if let Some(target_name) = extract_unsatisfiable_tool_name(error_text) {
        let mut matched = 0usize;
        for c in &candidates {
            if c.wire_name == target_name
                || c.qualified_upstream_name == target_name
                || c.trimmed_name == target_name
                || c.wire_name.eq_ignore_ascii_case(&target_name)
                || c.qualified_upstream_name.eq_ignore_ascii_case(&target_name)
                || c.trimmed_name.eq_ignore_ascii_case(&target_name)
            {
                mark_candidate(c);
                matched += 1;
            }
        }
        if matched > 0 {
            return matched;
        }
    }

    if let Some(target_idx) = extract_unsatisfiable_tool_index(error_text) {
        let indexed: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| c.outbound_index == target_idx)
            .collect();
        if indexed.len() == 1 && !indexed[0].inside_namespace {
            mark_candidate(indexed[0]);
            return 1;
        }
        if !indexed.is_empty() {
            for c in &indexed {
                if !c.strict_is_false {
                    mark_candidate(c);
                }
            }
            return indexed.len();
        }
    }

    let mut marked = 0usize;
    for c in &candidates {
        if !c.strict_is_false {
            mark_candidate(c);
            marked += 1;
        }
    }
    if marked == 0 {
        for c in &candidates {
            mark_candidate(c);
            marked += 1;
        }
    }
    marked
}

/// Matches the upstream 400 `invalid_json_schema` / `Unsatisfiable schema` error returned by
/// Codex Responses when an implicit strict function schema cannot be satisfied (`handle-codex.mjs:1658`).
pub fn is_unsatisfiable_schema_error(status: u16, code: &str, message: &str) -> bool {
    status == 400
        && code.trim() == "invalid_json_schema"
        && message.starts_with("Invalid schema for 'tools[")
        && message.contains("Unsatisfiable schema:")
}

/// Normalizes a Codex reasoning effort string:
/// - `Some("none" | "off")` -> `None` (caller explicitly disabled reasoning)
/// - `Some("low" | "medium" | "high" | "xhigh" | "max" | "ultra")` -> `Some(level)`
/// - `None` or any other unrecognized string -> `Some("medium")`
pub fn normalize_codex_reasoning_effort(raw: Option<&str>) -> Option<&'static str> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Some(DEFAULT_CODEX_REASONING_EFFORT);
    };
    let lower = val.to_ascii_lowercase();
    match lower.as_str() {
        "none" | "off" => None,
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        "ultra" => Some("ultra"),
        _ => Some(DEFAULT_CODEX_REASONING_EFFORT),
    }
}

/// Builds the allowlisted `kin-codex-kernel` headers map (`13` allowlisted headers + `session-id` +
/// `x-codex-routing-hint`).
pub fn build_codex_kernel_headers(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
    payload: &CodexOAuthPayload,
    session: &CodexKernelSession,
) -> BTreeMap<String, String> {
    build_codex_kernel_headers_for_slot(inbound_headers, extra_fields, payload, session, None)
}

fn sanitize_turn_metadata_on_switch(raw: &str) -> Option<String> {
    let mut val = serde_json::from_str::<Value>(raw.trim()).ok()?;
    let obj = val.as_object_mut()?;
    for key in [
        "turn_id",
        "thread_id",
        "session_id",
        "window_id",
        "installation_id",
    ] {
        obj.remove(key);
    }
    serialize_ascii_json_string(&val)
}

fn lookup_codex_inbound_header_raw(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
    name: &str,
) -> Option<String> {
    if let Some(v) = inbound_headers.get(name).and_then(|v| v.to_str().ok()) {
        return Some(v.trim().to_owned());
    }
    extra_fields
        .get("inbound_headers")
        .and_then(Value::as_object)
        .and_then(|m| {
            m.iter().find_map(|(k, v)| {
                if k.eq_ignore_ascii_case(name) {
                    v.as_str().map(|s| s.trim().to_owned())
                } else {
                    None
                }
            })
        })
}

fn lookup_codex_inbound_header(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
    name: &str,
) -> Option<String> {
    lookup_codex_inbound_header_raw(inbound_headers, extra_fields, name).filter(|s| !s.is_empty())
}

fn has_codex_responses_lite_header(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
) -> bool {
    lookup_codex_inbound_header(
        inbound_headers,
        extra_fields,
        "x-openai-internal-codex-responses-lite",
    )
    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

pub fn build_codex_kernel_headers_for_slot(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
    payload: &CodexOAuthPayload,
    session: &CodexKernelSession,
    slot_ctx: Option<&SlotContext>,
) -> BTreeMap<String, String> {
    build_codex_kernel_headers_for_slot_with_proto(
        inbound_headers,
        extra_fields,
        payload,
        session,
        slot_ctx,
        WireProtocol::OpenAiResponses,
    )
}

pub fn build_codex_kernel_headers_for_slot_with_proto(
    inbound_headers: &HeaderMap,
    extra_fields: &BTreeMap<String, Value>,
    payload: &CodexOAuthPayload,
    session: &CodexKernelSession,
    slot_ctx: Option<&SlotContext>,
    inbound_proto: WireProtocol,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    for allow_name in CODEX_KERNEL_HEADER_ALLOWLIST {
        if allow_name == "x-codex-installation-id" {
            // Installation identity MUST come exclusively from the selected slot/account, never downstream.
            continue;
        }
        if matches!(
            allow_name,
            "x-codex-exclude" | "x-codex-exclude-stream-fields"
        ) {
            // Preserve explicit empty string `""` opt-out (`codex-proxy-rs` / `kin-codex-kernel`).
            if let Some(v) =
                lookup_codex_inbound_header_raw(inbound_headers, extra_fields, allow_name)
            {
                out.insert(allow_name.to_owned(), v);
            }
            continue;
        }
        if let Some(v) = lookup_codex_inbound_header(inbound_headers, extra_fields, allow_name) {
            out.insert(allow_name.to_owned(), v);
        }
    }

    // Underscore alias fallback (`session_id` -> `session-id`) when canonical `session-id` is absent.
    if !out.contains_key("session-id") {
        if let Some(v) = lookup_codex_inbound_header(inbound_headers, extra_fields, "session_id") {
            out.insert("session-id".to_owned(), v);
        }
    }

    // Fallback `body.client_metadata["x-openai-subagent"]` -> `x-openai-subagent` header.
    if !out.contains_key("x-openai-subagent") {
        if let Some(subagent) = payload.client_metadata_str("x-openai-subagent") {
            out.insert("x-openai-subagent".to_owned(), subagent.to_owned());
        }
    }

    // Responses Lite header-body consistency:
    // - If outbound body is consistent with Responses Lite (`raw_passthrough` or non-contradictory
    //   IR), preserve the header or promote from WS `client_metadata` on HTTP fallback.
    // - If IR rebuild collapsed `instructions` / hoisted `tools` / translated non-Responses,
    //   strip `x-openai-internal-codex-responses-lite` so header and body never disagree.
    if payload.is_responses_lite_consistent(inbound_proto) {
        if !out.contains_key("x-openai-internal-codex-responses-lite") {
            if let Some(ws_lite) = payload
                .client_metadata_str("ws_request_header_x_openai_internal_codex_responses_lite")
            {
                out.insert(
                    "x-openai-internal-codex-responses-lite".to_owned(),
                    ws_lite.to_owned(),
                );
            }
        }
    } else {
        out.remove("x-openai-internal-codex-responses-lite");
    }

    if let Some(sid) = session
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.insert("session-id".to_owned(), sid.to_owned());
    }

    let switched_or_purified = slot_ctx.is_some_and(|c| c.slot_switched || c.session_purified);
    if switched_or_purified {
        out.remove("x-codex-turn-state");
        out.remove("x-codex-installation-id");
        out.remove("x-client-request-id");
        out.remove("x-codex-turn-id");
        out.remove("x-codex-parent-thread-id");
        out.remove("traceparent");
        out.remove("tracestate");
        if let Some(raw_meta) = out.remove("x-codex-turn-metadata") {
            if let Some(sanitized_meta) = sanitize_turn_metadata_on_switch(&raw_meta) {
                out.insert("x-codex-turn-metadata".to_owned(), sanitized_meta);
            }
        }
        if let Some(sid) = session
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if out.contains_key("thread-id") {
                out.insert("thread-id".to_owned(), sid.to_owned());
            }
            if out.contains_key("x-codex-window-id") {
                out.insert("x-codex-window-id".to_owned(), format!("{sid}:0"));
            }
        } else {
            out.remove("x-codex-window-id");
        }
    }

    let model = payload.model.trim();
    if !model.is_empty() && !is_codex_guardian_sampler_headers(&out) {
        let tier = payload
            .service_tier
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let routing_hint =
            if !tier.is_empty() && !matches!(tier.as_str(), "default" | "standard" | "auto") {
                format!("model={model};tier={tier}")
            } else {
                format!("model={model}")
            };
        out.insert("x-codex-routing-hint".to_owned(), routing_hint);
    }

    out
}

fn btree_headers_to_header_map(src: &BTreeMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(src.len());
    for (k, v) in src {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }
    map
}

/// Resolves `<model>-fast` aliases (preserving optional `namespace/` prefix) to `<model>` +
/// `Some("priority")` (`codex-convert.mjs` `normalizeFastAliasBody`).
pub fn resolve_codex_fast_alias(model: &str) -> (String, Option<String>) {
    let trimmed = model.trim();
    let mut segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    let Some(&last) = segments.last() else {
        return (trimmed.to_owned(), None);
    };
    if last.len() > 5 && last.as_bytes()[last.len() - 5..].eq_ignore_ascii_case(b"-fast") {
        let base = &last[..last.len() - 5];
        if !base.is_empty() {
            let owned_base = base.to_owned();
            if segments.len() == 1 {
                return (owned_base, Some("priority".to_owned()));
            }
            let last_idx = segments.len() - 1;
            segments[last_idx] = base;
            return (segments.join("/"), Some("priority".to_owned()));
        }
    }
    (trimmed.to_owned(), None)
}

fn normalize_codex_service_tier(draft: &AttemptDraft) -> Option<String> {
    let raw = draft
        .params()
        .service_tier
        .as_deref()
        .or_else(|| {
            draft
                .passthrough()
                .extra_fields
                .get("service_tier")
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if raw.eq_ignore_ascii_case("fast") {
        Some("priority".to_owned())
    } else if draft.facts().inbound_proto != WireProtocol::OpenAiResponses
        && (raw.eq_ignore_ascii_case("auto") || raw.eq_ignore_ascii_case("default"))
    {
        // Translated requests follow Codex client omission of default/auto service tiers.
        None
    } else {
        Some(raw.to_owned())
    }
}

/// Applies Codex OAuth wire-level compatibility normalization to outbound `input[]` items
/// (`codex-proxy-rs/compat/{request.rs,chat.rs}`):
/// - Strips `status` on replayed `reasoning` items and drops redundant non-empty `content` when
///   `encrypted_content` is present.
/// - Strips generic `item_*` IDs on inline-text `message` items when not referenced by any
///   `item_reference`.
/// - Deterministically shortens any remaining `call_id` exceeding 64 bytes & 64 chars while
///   keeping call <-> output IDs paired.
pub fn normalize_codex_input_items_compat(input: &mut [Value]) {
    let mut referenced_ids: HashSet<String> = HashSet::new();
    let mut candidate_message_indices: Vec<usize> = Vec::new();
    let mut has_overlong_call_id = false;
    let over_limit = |id: &str| {
        id.len() > gateway_proto::MAX_CODEX_CALL_ID_LEN
            && id.chars().count() > gateway_proto::MAX_CODEX_CALL_ID_LEN
    };

    for (idx, item) in input.iter_mut().enumerate() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        if obj
            .get("call_id")
            .and_then(Value::as_str)
            .is_some_and(over_limit)
        {
            has_overlong_call_id = true;
        }
        let kind = obj.get("type").and_then(Value::as_str);
        match kind {
            Some("reasoning") => {
                obj.remove("status");
                let has_encrypted = obj
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                let has_non_empty_content = obj
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| !arr.is_empty());
                if has_encrypted && has_non_empty_content {
                    obj.remove("content");
                }
            }
            Some("message") => {
                let has_generic_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("item_"));
                if has_generic_id && codex_message_has_inline_text_content(obj) {
                    candidate_message_indices.push(idx);
                }
            }
            _ => {
                let is_ref = kind == Some("item_reference")
                    || (obj.get("type").is_none_or(Value::is_null)
                        && !obj.contains_key("role")
                        && !obj.contains_key("content"));
                if is_ref {
                    if let Some(id) = obj
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| id.starts_with("item_"))
                    {
                        referenced_ids.insert(id.to_owned());
                    }
                }
            }
        }
    }

    for idx in candidate_message_indices {
        if let Some(obj) = input[idx].as_object_mut() {
            let unreferenced = obj
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !referenced_ids.contains(id));
            if unreferenced {
                obj.remove("id");
            }
        }
    }

    if has_overlong_call_id {
        let mut used: HashSet<String> = input
            .iter()
            .filter_map(|item| item.get("call_id").and_then(Value::as_str))
            .filter(|id| !over_limit(id))
            .map(str::to_owned)
            .collect();
        let mut aliases: HashMap<String, String> = HashMap::new();
        for item in input.iter_mut() {
            let Some(field) = item.get_mut("call_id") else {
                continue;
            };
            if let Some(id) = field.as_str().filter(|id| over_limit(id)) {
                let alias = aliases
                    .entry(id.to_owned())
                    .or_insert_with(|| gateway_proto::shorten_codex_call_id(id, &mut used))
                    .clone();
                *field = Value::String(alias);
            }
        }
    }
}

fn codex_message_has_inline_text_content(obj: &Map<String, Value>) -> bool {
    matches!(
        obj.get("role").and_then(Value::as_str),
        Some("user" | "assistant" | "developer" | "system")
    ) && !obj.contains_key("encrypted_content")
        && match obj.get("content") {
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(parts)) => {
                !parts.is_empty()
                    && parts.iter().all(|part| {
                        matches!(
                            part.get("type").and_then(Value::as_str),
                            Some("input_text" | "output_text")
                        ) && part.get("text").is_some_and(Value::is_string)
                    })
            }
            _ => false,
        }
}

fn unwrap_native_responses_object(raw: &Value) -> Option<Map<String, Value>> {
    let obj = raw.as_object()?;
    if obj
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("response.create"))
    {
        if let Some(inner) = obj.get("response").and_then(Value::as_object) {
            return Some(inner.clone());
        }
        let mut unwrapped = obj.clone();
        unwrapped.remove("type");
        return Some(unwrapped);
    }
    Some(obj.clone())
}

static CODEX_PASSTHROUGH_STRIPPED_KEYS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    HashSet::from([
        // Caller-sensitive / identity keys
        "base_url",
        "custom_base_url",
        "endpoint",
        "hostname",
        "api_key",
        "apikey",
        "authorization",
        "x-api-key",
        "x-openai-actor-authorization",
        "cookie",
        "cookie2",
        "chatgpt-account-id",
        "chatgpt_account_id",
        "chatgpt-project-id",
        "chatgpt_project_id",
        "openai-organization",
        "openai_organization",
        "openai-project",
        "openai_project",
        "account_id",
        "accountid",
        "organization_id",
        "organizationid",
        "project_id",
        "projectid",
        "user_id",
        "userid",
        "device_id",
        "x-oai-is",
        "x-oai-is-update",
        "x-oai-attestation",
        "x-openai-internal-codex-residency",
        "x-openai-account-routing-override",
        "x-codex-installation-id",
        "x-codex-routing-hint",
        "thread",
        "_kinaccountid",
        // Codex-rejected top-level option keys (`codex-proxy-rs/compat/request.rs`)
        "top_p",
        "frequency_penalty",
        "presence_penalty",
        "chat_template_kwargs",
        "user",
        "safety_identifier",
        "max_output_tokens",
        "max_completion_tokens",
        "max_tokens",
        "temperature",
        "prompt_cache_retention",
        // Internal gateway / kernel control & wire/mod.rs reserved keys
        "extra_body",
        "gateway_policy",
        "codex_session_mode",
        "session_mode",
        "outbound_session_id",
        "scheduler_session_id",
        "codex_compatible_tools",
        "instructions_kept",
        "responses_has_instructions",
        "responses_input_was_string",
        "ws_response_create",
        "ws_replay",
        "account_ref",
        "env_generation",
        "binding_generation",
        "upstream_transport",
        "client_features",
        "analytics",
        "installation_id",
        "client_environment",
        "telemetry_runtime",
        "user_agent",
        "inbound_headers",
        "inbound_anthropic_betas",
        "inbound_builtin_task_kind",
        "inbound_compaction_trigger",
        "request_id",
        "pool_id",
        "api_key_id",
        "owner_scope",
        "is_compact",
        "is_responses_compact_route",
        "body_is_compact",
        "is_ephemeral_probe",
        "pool_prompt_mode",
        "pool_prompt_text",
        "system_prompt_mode",
        "restart_resume",
        "caller_cwd",
        "model_map",
        "endpoint_model_map",
        "gemini_inbound_policy",
        "gemini_routing_config",
        "acp_policy",
        "acp_spec",
        "acp_admission_v1",
        "acp_custom_agent_v1",
        "custom_agent_profile",
        "target_protocol_capabilities",
        "capabilities",
        "gemini",
        "max_acp_prompt_text_bytes",
        "max_acp_system_prompt_append_bytes",
        "prompt_overflow_policy",
        "craggemini_persona_preset",
        "persona_preset",
        "craggemini_system_placement",
        "system_placement",
        "craggemini_custom_agent_profile",
        "crag_prompt",
        "crag_persona_preset",
        "crag_prompt_spec",
        "crag_prompt_version",
        "crag_env",
        "system",
        "systeminstruction",
        "system_instruction",
    ])
});

fn is_codex_passthrough_stripped_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    lower.starts_with("inbound_cc_")
        || lower.starts_with("inbound_claude_code_")
        || CODEX_PASSTHROUGH_STRIPPED_KEYS.contains(lower.as_str())
}

fn is_gateway_marked_gemini_reasoning_item_raw(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("reasoning") {
        return false;
    }
    let Some(id) = obj.get("id").and_then(Value::as_str).map(str::trim) else {
        return false;
    };
    let Some(suffix) = id.strip_prefix("rs_gemini_") else {
        return false;
    };
    !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_web_search_preview_alias(ty: &str) -> bool {
    ty.eq_ignore_ascii_case("web_search_preview") || ty.starts_with("web_search_preview_")
}

fn normalize_search_tool_aliases_in_array(tools: &mut [Value]) {
    for tool in tools.iter_mut() {
        let Some(obj) = tool.as_object_mut() else {
            continue;
        };
        if let Some(ty) = obj.get("type").and_then(Value::as_str) {
            if is_web_search_preview_alias(ty) {
                obj.insert("type".to_owned(), Value::String("web_search".to_owned()));
            } else if ty == "namespace" {
                if let Some(Value::Array(inner)) = obj.get_mut("tools") {
                    normalize_search_tool_aliases_in_array(inner);
                }
            }
        }
    }
}

fn normalize_search_tool_choice_value(tc: &mut Value) {
    let Some(obj) = tc.as_object_mut() else {
        return;
    };
    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
        if is_web_search_preview_alias(ty) {
            obj.insert("type".to_owned(), Value::String("web_search".to_owned()));
        } else if ty == "allowed_tools" {
            if let Some(Value::Array(inner)) = obj.get_mut("tools") {
                normalize_search_tool_aliases_in_array(inner);
            }
        }
    }
}

fn tool_array_declares_web_search(tools: &[Value]) -> bool {
    tools.iter().any(|tool| {
        let Some(obj) = tool.as_object() else {
            return false;
        };
        match obj.get("type").and_then(Value::as_str) {
            Some("web_search") => true,
            Some(ty) if is_web_search_preview_alias(ty) => true,
            Some("namespace") => obj
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|inner| tool_array_declares_web_search(inner)),
            _ => false,
        }
    })
}

fn compensate_missing_web_search_tool(obj: &mut Map<String, Value>, is_responses_lite: bool) {
    let Some(items) = obj.get("input").and_then(Value::as_array) else {
        return;
    };
    let has_search_call = items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("web_search_call"));
    if !has_search_call {
        return;
    }
    let declared_top = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|arr| tool_array_declares_web_search(arr));
    let declared_additional = items.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("additional_tools")
            && item
                .get("tools")
                .and_then(Value::as_array)
                .is_some_and(|arr| tool_array_declares_web_search(arr))
    });
    if declared_top || declared_additional {
        return;
    }

    let uses_additional_tools = items
        .iter()
        .any(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"));
    let top_tools_empty = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);

    if is_responses_lite || (uses_additional_tools && top_tools_empty) {
        if let Some(Value::Array(items_mut)) = obj.get_mut("input") {
            let insert_pos = items_mut
                .iter()
                .rposition(|item| {
                    item.get("type").and_then(Value::as_str) != Some("compaction_trigger")
                })
                .map_or(0, |idx| idx + 1);
            items_mut.insert(
                insert_pos,
                json!({
                    "type": "additional_tools",
                    "tools": [{ "type": "web_search" }]
                }),
            );
        }
    } else if let Some(Value::Array(tools_arr)) = obj.get_mut("tools") {
        tools_arr.push(json!({ "type": "web_search" }));
    } else {
        obj.insert("tools".to_owned(), json!([{ "type": "web_search" }]));
    }
}

fn apply_unfit_strict_downgrade_in_tool_array(
    tools: &mut [Value],
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    force_strict_false: bool,
) {
    if !force_strict_false && unfit_cache.is_none() {
        return;
    }
    for tool in tools.iter_mut() {
        let Some(obj) = tool.as_object_mut() else {
            continue;
        };
        let ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "namespace" {
            if let Some(Value::Array(inner)) = obj.get_mut("tools") {
                apply_unfit_strict_downgrade_in_tool_array(
                    inner,
                    unfit_cache,
                    target_scope,
                    force_strict_false,
                );
            }
            continue;
        }
        if ty != "function" {
            continue;
        }
        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
        let params = obj.get("parameters").cloned().unwrap_or_else(|| json!({}));
        let downgraded = force_strict_false
            || unfit_cache.is_some_and(|cache| {
                let sig_hash = codex_tool_signature_hash(name, &params);
                let scope_key = UnfitFeatureKey::UnsatisfiableToolSchema {
                    target_scope: CompactString::new(target_scope),
                    tool_signature_hash: sig_hash.clone(),
                };
                let global_key = UnfitFeatureKey::UnsatisfiableToolSchema {
                    target_scope: CompactString::const_new("codex_vm"),
                    tool_signature_hash: sig_hash,
                };
                cache.is_unfit(&scope_key) || cache.is_unfit(&global_key)
            });
        if downgraded {
            obj.insert("strict".to_owned(), Value::Bool(false));
        }
    }
}

fn is_responses_video_state(item: &Value) -> bool {
    item["type"] == "input_video_reference" || is_responses_video_item(item)
}

fn sanitize_native_codex_input_items(
    items: &mut Vec<Value>,
    ctx: &SlotContext,
    switched_or_purified: bool,
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    force_compatible_tools: bool,
) {
    items.retain_mut(|item| {
        if is_gateway_marked_gemini_reasoning_item_raw(item) {
            return false;
        }
        // Match the flat rebuild's credential boundary even on native passthrough.
        if switched_or_purified {
            if is_responses_video_state(item) {
                return false;
            }
            if let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut)
                && !parts.is_empty()
            {
                parts.retain(|part| !is_responses_video_state(part));
                if parts.is_empty() {
                    return false;
                }
            }
        }
        let Some(obj) = item.as_object_mut() else {
            return true;
        };
        if obj.get("role").and_then(Value::as_str) == Some("system") {
            obj.insert("role".to_owned(), Value::String("developer".to_owned()));
        }
        match obj.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                if let Some(enc) = obj
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !ctx.account_id.is_empty()
                        && !codex_encrypted_content_allowed_on_account(
                            enc,
                            ctx.account_id.as_str(),
                            switched_or_purified,
                        )
                    {
                        obj.remove("encrypted_content");
                        let has_summary = obj
                            .get("summary")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                        let has_content = obj
                            .get("content")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                        if !has_summary && !has_content {
                            return false;
                        }
                    }
                }
            }
            Some("additional_tools") => {
                if let Some(Value::Array(tools)) = obj.get_mut("tools") {
                    normalize_search_tool_aliases_in_array(tools);
                    apply_unfit_strict_downgrade_in_tool_array(
                        tools,
                        unfit_cache,
                        target_scope,
                        force_compatible_tools,
                    );
                }
            }
            Some("tool_search_output") => {
                if let Some(Value::Array(tools)) = obj.get_mut("tools") {
                    normalize_search_tool_aliases_in_array(tools);
                }
            }
            _ => {}
        }
        true
    });
    normalize_codex_input_items_compat(items);
}

/// Validates canonical 8-4-4-4-12 hexadecimal UUID format (`codex-kernel/contract/config.rs`).
pub fn looks_like_uuid(value: &str) -> bool {
    let trimmed = value.trim();
    let groups: Vec<&str> = trimmed.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8usize, 4, 4, 4, 12])
            .all(|(g, len)| g.len() == len && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Returns a valid UUID v4 `installation_id` / `device_id`: uses `raw` when it is already a valid
/// UUID, otherwise deterministically derives a valid UUID v4 from `seed`.
pub fn ensure_uuid_v4_installation_id(raw: Option<&str>, seed: &str) -> String {
    if let Some(id) = raw.map(str::trim).filter(|s| looks_like_uuid(s)) {
        return id.to_ascii_lowercase();
    }
    gateway_proto::uuid_from_seed(&format!("codex-install:{seed}")).to_string()
}

/// Default Linux `x86_64` `client_environment` matching official Codex CLI TUI facts.
pub fn default_codex_client_environment() -> Value {
    json!({
        "os_release": { "id": "debian", "version_id": "12" },
        "machine": "x86_64",
        "term": "xterm-256color"
    })
}

/// Default Linux `x86_64` `telemetry_runtime` matching official Codex CLI analytics runtime.
pub fn default_codex_telemetry_runtime() -> Value {
    json!({
        "runtime_os": "linux",
        "runtime_os_version": "12.0.0",
        "runtime_arch": "x86_64"
    })
}

/// Returns `true` when headers denote a Guardian sampler role (`classifier` / `housekeeper`).
pub fn is_codex_guardian_sampler_headers(headers: &BTreeMap<String, String>) -> bool {
    headers
        .get("x-codex-guardian")
        .or_else(|| headers.get("x-codex-guardian-role"))
        .is_some_and(|role| {
            role.trim().eq_ignore_ascii_case("classifier")
                || role.trim().eq_ignore_ascii_case("housekeeper")
        })
}

/// Rewrites or injects `installation_id` inside `x-codex-turn-metadata` JSON to `device_id`,
/// encoding non-ASCII characters as `\uXXXX` (official `to_ascii_json_string` parity).
pub fn rewrite_codex_turn_metadata_installation_id(raw: Option<&str>, device_id: &str) -> String {
    if let Some(existing) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(mut val) = serde_json::from_str::<Value>(existing) {
            if let Some(obj) = val.as_object_mut() {
                obj.insert(
                    "installation_id".to_owned(),
                    Value::String(device_id.to_owned()),
                );
                if let Some(serialized) = serialize_ascii_json_string(&val) {
                    return serialized;
                }
            }
        }
    }
    serialize_ascii_json_string(&json!({ "installation_id": device_id }))
        .unwrap_or_else(|| json!({ "installation_id": device_id }).to_string())
}

/// Injects `client_metadata` (`x-codex-installation-id`, `originator`, `session_id`, `turn_id`)
/// into `payload` (both typed field and `raw_passthrough` when active) and aligns
/// `x-codex-turn-metadata.installation_id` (plus nested `client_metadata` installation/turn
/// metadata keys) with `device_id` (`codex-kernel/upstream/options.rs` & `codex-proxy-rs`).
pub fn inject_codex_client_metadata(
    payload: &mut CodexOAuthPayload,
    headers: &mut BTreeMap<String, String>,
    device_id: &str,
    originator: &str,
    session_id: Option<&str>,
    turn_id: Option<&str>,
    client_features: bool,
) {
    if !client_features {
        payload.client_metadata = None;
        if let Some(raw) = payload.raw_passthrough.as_mut() {
            raw.remove("client_metadata");
        }
        if let Some(raw) = headers.get("x-codex-turn-metadata").cloned() {
            if let Ok(mut val) = serde_json::from_str::<Value>(raw.trim()) {
                if let Some(obj) = val.as_object_mut() {
                    obj.remove("installation_id");
                    if let Some(s) = serialize_ascii_json_string(&val) {
                        headers.insert("x-codex-turn-metadata".to_owned(), s);
                    }
                }
            }
        }
        return;
    }

    let guardian_sampler = is_codex_guardian_sampler_headers(headers);
    let mut meta = match payload
        .raw_passthrough
        .as_mut()
        .and_then(|raw| raw.get("client_metadata").cloned())
        .or_else(|| payload.client_metadata.take())
    {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let has_existing_install = meta.contains_key("x-codex-installation-id");
    if !guardian_sampler || has_existing_install {
        meta.insert(
            "x-codex-installation-id".to_owned(),
            Value::String(device_id.to_owned()),
        );
    }
    // Rewrite any alternate installation_id keys inside `client_metadata` (`codex-proxy-rs` parity).
    for alt_key in ["installation_id", "installationId"] {
        if meta.get(alt_key).and_then(Value::as_str).is_some() {
            meta.insert(alt_key.to_owned(), Value::String(device_id.to_owned()));
        }
    }
    // Rewrite nested turn metadata JSON strings or objects inside `client_metadata`.
    for tm_key in ["x-codex-turn-metadata", "turn_metadata", "turnMetadata"] {
        if let Some(entry) = meta.get_mut(tm_key) {
            match entry {
                Value::String(s) => {
                    *s = rewrite_codex_turn_metadata_installation_id(Some(s.as_str()), device_id);
                }
                Value::Object(obj) => {
                    if obj.contains_key("installation_id") || !guardian_sampler {
                        obj.insert(
                            "installation_id".to_owned(),
                            Value::String(device_id.to_owned()),
                        );
                    }
                }
                _ => {}
            }
        }
    }
    if !guardian_sampler {
        meta.insert(
            "originator".to_owned(),
            Value::String(originator.to_owned()),
        );
    }
    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        meta.insert("session_id".to_owned(), Value::String(sid.to_owned()));
    }
    if let Some(tid) = turn_id.map(str::trim).filter(|s| !s.is_empty()) {
        meta.insert("turn_id".to_owned(), Value::String(tid.to_owned()));
    }
    let meta_val = Value::Object(meta);
    if let Some(raw) = payload.raw_passthrough.as_mut() {
        raw.insert("client_metadata".to_owned(), meta_val.clone());
    }
    payload.client_metadata = Some(meta_val);

    let rewritten = rewrite_codex_turn_metadata_installation_id(
        headers.get("x-codex-turn-metadata").map(String::as_str),
        device_id,
    );
    headers.insert("x-codex-turn-metadata".to_owned(), rewritten);
}

/// Assembles canonical outbound Codex HTTP or WebSocket headers in official TUI insertion order
/// (`codex-kernel/upstream/headers.rs` `PLAN` / `WEBSOCKET_PLAN`), stripping all downstream
/// managed identity/auth headers and injecting account-scoped identity & exclude defaults.
pub fn assemble_codex_outbound_headers(
    envelope: &CodexKernelEnvelope,
    access_token: Option<&str>,
    chatgpt_account_id: Option<&str>,
    for_websocket: bool,
) -> Vec<(String, String)> {
    let header_raw = |name: &str| -> Option<&str> {
        envelope
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let header_non_empty =
        |name: &str| -> Option<&str> { header_raw(name).map(str::trim).filter(|v| !v.is_empty()) };
    let header_or_default = |name: &'static str, default_val: &'static str| -> Option<String> {
        match header_raw(name) {
            Some(raw) => {
                let t = raw.trim();
                (!t.is_empty()).then(|| t.to_owned())
            }
            None => Some(default_val.to_owned()),
        }
    };

    let conversation = envelope
        .session
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let user_agent = envelope
        .options
        .as_ref()
        .and_then(|o| o.user_agent.as_deref())
        .map(str::trim)
        .filter(|ua| !ua.is_empty() && !ua.eq_ignore_ascii_case("auto"))
        .unwrap_or(DEFAULT_CODEX_USER_AGENT);

    let (originator, version) = user_agent
        .split_whitespace()
        .next()
        .and_then(|tok| tok.split_once('/'))
        .filter(|(o, v)| !o.is_empty() && !v.is_empty())
        .unwrap_or((DEFAULT_CODEX_ORIGINATOR, DEFAULT_CODEX_VERSION));

    let installation_id = envelope
        .options
        .as_ref()
        .and_then(|o| o.installation_id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty());

    let turn_metadata = header_non_empty("x-codex-turn-metadata").map(|raw| {
        if let Some(dev_id) = installation_id {
            rewrite_codex_turn_metadata_installation_id(Some(raw), dev_id)
        } else {
            raw.to_owned()
        }
    });

    let body_subagent = envelope.body.client_metadata_str("x-openai-subagent");
    let body_responses_lite = envelope
        .body
        .client_metadata_str("ws_request_header_x_openai_internal_codex_responses_lite");

    let routing_hint = {
        let model = envelope.body.model.trim();
        if !model.is_empty() && !model.contains([';', '=']) {
            let tier = envelope
                .body
                .service_tier
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !tier.is_empty() && !matches!(tier.as_str(), "auto" | "standard" | "default") {
                Some(format!("model={model};tier={tier}"))
            } else {
                Some(format!("model={model}"))
            }
        } else {
            None
        }
    };

    let mut out: Vec<(String, String)> = Vec::with_capacity(24);
    let mut push = |name: &str, value: Option<String>| {
        if let Some(v) = value {
            if !v.is_empty() && !v.bytes().any(|b| b == b'\r' || b == b'\n') {
                out.push((name.to_owned(), v));
            }
        }
    };

    push("version", Some(version.to_owned()));
    push(
        "x-codex-exclude-stream-fields",
        header_or_default(
            "x-codex-exclude-stream-fields",
            DEFAULT_CODEX_EXCLUDE_STREAM_FIELDS,
        ),
    );
    push(
        "x-codex-exclude",
        header_or_default("x-codex-exclude", DEFAULT_CODEX_EXCLUDE),
    );
    push(
        "x-codex-beta-features",
        header_non_empty("x-codex-beta-features").map(str::to_owned),
    );

    if for_websocket {
        // WEBSOCKET_PLAN order (drops x-codex-turn-state & x-openai-internal-codex-responses-lite).
        push(
            "x-client-request-id",
            header_non_empty("x-client-request-id")
                .or(conversation)
                .map(str::to_owned),
        );
        push(
            "session-id",
            header_non_empty("session-id")
                .or_else(|| header_non_empty("session_id"))
                .or(conversation)
                .map(str::to_owned),
        );
        push(
            "thread-id",
            header_non_empty("thread-id")
                .or(conversation)
                .map(str::to_owned),
        );
        push(
            "x-codex-window-id",
            header_non_empty("x-codex-window-id").map(str::to_owned),
        );
        push("x-codex-turn-metadata", turn_metadata);
        push(
            "x-codex-parent-thread-id",
            header_non_empty("x-codex-parent-thread-id").map(str::to_owned),
        );
        push(
            "x-openai-subagent",
            header_non_empty("x-openai-subagent")
                .or(body_subagent)
                .map(str::to_owned),
        );
        push(
            "x-openai-memgen-request",
            header_non_empty("x-openai-memgen-request").map(str::to_owned),
        );
        push(
            "x-responsesapi-include-timing-metrics",
            header_non_empty("x-responsesapi-include-timing-metrics").map(str::to_owned),
        );
        push(
            "traceparent",
            header_non_empty("traceparent").map(str::to_owned),
        );
        push(
            "tracestate",
            header_non_empty("tracestate").map(str::to_owned),
        );
        if let Some(guardian) = header_non_empty("x-codex-guardian") {
            push("x-codex-guardian", Some(guardian.to_owned()));
        } else {
            push("x-codex-routing-hint", routing_hint);
        }
        push("openai-beta", Some(WEBSOCKET_BETA.to_owned()));
        push(
            "x-codex-installation-id",
            installation_id.map(str::to_owned),
        );
        push("originator", Some(originator.to_owned()));
        push("user-agent", Some(user_agent.to_owned()));
        if let Some(tok) = access_token.map(str::trim).filter(|s| !s.is_empty()) {
            let auth = if tok.starts_with("Bearer ") {
                tok.to_owned()
            } else {
                format!("Bearer {tok}")
            };
            push("authorization", Some(auth));
        }
        push(
            "chatgpt-account-id",
            chatgpt_account_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
    } else {
        // HTTP PLAN order (`codex-kernel/upstream/headers.rs`).
        push(
            "x-codex-turn-state",
            header_non_empty("x-codex-turn-state").map(str::to_owned),
        );
        push(
            "x-codex-window-id",
            header_non_empty("x-codex-window-id").map(str::to_owned),
        );
        push("x-codex-turn-metadata", turn_metadata);
        push(
            "x-codex-parent-thread-id",
            header_non_empty("x-codex-parent-thread-id").map(str::to_owned),
        );
        push(
            "x-openai-subagent",
            header_non_empty("x-openai-subagent")
                .or(body_subagent)
                .map(str::to_owned),
        );
        push(
            "x-openai-memgen-request",
            header_non_empty("x-openai-memgen-request").map(str::to_owned),
        );
        push(
            "x-openai-internal-codex-responses-lite",
            header_non_empty("x-openai-internal-codex-responses-lite")
                .or(body_responses_lite)
                .map(str::to_owned),
        );
        push(
            "x-responsesapi-include-timing-metrics",
            header_non_empty("x-responsesapi-include-timing-metrics").map(str::to_owned),
        );
        push(
            "traceparent",
            header_non_empty("traceparent").map(str::to_owned),
        );
        push(
            "tracestate",
            header_non_empty("tracestate").map(str::to_owned),
        );
        if let Some(guardian) = header_non_empty("x-codex-guardian") {
            push("x-codex-guardian", Some(guardian.to_owned()));
        } else {
            push("x-codex-routing-hint", routing_hint);
        }
        push(
            "x-codex-installation-id",
            installation_id.map(str::to_owned),
        );
        push(
            "x-client-request-id",
            header_non_empty("x-client-request-id")
                .or(conversation)
                .map(str::to_owned),
        );
        push(
            "session-id",
            header_non_empty("session-id")
                .or_else(|| header_non_empty("session_id"))
                .or(conversation)
                .map(str::to_owned),
        );
        push(
            "thread-id",
            header_non_empty("thread-id")
                .or(conversation)
                .map(str::to_owned),
        );
        push("accept", Some("text/event-stream".to_owned()));
        push("content-type", Some("application/json".to_owned()));
        if let Some(tok) = access_token.map(str::trim).filter(|s| !s.is_empty()) {
            let auth = if tok.starts_with("Bearer ") {
                tok.to_owned()
            } else {
                format!("Bearer {tok}")
            };
            push("authorization", Some(auth));
        }
        push(
            "chatgpt-account-id",
            chatgpt_account_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        );
        push("originator", Some(originator.to_owned()));
        push("user-agent", Some(user_agent.to_owned()));
    }

    out
}

fn build_codex_reasoning(
    draft: &AttemptDraft,
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    model: &str,
) -> Option<Value> {
    if let Some(cache) = unfit_cache {
        for scope in [target_scope, "codex_vm"] {
            for field in ["reasoning", "reasoning_effort"] {
                let key = UnfitFeatureKey::UnsupportedField {
                    target_scope: CompactString::new(scope),
                    model: CompactString::new(model),
                    field_name: CompactString::const_new(field),
                };
                if cache.is_unfit(&key) {
                    return None;
                }
            }
        }
    }

    let extra = &draft.passthrough().extra_fields;
    if draft.params().thinking == ThinkingMode::Disabled {
        // The inbound parser folds `none`, `off`, `0` and the official persistent tier
        // `disabled` into `ThinkingMode::Disabled`. Only `disabled` stays on the wire, and
        // only for the native Responses dialect; everything else still omits `reasoning`.
        if draft.facts().inbound_proto != WireProtocol::OpenAiResponses {
            return None;
        }
        let obj = extra.get("reasoning").and_then(Value::as_object)?;
        let persistent = obj
            .get("effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|effort| effort.eq_ignore_ascii_case(PERSISTENT_CODEX_REASONING_EFFORT));
        if !persistent {
            return None;
        }
        let mut obj = obj.clone();
        obj.insert(
            "effort".to_owned(),
            Value::String(PERSISTENT_CODEX_REASONING_EFFORT.to_owned()),
        );
        return Some(Value::Object(obj));
    }

    let raw_effort = draft
        .params()
        .effort
        .as_deref()
        .or(match &draft.params().thinking {
            ThinkingMode::Level { level } => Some(level.as_str()),
            _ => None,
        })
        .or_else(|| {
            extra
                .get("reasoning")
                .and_then(Value::as_object)
                .and_then(|o| o.get("effort"))
                .and_then(Value::as_str)
        })
        .or_else(|| extra.get("reasoning_effort").and_then(Value::as_str));

    let effort = normalize_codex_reasoning_effort(raw_effort)?;

    let mut obj = extra
        .get("reasoning")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    obj.insert("effort".to_owned(), Value::String(effort.to_owned()));
    Some(Value::Object(obj))
}

fn filter_codex_includes(raw_include: &[String], reasoning: &Option<Value>) -> Vec<String> {
    let mut out = Vec::new();
    for entry in raw_include {
        let trimmed = entry.trim();
        if trimmed.is_empty() || out.iter().any(|existing| existing == trimmed) {
            continue;
        }
        if trimmed == "reasoning.encrypted_content" && reasoning.is_none() {
            continue;
        }
        out.push(trimmed.to_owned());
    }
    out
}

fn normalize_responses_text_format(rf: &Value) -> Option<Value> {
    let fmt = rf.as_object()?;
    let fmt_type = fmt.get("type").and_then(Value::as_str).unwrap_or("");
    match fmt_type {
        "json_object" => Some(json!({ "type": "json_object" })),
        "json_schema" => {
            if let Some(js) = fmt.get("json_schema").and_then(Value::as_object) {
                let mut inner = Map::new();
                inner.insert("type".to_owned(), Value::String("json_schema".to_owned()));
                for key in ["name", "description", "schema", "strict"] {
                    if let Some(v) = js.get(key) {
                        inner.insert(key.to_owned(), v.clone());
                    }
                }
                Some(Value::Object(inner))
            } else {
                Some(Value::Object(fmt.clone()))
            }
        }
        "text" => Some(json!({ "type": "text" })),
        // Gemini `text/x.enum` (`{"type":"enum","values":[...]}`) is not a valid OpenAI Responses
        // `text.format`; enforced via canonical prompt directive in `build_responses_instructions_and_input_for_slot`.
        "enum" => None,
        _ => Some(Value::Object(fmt.clone())),
    }
}

/// Builds the OpenAI Responses `text` configuration object (`verbosity` and/or `format`)
/// shared by [`CodexOAuthBuilder`] and [`crate::api_direct::OpenAiApiDirectBuilder`].
pub(crate) fn build_responses_text_config(draft: &AttemptDraft) -> Option<Value> {
    let mut out = Map::new();
    if let Some(raw_text) = draft
        .passthrough()
        .extra_fields
        .get("text")
        .and_then(Value::as_object)
    {
        if let Some(verbosity) = raw_text
            .get("verbosity")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.insert("verbosity".to_owned(), Value::String(verbosity.to_owned()));
        }
        if let Some(fmt_val) = raw_text.get("format").filter(|v| !v.is_null()) {
            if let Some(norm_fmt) = normalize_responses_text_format(fmt_val) {
                out.insert("format".to_owned(), norm_fmt);
            }
        }
    }
    if !out.contains_key("format") {
        if let Some(rf) = draft.params().response_format.as_ref() {
            if let Some(norm_fmt) = normalize_responses_text_format(rf) {
                out.insert("format".to_owned(), norm_fmt);
            }
        }
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn resolve_draft_namespaced_tool(
    draft: &AttemptDraft,
    name: &str,
) -> Option<(CompactString, String)> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Only emit native namespace split when the tool name was not remapped by `id_map`.
    if draft.id_map.to_upstream_tool_name(trimmed) != trimmed {
        return None;
    }
    if let Some((ns, raw)) = draft.passthrough().namespaced_tools.get(trimmed) {
        if !ns.trim().is_empty() && !raw.trim().is_empty() {
            return Some((ns.clone(), raw.clone()));
        }
    }
    let client_target = draft.id_map.to_client_tool_name(trimmed);
    if client_target != trimmed {
        if let Some((ns, raw)) = draft.passthrough().namespaced_tools.get(client_target) {
            if !ns.trim().is_empty() && !raw.trim().is_empty() {
                return Some((ns.clone(), raw.clone()));
            }
        }
    }
    for tool in draft.tools() {
        let tn = tool.name.trim();
        if tn != trimmed && tn != client_target {
            continue;
        }
        if let Some(ns) = tool.namespace.as_ref().filter(|s| !s.trim().is_empty()) {
            let raw = tool
                .namespace_raw_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let prefix = format!("{ns}__");
                    tn.strip_prefix(&prefix).unwrap_or(tn).to_owned()
                });
            if !raw.is_empty() {
                return Some((ns.clone(), raw));
            }
        }
    }
    None
}

pub(crate) fn build_codex_function_tools(
    draft: &AttemptDraft,
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    force_strict_false: bool,
) -> Result<Vec<Value>, BuildError> {
    let mut out: Vec<Value> = Vec::with_capacity(draft.tools().len());
    let mut ns_positions: HashMap<CompactString, usize> = HashMap::new();
    for tool in draft.tools() {
        if let Some(srv_ty) = tool.server_tool_type.as_deref() {
            if srv_ty.starts_with("web_search") {
                if let Some(raw) = &tool.raw_server_spec {
                    if !srv_ty.starts_with("web_search_2025") {
                        out.push(raw.clone());
                        continue;
                    }
                }
                out.push(json!({ "type": "web_search" }));
            } else if let Some(raw) = &tool.raw_server_spec {
                // Forward non-Anthropic Responses built-in tools (e.g. `local_shell` / `computer_use_preview`).
                if !srv_ty.contains("_202") {
                    out.push(raw.clone());
                }
            }
            continue;
        }

        let trimmed_name = tool.name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        let upstream_name = draft.id_map.to_upstream_tool_name(trimmed_name);
        if let Some(ns) = tool
            .namespace
            .as_ref()
            .filter(|s| !s.trim().is_empty() && upstream_name == trimmed_name)
        {
            let raw_name = tool
                .namespace_raw_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let prefix = format!("{ns}__");
                    trimmed_name.strip_prefix(&prefix).unwrap_or(trimmed_name)
                });
            let normalized_parameters = if !tool.custom_tool {
                Some(crate::normalize_outbound_tool_input_schema(
                    trimmed_name,
                    &tool.input_schema,
                )?)
            } else {
                None
            };
            if let Some(inner_val) = flat_tool_to_responses_value_inner(
                tool,
                raw_name,
                upstream_name,
                normalized_parameters,
                unfit_cache,
                target_scope,
                force_strict_false,
                true,
            ) {
                if let Some(&pos) = ns_positions.get(ns) {
                    if let Some(arr) = out
                        .get_mut(pos)
                        .and_then(|v| v.get_mut("tools"))
                        .and_then(Value::as_array_mut)
                    {
                        arr.push(inner_val);
                    }
                } else {
                    let mut ns_obj = Map::new();
                    ns_obj.insert("type".to_owned(), Value::String("namespace".to_owned()));
                    ns_obj.insert("name".to_owned(), Value::String(ns.to_string()));
                    if let Some(desc) = &tool.namespace_description {
                        ns_obj.insert("description".to_owned(), Value::String(desc.clone()));
                    }
                    ns_obj.insert("tools".to_owned(), Value::Array(vec![inner_val]));
                    let pos = out.len();
                    out.push(Value::Object(ns_obj));
                    ns_positions.insert(ns.clone(), pos);
                }
            }
            continue;
        }

        let normalized_parameters = if !tool.custom_tool {
            Some(crate::normalize_outbound_tool_input_schema(
                trimmed_name,
                &tool.input_schema,
            )?)
        } else {
            None
        };
        if let Some(fn_val) = flat_tool_to_responses_value_inner(
            tool,
            upstream_name,
            upstream_name,
            normalized_parameters,
            unfit_cache,
            target_scope,
            force_strict_false,
            false,
        ) {
            out.push(fn_val);
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn flat_tool_to_responses_value_inner(
    tool: &FlatToolDef,
    wire_name: &str,
    qualified_upstream_name: &str,
    normalized_parameters: Option<Value>,
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    force_strict_false: bool,
    inside_namespace: bool,
) -> Option<Value> {
    if wire_name.trim().is_empty() {
        return None;
    }
    if tool.custom_tool {
        if let Some(Value::Object(raw)) = &tool.raw_server_spec {
            if raw.get("type").and_then(Value::as_str) == Some("custom")
                && !raw.contains_key("custom")
            {
                let mut obj = raw.clone();
                obj.insert("type".to_owned(), Value::String("custom".to_owned()));
                obj.insert("name".to_owned(), Value::String(wire_name.to_owned()));
                if inside_namespace || wire_name.contains("__") {
                    obj.remove("namespace");
                }
                if let Some(desc) = &tool.description {
                    obj.insert("description".to_owned(), Value::String(desc.clone()));
                } else {
                    obj.remove("description");
                }
                return Some(Value::Object(obj));
            }
        }
        let mut obj = Map::new();
        obj.insert("type".to_owned(), Value::String("custom".to_owned()));
        obj.insert("name".to_owned(), Value::String(wire_name.to_owned()));
        if let Some(desc) = &tool.description {
            obj.insert("description".to_owned(), Value::String(desc.clone()));
        }
        if let Some(fmt) = tool.raw_server_spec.as_ref().and_then(|raw| {
            raw.get("custom")
                .and_then(|c| c.get("format"))
                .or_else(|| raw.get("format"))
        }) {
            obj.insert("format".to_owned(), fmt.clone());
        }
        return Some(Value::Object(obj));
    }
    let parameters = normalized_parameters.unwrap_or_else(|| {
        if tool.input_schema.is_object() {
            tool.input_schema.clone()
        } else {
            json!({ "type": "object", "properties": {} })
        }
    });

    let downgraded = force_strict_false
        || unfit_cache.is_some_and(|cache| {
            let sig_wire = codex_tool_signature_hash(wire_name, &parameters);
            let sig_qual = (qualified_upstream_name != wire_name)
                .then(|| codex_tool_signature_hash(qualified_upstream_name, &parameters));
            [target_scope, "codex_vm", "codex_oauth"]
                .iter()
                .any(|scope| {
                    cache.is_unfit(&UnfitFeatureKey::UnsatisfiableToolSchema {
                        target_scope: CompactString::new(scope),
                        tool_signature_hash: sig_wire.clone(),
                    }) || sig_qual.as_ref().is_some_and(|qhash| {
                        cache.is_unfit(&UnfitFeatureKey::UnsatisfiableToolSchema {
                            target_scope: CompactString::new(scope),
                            tool_signature_hash: qhash.clone(),
                        })
                    })
                })
        });

    let effective_strict = match tool.strict {
        Some(_) if downgraded => Some(false),
        Some(explicit) => Some(explicit),
        None if downgraded => Some(false),
        None => None,
    };

    let mut obj = Map::new();
    obj.insert("type".to_owned(), Value::String("function".to_owned()));
    obj.insert("name".to_owned(), Value::String(wire_name.to_owned()));
    obj.insert(
        "description".to_owned(),
        Value::String(tool.description.clone().unwrap_or_default()),
    );
    obj.insert("parameters".to_owned(), parameters);
    if let Some(strict_flag) = effective_strict {
        obj.insert("strict".to_owned(), Value::Bool(strict_flag));
    }
    Some(Value::Object(obj))
}

fn is_draft_custom_tool_name(draft: &AttemptDraft, name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if draft.passthrough().custom_tool_names.contains(trimmed) {
        return true;
    }
    let upstream_target = draft.id_map.to_upstream_tool_name(trimmed);
    let client_target = draft.id_map.to_client_tool_name(trimmed);
    if draft
        .passthrough()
        .custom_tool_names
        .contains(client_target)
    {
        return true;
    }
    draft.tools().iter().any(|t| {
        t.custom_tool && {
            let tn = t.name.trim();
            tn == trimmed
                || tn == client_target
                || draft.id_map.to_upstream_tool_name(tn) == upstream_target
        }
    })
}

pub(crate) fn build_responses_tool_choice(draft: &AttemptDraft, has_tools: bool) -> Option<Value> {
    match draft.tool_choice() {
        ToolChoice::Auto => {
            let explicit_auto = draft
                .passthrough()
                .extra_fields
                .get("explicit_tool_choice_auto")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (has_tools && explicit_auto).then(|| Value::String("auto".to_owned()))
        }
        ToolChoice::Any => has_tools.then(|| Value::String("required".to_owned())),
        ToolChoice::None => Some(Value::String("none".to_owned())),
        ToolChoice::Tool { name } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                has_tools.then(|| Value::String("required".to_owned()))
            } else {
                let choice_type = if is_draft_custom_tool_name(draft, trimmed) {
                    "custom"
                } else {
                    "function"
                };
                if let Some((ns, raw_name)) = resolve_draft_namespaced_tool(draft, trimmed) {
                    Some(json!({
                        "type": choice_type,
                        "name": raw_name,
                        "namespace": ns.as_str(),
                    }))
                } else {
                    let upstream_name = draft.id_map.to_upstream_tool_name(trimmed);
                    Some(json!({
                        "type": choice_type,
                        "name": upstream_name,
                    }))
                }
            }
        }
        ToolChoice::Allowed { submode, tools } => {
            let mode = if submode.eq_ignore_ascii_case("required")
                || submode.eq_ignore_ascii_case("any")
            {
                "required"
            } else {
                "auto"
            };
            let mapped_tools: Vec<Value> = tools
                .iter()
                .map(|n| n.trim())
                .filter(|n| !n.is_empty())
                .map(|n| {
                    let choice_type = if is_draft_custom_tool_name(draft, n) {
                        "custom"
                    } else {
                        "function"
                    };
                    if let Some((ns, raw_name)) = resolve_draft_namespaced_tool(draft, n) {
                        json!({
                            "type": choice_type,
                            "name": raw_name,
                            "namespace": ns.as_str(),
                        })
                    } else {
                        json!({
                            "type": choice_type,
                            "name": draft.id_map.to_upstream_tool_name(n),
                        })
                    }
                })
                .collect();
            if mapped_tools.is_empty() {
                Some(Value::String(mode.to_owned()))
            } else {
                Some(json!({
                    "type": "allowed_tools",
                    "mode": mode,
                    "tools": mapped_tools,
                }))
            }
        }
    }
}

/// Shared flat-IR-to-Responses `instructions` + `input[]` builder used by both
/// [`CodexOAuthBuilder`] and [`crate::api_direct::OpenAiApiDirectBuilder`] (`Responses` mode).
/// Determines whether a Responses outbound request should keep native `instructions` vs leading
/// `developer` messages separated (`codex-convert.mjs:406-410`), avoiding folding leading
/// `developer` messages into top-level `instructions` (which breaks prompt cache prefixes).
pub fn should_keep_responses_instructions(draft: &AttemptDraft) -> bool {
    if draft
        .passthrough()
        .extra_fields
        .get("instructions_kept")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    if draft.facts().inbound_proto != gateway_ir::WireProtocol::OpenAiResponses {
        return false;
    }
    let has_leading_dev = draft
        .directives()
        .iter()
        .any(|d| d.position == DirectivePos::Leading && d.role_hint == DirectiveRole::Developer);
    if has_leading_dev {
        return true;
    }
    let has_leading_sys = draft
        .directives()
        .iter()
        .any(|d| d.position == DirectivePos::Leading && d.role_hint == DirectiveRole::System);
    let has_top_level_instructions = draft
        .passthrough()
        .extra_fields
        .get("responses_has_instructions")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    has_leading_sys && !has_top_level_instructions
}

#[allow(dead_code)]
pub(crate) fn build_responses_instructions_and_input(
    draft: &AttemptDraft,
    instructions_kept: bool,
) -> (Option<String>, Vec<Value>) {
    build_responses_instructions_and_input_for_slot(draft, instructions_kept, None)
}

pub(crate) fn build_responses_instructions_and_input_for_slot(
    draft: &AttemptDraft,
    instructions_kept: bool,
    slot_ctx: Option<&SlotContext>,
) -> (Option<String>, Vec<Value>) {
    let mut leading = Vec::new();
    let mut first_dev = None;
    let mut has_system = false;
    let mut after_item_dirs: HashMap<usize, Vec<&SystemDirective>> = HashMap::new();

    for dir in draft.directives() {
        if dir.origin == DirectiveOrigin::OfficialHarness(OfficialHarnessKind::TopSystemBoilerplate)
            && dir
                .text
                .trim_start()
                .starts_with("x-anthropic-billing-header:")
        {
            continue;
        }
        let cleaned = strip_billing_header_lines(&dir.text);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        match dir.position {
            DirectivePos::Leading => {
                if dir.role_hint == DirectiveRole::Developer {
                    first_dev.get_or_insert(leading.len());
                } else {
                    has_system = true;
                }
                leading.push(trimmed.to_owned());
            }
            DirectivePos::AfterItem(idx) => {
                after_item_dirs.entry(idx).or_default().push(dir);
            }
        }
    }

    let enum_prompt = draft
        .params()
        .response_format
        .as_ref()
        .and_then(crate::enum_response_format_values)
        .map(|values| crate::format_enum_response_directive(&values));

    let mut input: Vec<Value> = Vec::with_capacity(draft.items().len() + 2);
    // Native Responses without `instructions` has no top-level prefix, even when
    // input starts with a system message. Never hoist a system after a developer.
    let native_input_only = draft.facts().inbound_proto
        == gateway_ir::WireProtocol::OpenAiResponses
        && draft
            .passthrough()
            .extra_fields
            .get("responses_has_instructions")
            != Some(&Value::Bool(true));
    let split = first_dev.filter(|_| instructions_kept && (has_system || enum_prompt.is_some()));
    if let Some(index) = split {
        let prefix_len = if native_input_only { 0 } else { index };
        for text in leading.drain(prefix_len..) {
            input.push(developer_message_item(&text));
        }
    } else if instructions_kept {
        for text in leading.drain(..) {
            input.push(developer_message_item(&text));
        }
    }
    leading.extend(enum_prompt);
    let instructions = (!leading.is_empty()).then(|| leading.join("\n\n"));

    let items = draft.items();
    let mut custom_call_ids: HashSet<String> = draft
        .passthrough()
        .custom_tool_call_ids
        .iter()
        .cloned()
        .collect();
    for item in items {
        match &item.block {
            FlatBlock::ToolCall { call_id, name, .. } => {
                if !call_id.is_empty()
                    && (custom_call_ids.contains(call_id.as_str())
                        || is_draft_custom_tool_name(draft, name))
                {
                    custom_call_ids.insert(call_id.clone());
                }
            }
            FlatBlock::ToolResult {
                call_id, tool_name, ..
            } => {
                if !call_id.is_empty()
                    && tool_name
                        .as_deref()
                        .is_some_and(|n| is_draft_custom_tool_name(draft, n))
                {
                    custom_call_ids.insert(call_id.clone());
                }
            }
            _ => {}
        }
    }
    let mut pending_user_parts: Vec<Value> = Vec::new();
    let mut promoted_tool_attachments: Vec<Value> = Vec::new();
    let mut pending_asst_texts: Vec<Value> = Vec::new();
    let mut pending_asst_phase: Option<CompactString> = None;

    let flush_user =
        |input_out: &mut Vec<Value>, user_parts: &mut Vec<Value>, promoted: &mut Vec<Value>| {
            if !user_parts.is_empty() {
                let mut content = Vec::with_capacity(promoted.len() + user_parts.len());
                content.append(promoted);
                content.append(user_parts);
                input_out.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content,
                }));
            } else if !promoted.is_empty() {
                let content = std::mem::take(promoted);
                input_out.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content,
                }));
            }
        };

    let flush_asst = |input_out: &mut Vec<Value>,
                      asst_parts: &mut Vec<Value>,
                      asst_phase: &mut Option<CompactString>| {
        if !asst_parts.is_empty() {
            let content = std::mem::take(asst_parts);
            let phase = asst_phase.take();
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("message".to_owned()));
            obj.insert("role".to_owned(), Value::String("assistant".to_owned()));
            if let Some(p) = phase.filter(|s| !s.trim().is_empty()) {
                obj.insert("phase".to_owned(), Value::String(p.to_string()));
            }
            obj.insert("content".to_owned(), Value::Array(content));
            input_out.push(Value::Object(obj));
        } else {
            *asst_phase = None;
        }
    };

    for (idx, item) in items.iter().enumerate() {
        match item.role {
            FlatRole::User => {
                flush_asst(&mut input, &mut pending_asst_texts, &mut pending_asst_phase);
                match &item.block {
                    FlatBlock::Text {
                        text, signature, ..
                    } => {
                        if text.is_empty() && signature.is_some() {
                            // Skip empty foreign-signed text stubs.
                        } else if !text.is_empty() || pending_user_parts.is_empty() {
                            pending_user_parts.push(json!({
                                "type": "input_text",
                                "text": text,
                            }));
                        }
                    }
                    FlatBlock::Media(media) => {
                        pending_user_parts.push(flat_media_to_responses_part(media));
                    }
                    FlatBlock::ToolResult {
                        call_id,
                        tool_name,
                        output_text,
                        attachments,
                        ..
                    } => {
                        // Flush preceding user text/promoted attachments before emitting tool output.
                        flush_user(
                            &mut input,
                            &mut pending_user_parts,
                            &mut promoted_tool_attachments,
                        );
                        let upstream_call_id = draft.id_map.to_upstream_tool_id(call_id);
                        let is_custom_output = custom_call_ids.contains(call_id.as_str())
                            || tool_name
                                .as_deref()
                                .is_some_and(|n| is_draft_custom_tool_name(draft, n));
                        // Audio stays inside the tool output as official Codex
                        // `FunctionCallOutputContentItem::InputAudio`; other media keeps the
                        // promotion into the immediately following user message.
                        let (audio, others): (Vec<&FlatMedia>, Vec<&FlatMedia>) =
                            attachments.iter().partition(|m| m.kind == MediaKind::Audio);
                        let output = if audio.is_empty() {
                            Value::String(output_text.clone())
                        } else {
                            let mut items = Vec::with_capacity(audio.len() + 1);
                            if !output_text.is_empty() {
                                items.push(json!({ "type": "input_text", "text": output_text }));
                            }
                            items.extend(audio.into_iter().map(flat_media_to_responses_part));
                            Value::Array(items)
                        };
                        input.push(json!({
                            "type": if is_custom_output {
                                "custom_tool_call_output"
                            } else {
                                "function_call_output"
                            },
                            "call_id": upstream_call_id,
                            "output": output,
                        }));
                        for media in others {
                            promoted_tool_attachments.push(flat_media_to_responses_part(media));
                        }
                    }
                    FlatBlock::Thinking { text, sealed, .. } => {
                        if let Some(opaque_val) = sealed_thinking_to_responses_item_for_slot(
                            text.as_deref(),
                            sealed.as_ref(),
                            slot_ctx,
                        ) {
                            // Unlike standalone replay items, references belong inside message.content.
                            if opaque_val.get("type").and_then(Value::as_str)
                                == Some("input_video_reference")
                            {
                                pending_user_parts.push(opaque_val);
                            } else {
                                flush_user(
                                    &mut input,
                                    &mut pending_user_parts,
                                    &mut promoted_tool_attachments,
                                );
                                input.push(opaque_val);
                            }
                        }
                    }
                    FlatBlock::ToolCall { .. } | FlatBlock::InlineToolOp(_) => {}
                }
            }
            FlatRole::Assistant => {
                flush_user(
                    &mut input,
                    &mut pending_user_parts,
                    &mut promoted_tool_attachments,
                );
                match &item.block {
                    FlatBlock::Text { text, phase, .. } => {
                        if !text.is_empty() {
                            let norm_phase =
                                phase.as_ref().filter(|s| !s.trim().is_empty()).cloned();
                            if !pending_asst_texts.is_empty() && pending_asst_phase != norm_phase {
                                flush_asst(
                                    &mut input,
                                    &mut pending_asst_texts,
                                    &mut pending_asst_phase,
                                );
                            }
                            if pending_asst_texts.is_empty() {
                                pending_asst_phase = norm_phase;
                            }
                            pending_asst_texts.push(json!({
                                "type": "output_text",
                                "text": text,
                            }));
                        }
                    }
                    FlatBlock::Thinking { text, sealed, .. } => {
                        if let Some(reasoning_val) = sealed_thinking_to_responses_item_for_slot(
                            text.as_deref(),
                            sealed.as_ref(),
                            slot_ctx,
                        ) {
                            flush_asst(
                                &mut input,
                                &mut pending_asst_texts,
                                &mut pending_asst_phase,
                            );
                            input.push(reasoning_val);
                        }
                    }
                    FlatBlock::ToolCall {
                        call_id,
                        name,
                        args_json,
                        ..
                    } => {
                        flush_asst(&mut input, &mut pending_asst_texts, &mut pending_asst_phase);
                        let upstream_call_id = draft.id_map.to_upstream_tool_id(call_id);
                        let (wire_name, wire_ns) =
                            if let Some((ns, raw)) = resolve_draft_namespaced_tool(draft, name) {
                                (raw, Some(ns))
                            } else {
                                (draft.id_map.to_upstream_tool_name(name).to_owned(), None)
                            };
                        let is_custom_call = custom_call_ids.contains(call_id.as_str())
                            || is_draft_custom_tool_name(draft, name);
                        if is_custom_call {
                            let mut obj = Map::new();
                            obj.insert(
                                "type".to_owned(),
                                Value::String("custom_tool_call".to_owned()),
                            );
                            obj.insert(
                                "call_id".to_owned(),
                                Value::String(upstream_call_id.to_owned()),
                            );
                            obj.insert("name".to_owned(), Value::String(wire_name));
                            if let Some(ns) = wire_ns {
                                obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                            }
                            obj.insert(
                                "input".to_owned(),
                                Value::String(extract_custom_tool_raw_input(args_json)),
                            );
                            input.push(Value::Object(obj));
                        } else {
                            let arguments = if args_json.trim().is_empty() {
                                "{}"
                            } else {
                                args_json.as_str()
                            };
                            let mut obj = Map::new();
                            obj.insert(
                                "type".to_owned(),
                                Value::String("function_call".to_owned()),
                            );
                            obj.insert(
                                "call_id".to_owned(),
                                Value::String(upstream_call_id.to_owned()),
                            );
                            obj.insert("name".to_owned(), Value::String(wire_name));
                            if let Some(ns) = wire_ns {
                                obj.insert("namespace".to_owned(), Value::String(ns.to_string()));
                            }
                            obj.insert("arguments".to_owned(), Value::String(arguments.to_owned()));
                            input.push(Value::Object(obj));
                        }
                    }
                    FlatBlock::Media(_)
                    | FlatBlock::ToolResult { .. }
                    | FlatBlock::InlineToolOp(_) => {}
                }
            }
        }

        // In-place `MidTurnContext` (`AfterItem(idx)`) emitted as `role: "developer"` message item
        // to preserve the KV-Cache prefix without hoisting mid-turn updates to `instructions`.
        if let Some(mid_dirs) = after_item_dirs.get(&idx) {
            flush_user(
                &mut input,
                &mut pending_user_parts,
                &mut promoted_tool_attachments,
            );
            flush_asst(&mut input, &mut pending_asst_texts, &mut pending_asst_phase);
            for dir in mid_dirs {
                let cleaned = strip_billing_header_lines(&dir.text);
                let trimmed = cleaned.trim();
                if !trimmed.is_empty() {
                    input.push(developer_message_item(trimmed));
                }
            }
        }
    }

    flush_user(
        &mut input,
        &mut pending_user_parts,
        &mut promoted_tool_attachments,
    );
    flush_asst(&mut input, &mut pending_asst_texts, &mut pending_asst_phase);

    (instructions, input)
}

fn developer_message_item(text: &str) -> Value {
    json!({
        "type": "message",
        "role": "developer",
        "content": [
            {
                "type": "input_text",
                "text": text,
            }
        ]
    })
}

pub(crate) fn strip_billing_header_lines(raw: &str) -> String {
    if !raw.contains("x-anthropic-billing-header:") {
        return raw.to_owned();
    }
    raw.lines()
        .filter(|line| !line.trim_start().starts_with("x-anthropic-billing-header:"))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn flat_media_to_responses_part(media: &FlatMedia) -> Value {
    match media.kind {
        MediaKind::Image => {
            let detail = match media
                .detail
                .as_deref()
                .map(|d| d.trim().to_ascii_lowercase())
            {
                Some(d) if matches!(d.as_str(), "low" | "high" | "auto" | "original") => Some(d),
                _ => None,
            };
            match &media.source {
                MediaSource::Url { url } => {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("input_image".to_owned()));
                    obj.insert("image_url".to_owned(), Value::String(url.clone()));
                    if let Some(det) = detail {
                        obj.insert("detail".to_owned(), Value::String(det));
                    }
                    Value::Object(obj)
                }
                MediaSource::Base64 { data } => {
                    let mime = if media.media_type.is_empty() {
                        "image/png"
                    } else {
                        media.media_type.as_str()
                    };
                    let data_uri = if data.starts_with("data:") {
                        data.clone()
                    } else {
                        format!("data:{mime};base64,{data}")
                    };
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("input_image".to_owned()));
                    obj.insert("image_url".to_owned(), Value::String(data_uri));
                    if let Some(det) = detail {
                        obj.insert("detail".to_owned(), Value::String(det));
                    }
                    Value::Object(obj)
                }
                MediaSource::Text { data } => json!({
                    "type": "input_text",
                    "text": data,
                }),
                MediaSource::FileId { file_id } => {
                    let mut obj = Map::new();
                    obj.insert("type".to_owned(), Value::String("input_image".to_owned()));
                    obj.insert("file_id".to_owned(), Value::String(file_id.clone()));
                    if let Some(det) = detail {
                        obj.insert("detail".to_owned(), Value::String(det));
                    }
                    Value::Object(obj)
                }
            }
        }
        // Official Codex `ContentItem::InputAudio` / `FunctionCallOutputContentItem::InputAudio`
        // (`codex-rs/protocol/src/models.rs` `AudioReference`): `{audio_url: data:<mime>;base64}`
        // with one of the five canonical MIME types, or `{file_id}` for an uploaded file.
        MediaKind::Audio if matches!(media.source, MediaSource::Base64 { .. }) => {
            let MediaSource::Base64 { data } = &media.source else {
                unreachable!("guarded by the match arm above")
            };
            match codex_inline_audio_url(media.media_type.as_str(), data) {
                Ok(audio_url) => json!({ "type": "input_audio", "audio_url": audio_url }),
                Err(placeholder) => json!({ "type": "input_text", "text": placeholder }),
            }
        }
        MediaKind::Audio if matches!(media.source, MediaSource::FileId { .. }) => {
            let MediaSource::FileId { file_id } = &media.source else {
                unreachable!("guarded by the match arm above")
            };
            json!({ "type": "input_audio", "file_id": file_id })
        }
        // Responses has no `input_video`; video (and non-inline audio URLs) ride `input_file`.
        MediaKind::Document | MediaKind::Audio | MediaKind::Video => {
            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("input_file".to_owned()));
            if let Some(fname) = &media.filename {
                if !fname.is_empty() {
                    obj.insert("filename".to_owned(), Value::String(fname.clone()));
                }
            }
            match &media.source {
                MediaSource::Base64 { data } => {
                    let mime = if media.media_type.is_empty() {
                        "application/octet-stream"
                    } else {
                        media.media_type.as_str()
                    };
                    if !obj.contains_key("filename") {
                        let default_name = match media.kind {
                            MediaKind::Document if mime == "application/pdf" => {
                                Some("document.pdf".to_owned())
                            }
                            MediaKind::Video => Some(format!(
                                "video.{}",
                                mime.strip_prefix("video/")
                                    .map(|sub| match sub {
                                        "quicktime" => "mov",
                                        "x-matroska" => "mkv",
                                        "x-msvideo" => "avi",
                                        "3gpp" => "3gp",
                                        other => other,
                                    })
                                    .unwrap_or("mp4")
                            )),
                            _ => None,
                        };
                        if let Some(name) = default_name {
                            obj.insert("filename".to_owned(), Value::String(name));
                        }
                    }
                    let file_data = if data.starts_with("data:") {
                        data.clone()
                    } else {
                        format!("data:{mime};base64,{data}")
                    };
                    obj.insert("file_data".to_owned(), Value::String(file_data));
                }
                MediaSource::Text { data } => {
                    return json!({
                        "type": "input_text",
                        "text": data,
                    });
                }
                MediaSource::Url { url } => {
                    obj.insert("file_url".to_owned(), Value::String(url.clone()));
                }
                MediaSource::FileId { file_id } => {
                    obj.insert("file_id".to_owned(), Value::String(file_id.clone()));
                }
            }
            Value::Object(obj)
        }
    }
}

/// Official Codex `utils/audio` placeholders (kept byte-identical so the model sees the same hint).
const CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER: &str =
    "audio content omitted because it could not be processed";
const CODEX_AUDIO_TOO_LARGE_PLACEHOLDER: &str =
    "audio content omitted because it exceeded the supported size limit; use a smaller audio file";
const CODEX_UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER: &str =
    "audio content omitted because its format is not supported; use wav, mp3, m4a, webm, or ogg";
/// Official `MAX_PROMPT_AUDIO_INPUT_BYTES` (50 MiB decoded) expressed as a base64 length bound.
const CODEX_MAX_AUDIO_BASE64_BYTES: usize = (50 * 1024 * 1024usize).div_ceil(3) * 4;

/// Builds the canonical Codex `audio_url` (`data:<canonical mime>;base64,<payload>`), mirroring
/// official `decode_audio` + `normalize_validated_header`. Errors return the official placeholder.
fn codex_inline_audio_url(media_type: &str, data: &str) -> Result<String, &'static str> {
    let raw = data.trim();
    let (header_mime, payload) = match raw.get(..5) {
        Some(p) if p.eq_ignore_ascii_case("data:") => {
            let (meta, payload) = raw
                .split_once(',')
                .ok_or(CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER)?;
            let mut parts = meta[5..].split(';');
            let mime = parts.next().unwrap_or("").trim();
            if !parts.any(|p| p.trim().eq_ignore_ascii_case("base64")) {
                return Err(CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER);
            }
            (Some(mime), payload.trim())
        }
        _ => (None, raw),
    };
    let mime = header_mime
        .filter(|m| !m.is_empty() && *m != "application/octet-stream")
        .unwrap_or(media_type);
    let canonical = gateway_ir::canonical_codex_audio_mime(mime)
        .ok_or(CODEX_UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER)?;
    if payload.len() > CODEX_MAX_AUDIO_BASE64_BYTES {
        return Err(CODEX_AUDIO_TOO_LARGE_PLACEHOLDER);
    }
    if !is_canonical_base64(payload) {
        return Err(CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER);
    }
    Ok(format!("data:{canonical};base64,{payload}"))
}

/// Standard padded base64 shape check (non-empty, `len % 4 == 0`, alphabet, trailing `=` only).
fn is_canonical_base64(payload: &str) -> bool {
    let b = payload.as_bytes();
    if b.is_empty() || b.len() % 4 != 0 {
        return false;
    }
    let pad = b.iter().rev().take_while(|&&c| c == b'=').count();
    pad <= 2
        && b[..b.len() - pad]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'+' || *c == b'/')
}

#[allow(dead_code)]
fn sealed_thinking_to_responses_item(
    text: Option<&str>,
    sealed: Option<&SealedBlob>,
) -> Option<Value> {
    sealed_thinking_to_responses_item_for_slot(text, sealed, None)
}

fn sealed_thinking_to_responses_item_for_slot(
    text: Option<&str>,
    sealed: Option<&SealedBlob>,
    slot_ctx: Option<&SlotContext>,
) -> Option<Value> {
    let sealed_blob = sealed?;
    let switched_or_purified = slot_ctx.is_some_and(|c| c.slot_switched || c.session_purified);
    let target_account_id = slot_ctx.map(|c| c.account_id.as_str()).unwrap_or("");
    match sealed_blob {
        SealedBlob::ResponsesEncryptedContent {
            item_id,
            encrypted_content,
            summary,
        } => {
            if encrypted_content.is_empty() {
                return None;
            }
            if item_id
                .as_deref()
                .is_some_and(|id| id.trim().starts_with("rs_gemini_"))
            {
                return None;
            }
            if !codex_encrypted_content_allowed_on_account(
                encrypted_content,
                target_account_id,
                switched_or_purified,
            ) {
                return None;
            }
            let summary_arr: Vec<Value> = if !summary.is_empty() {
                summary
                    .iter()
                    .map(|s| json!({"type": "summary_text", "text": s}))
                    .collect()
            } else if let Some(t) = text.filter(|s| !s.is_empty()) {
                vec![json!({"type": "summary_text", "text": t})]
            } else {
                Vec::new()
            };

            let mut obj = Map::new();
            obj.insert("type".to_owned(), Value::String("reasoning".to_owned()));
            if let Some(id) = item_id.as_deref().filter(|s| !s.is_empty()) {
                obj.insert("id".to_owned(), Value::String(id.to_owned()));
            }
            obj.insert(
                "encrypted_content".to_owned(),
                Value::String(encrypted_content.clone()),
            );
            obj.insert("summary".to_owned(), Value::Array(summary_arr));
            Some(Value::Object(obj))
        }
        SealedBlob::Opaque {
            proto: VendorProto::OpenAiResponses,
            payload,
        } => {
            if switched_or_purified && is_responses_video_state(payload) {
                return None;
            }
            if payload
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.trim().starts_with("rs_gemini_"))
            {
                return None;
            }
            if let Some(enc) = payload
                .get("encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if !codex_encrypted_content_allowed_on_account(
                    enc,
                    target_account_id,
                    switched_or_purified,
                ) {
                    return None;
                }
            } else if switched_or_purified {
                return None;
            }
            Some(payload.clone())
        }
        _ => None,
    }
}

// ============================================================================
// Upstream Responses SSE Event Decoder (`ResponsesUpstreamEventDecoder`)
// ============================================================================

#[derive(Debug)]
struct ReasoningItemState {
    flat_index: u32,
    item_id: Option<String>,
    started: bool,
    emitted_delta: bool,
    streamed_summary: String,
    sealed_emitted: bool,
}

#[derive(Debug)]
struct TextItemState {
    flat_index: u32,
    streamed_text: String,
    phase: Option<CompactString>,
    phase_emitted: bool,
    annotations_sent: usize,
}

#[derive(Debug)]
struct ToolCallItemState {
    slot_seq: usize,
    output_index: Option<u64>,
    flat_index: u32,
    call_id: String,
    name: String,
    namespace: Option<CompactString>,
    is_custom: bool,
    started_on_stream: bool,
    closed_on_stream: bool,
    done_upstream: bool,
    streamed_raw_args: String,
    buffered_raw_args: String,
}

/// Step 5 upstream OpenAI Responses SSE event decoder (`response.created`,
/// `response.output_text.delta`, `response.reasoning_summary_text.delta`,
/// `response.output_item.added/done`, `response.function_call_arguments.delta/done` with
/// `tool_arguments_mismatch` guard, and `response.completed`/`incomplete`/`failed`).
#[derive(Debug, Default)]
pub struct ResponsesUpstreamEventDecoder {
    pub(crate) response_tier: Option<CompactString>,
    origin_account_id: Option<CompactString>,
    message_started: bool,
    saw_stream_activity: bool,
    output_started: bool,
    terminated: bool,
    emitted_stop: bool,
    saw_tool_call: bool,
    next_flat_index: u32,
    message_id: String,
    model: String,
    reasoning_by_key: HashMap<String, usize>,
    reasoning_slots: Vec<ReasoningItemState>,
    text_by_key: HashMap<String, usize>,
    text_slots: Vec<TextItemState>,
    images_sent: std::collections::HashSet<String>,
    compactions_sent: std::collections::HashSet<u64>,
    video_by_key: HashMap<String, u32>,
    pending_video: HashMap<u32, Value>,
    tool_by_key: HashMap<String, usize>,
    tool_slots: Vec<ToolCallItemState>,
    open_tool_slot: Option<usize>,
}

/// Backwards-compatible alias for [`ResponsesUpstreamEventDecoder`].
pub type CodexUpstreamEventDecoder = ResponsesUpstreamEventDecoder;

impl ResponsesUpstreamEventDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_account_id(mut self, account_id: impl Into<CompactString>) -> Self {
        let acct = account_id.into();
        if !acct.trim().is_empty() {
            self.origin_account_id = Some(acct);
        }
        self
    }

    pub fn has_emitted_stop(&self) -> bool {
        self.emitted_stop
    }

    pub fn response_id(&self) -> Option<&str> {
        (!self.message_id.is_empty()).then_some(self.message_id.as_str())
    }

    /// True once replaying the request could duplicate output or a hosted tool call.
    /// Some tool progress frames have no corresponding flat event.
    pub fn has_started_output(&self) -> bool {
        self.output_started
    }

    fn alloc_index(&mut self) -> u32 {
        let idx = self.next_flat_index;
        self.next_flat_index += 1;
        idx
    }

    fn ensure_message_started(&mut self, out: &mut Vec<FlatStreamEvent>) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        out.push(FlatStreamEvent::MessageStart {
            message_id: if self.message_id.is_empty() {
                "resp_codex".to_owned()
            } else {
                self.message_id.clone()
            },
            model: self.model.clone(),
            role: FlatRole::Assistant,
        });
    }

    fn bind_reasoning_slot(&mut self, keys: &[Option<String>], item_id: Option<&str>) -> usize {
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                if let Some(&idx) = self.reasoning_by_key.get(k) {
                    if let Some(id) = item_id.filter(|s| !s.is_empty()) {
                        if self.reasoning_slots[idx].item_id.is_none() {
                            self.reasoning_slots[idx].item_id = Some(id.to_owned());
                        }
                    }
                    for alias in keys.iter().flatten() {
                        if !alias.is_empty() {
                            self.reasoning_by_key.insert(alias.clone(), idx);
                        }
                    }
                    return idx;
                }
            }
        }
        let flat_index = self.alloc_index();
        let slot_idx = self.reasoning_slots.len();
        self.reasoning_slots.push(ReasoningItemState {
            flat_index,
            item_id: item_id.filter(|s| !s.is_empty()).map(str::to_owned),
            started: false,
            emitted_delta: false,
            streamed_summary: String::new(),
            sealed_emitted: false,
        });
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.reasoning_by_key.insert(k.clone(), slot_idx);
            }
        }
        slot_idx
    }

    fn bind_text_slot(&mut self, keys: &[Option<String>]) -> usize {
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                if let Some(&idx) = self.text_by_key.get(k) {
                    for alias in keys.iter().flatten() {
                        if !alias.is_empty() {
                            self.text_by_key.insert(alias.clone(), idx);
                        }
                    }
                    return idx;
                }
            }
        }
        let flat_index = self.alloc_index();
        let slot_idx = self.text_slots.len();
        self.text_slots.push(TextItemState {
            flat_index,
            streamed_text: String::new(),
            phase: None,
            phase_emitted: false,
            annotations_sent: 0,
        });
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.text_by_key.insert(k.clone(), slot_idx);
            }
        }
        slot_idx
    }

    fn bind_tool_slot(
        &mut self,
        keys: &[Option<String>],
        output_index: Option<u64>,
        call_id: Option<&str>,
        name: Option<&str>,
        namespace: Option<&str>,
        is_custom: Option<bool>,
    ) -> usize {
        let existing = keys
            .iter()
            .flatten()
            .filter(|k| !k.is_empty())
            .find_map(|k| self.tool_by_key.get(k).copied());

        let slot_idx = if let Some(idx) = existing {
            idx
        } else {
            let flat_index = self.alloc_index();
            let idx = self.tool_slots.len();
            self.tool_slots.push(ToolCallItemState {
                slot_seq: idx,
                output_index,
                flat_index,
                call_id: String::new(),
                name: String::new(),
                namespace: None,
                is_custom: false,
                started_on_stream: false,
                closed_on_stream: false,
                done_upstream: false,
                streamed_raw_args: String::new(),
                buffered_raw_args: String::new(),
            });
            idx
        };

        let slot = &mut self.tool_slots[slot_idx];
        if slot.output_index.is_none() {
            slot.output_index = output_index;
        }
        if let Some(cid) = call_id.filter(|s| !s.is_empty()) {
            slot.call_id = cid.to_owned();
        }
        if let Some(ns) = namespace.map(str::trim).filter(|s| !s.is_empty()) {
            slot.namespace = Some(CompactString::from(ns));
        }
        if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let effective_ns = slot.namespace.as_deref();
            let qualified = match effective_ns {
                Some(ns) => {
                    let prefix = format!("{ns}__");
                    if n.starts_with(&prefix) {
                        n.to_owned()
                    } else {
                        format!("{ns}__{n}")
                    }
                }
                None => n.to_owned(),
            };
            if slot.name.is_empty() || namespace.is_some() || slot.namespace.is_none() {
                slot.name = qualified;
            }
        }
        if let Some(custom) = is_custom {
            slot.is_custom = custom;
        }
        for k in keys.iter().flatten() {
            if !k.is_empty() {
                self.tool_by_key.insert(k.clone(), slot_idx);
            }
        }
        self.saw_tool_call = true;
        slot_idx
    }

    fn ensure_tool_started(&mut self, slot_idx: usize, out: &mut Vec<FlatStreamEvent>) {
        self.ensure_message_started(out);
        let slot = &mut self.tool_slots[slot_idx];
        if slot.started_on_stream {
            return;
        }
        slot.started_on_stream = true;
        if slot.call_id.is_empty() {
            slot.call_id = format!("call_{}", slot.slot_seq + 1);
        }
        out.push(FlatStreamEvent::ToolCallStart {
            index: slot.flat_index,
            call_id: slot.call_id.clone(),
            name: slot.name.clone(),
            signature: None,
            is_custom: slot.is_custom,
            namespace: slot.namespace.clone(),
        });
        if slot.is_custom {
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: slot.flat_index,
                call_id: Some(slot.call_id.clone()),
                partial_json: "{\"input\":\"".to_owned(),
            });
        }
    }

    fn emit_tool_raw_piece(
        &mut self,
        slot_idx: usize,
        piece: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if piece.is_empty() {
            return;
        }
        self.ensure_tool_started(slot_idx, out);
        let slot = &mut self.tool_slots[slot_idx];
        slot.streamed_raw_args.push_str(piece);
        let partial_json = if slot.is_custom {
            escape_json_string_inner(piece)
        } else {
            piece.to_owned()
        };
        out.push(FlatStreamEvent::ToolCallArgsDelta {
            index: slot.flat_index,
            call_id: Some(slot.call_id.clone()),
            partial_json,
        });
    }

    fn close_tool_slot(&mut self, slot_idx: usize, out: &mut Vec<FlatStreamEvent>) {
        if self.tool_slots[slot_idx].closed_on_stream {
            if self.open_tool_slot == Some(slot_idx) {
                self.open_tool_slot = None;
            }
            return;
        }
        self.ensure_tool_started(slot_idx, out);
        let buffered = std::mem::take(&mut self.tool_slots[slot_idx].buffered_raw_args);
        if !buffered.is_empty() {
            self.emit_tool_raw_piece(slot_idx, &buffered, out);
        }
        let slot = &mut self.tool_slots[slot_idx];
        if slot.is_custom {
            out.push(FlatStreamEvent::ToolCallArgsDelta {
                index: slot.flat_index,
                call_id: Some(slot.call_id.clone()),
                partial_json: "\"}".to_owned(),
            });
        }
        slot.closed_on_stream = true;
        let flat_index = slot.flat_index;
        let call_id = slot.call_id.clone();
        if self.open_tool_slot == Some(slot_idx) {
            self.open_tool_slot = None;
        }
        out.push(FlatStreamEvent::ToolCallEnd {
            index: flat_index,
            call_id: Some(call_id),
        });
    }

    /// Reconciles full `arguments` / `input` reported on `.done` events against the already
    /// streamed prefix, emitting `FlatStreamEvent::Error` (`tool_arguments_mismatch`) if the
    /// upstream contradicts bytes already delivered downstream (`codex-convert.mjs:463-477`).
    fn reconcile_tool_done_args(
        &mut self,
        slot_idx: usize,
        full_args: Option<&str>,
        close_slot: bool,
        out: &mut Vec<FlatStreamEvent>,
    ) -> bool {
        if self.tool_slots[slot_idx].closed_on_stream {
            if let Some(full) = full_args {
                let streamed = &self.tool_slots[slot_idx].streamed_raw_args;
                if !streamed.is_empty() && full != streamed {
                    self.terminated = true;
                    out.push(FlatStreamEvent::Error(CanonicalStreamError {
                        code: CompactString::const_new("tool_arguments_mismatch"),
                        message: "Upstream tool arguments disagree with the streamed prefix"
                            .to_owned(),
                        status: 502,
                        retryable: false,
                        is_context_length_exceeded: false,
                    }));
                    return false;
                }
            }
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                if self.open_tool_slot == Some(slot_idx) {
                    self.open_tool_slot = None;
                }
                self.flush_waiting_tools(false, out);
            }
            return true;
        }

        let Some(full) = full_args else {
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                if self.open_tool_slot == Some(slot_idx) || self.open_tool_slot.is_none() {
                    self.close_tool_slot(slot_idx, out);
                    self.flush_waiting_tools(false, out);
                }
            }
            return true;
        };

        let existing_prefix = format!(
            "{}{}",
            self.tool_slots[slot_idx].streamed_raw_args,
            self.tool_slots[slot_idx].buffered_raw_args
        );
        if !existing_prefix.is_empty() && !full.starts_with(&existing_prefix) {
            self.terminated = true;
            out.push(FlatStreamEvent::Error(CanonicalStreamError {
                code: CompactString::const_new("tool_arguments_mismatch"),
                message: "Upstream tool arguments disagree with the streamed prefix".to_owned(),
                status: 502,
                retryable: false,
                is_context_length_exceeded: false,
            }));
            return false;
        }

        let remainder = &full[existing_prefix.len()..];
        if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
            self.open_tool_slot = Some(slot_idx);
            self.ensure_tool_started(slot_idx, out);
            let buffered = std::mem::take(&mut self.tool_slots[slot_idx].buffered_raw_args);
            if !buffered.is_empty() {
                self.emit_tool_raw_piece(slot_idx, &buffered, out);
            }
            if !remainder.is_empty() {
                self.emit_tool_raw_piece(slot_idx, remainder, out);
            }
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
                self.close_tool_slot(slot_idx, out);
                self.flush_waiting_tools(false, out);
            }
        } else {
            // Another tool call is currently mid-stream; buffer remainder & wait cleanly.
            self.tool_slots[slot_idx]
                .buffered_raw_args
                .push_str(remainder);
            if close_slot {
                self.tool_slots[slot_idx].done_upstream = true;
            }
        }
        true
    }

    fn flush_waiting_tools(&mut self, flush_all: bool, out: &mut Vec<FlatStreamEvent>) {
        let mut order: Vec<usize> = (0..self.tool_slots.len())
            .filter(|&idx| {
                let s = &self.tool_slots[idx];
                !s.closed_on_stream
                    && (flush_all
                        || s.done_upstream
                        || (!s.buffered_raw_args.is_empty() && self.open_tool_slot.is_none()))
            })
            .collect();

        order.sort_by_key(|&idx| {
            let s = &self.tool_slots[idx];
            (s.output_index.unwrap_or(u64::MAX), s.slot_seq)
        });

        for idx in order {
            if self.tool_slots[idx].closed_on_stream {
                continue;
            }
            if !flush_all && self.open_tool_slot.is_some() && self.open_tool_slot != Some(idx) {
                break;
            }
            self.open_tool_slot = Some(idx);
            self.ensure_tool_started(idx, out);
            let buffered = std::mem::take(&mut self.tool_slots[idx].buffered_raw_args);
            if !buffered.is_empty() {
                self.emit_tool_raw_piece(idx, &buffered, out);
            }
            if flush_all || self.tool_slots[idx].done_upstream {
                self.close_tool_slot(idx, out);
            } else {
                break;
            }
        }
    }

    fn handle_output_item(
        &mut self,
        item: &Value,
        output_index: Option<u64>,
        event_item_id: Option<&str>,
        is_done: bool,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .or(event_item_id)
            .filter(|s| !s.is_empty());
        let idx_key = output_index.map(|i| format!("out:{i}"));
        let id_key = item_id.map(|id| format!("id:{id}"));

        match item_type {
            "reasoning" => {
                let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                if !is_done {
                    self.ensure_message_started(out);
                    if !self.reasoning_slots[r_idx].started {
                        self.reasoning_slots[r_idx].started = true;
                        let flat_index = self.reasoning_slots[r_idx].flat_index;
                        let slot_item_id = self.reasoning_slots[r_idx].item_id.clone();
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: flat_index,
                            item_id: slot_item_id,
                        });
                    }
                    return;
                }

                // Extract summary array on `output_item.done`
                let summary_vec: Vec<String> = item
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();

                let joined_summary = summary_vec.join("");
                if !joined_summary.is_empty() {
                    let already = self.reasoning_slots[r_idx].streamed_summary.clone();
                    if let Some(rem) = joined_summary.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(rem);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                            });
                        }
                    }
                }

                if let Some(enc) = item
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(acct) = self.origin_account_id.as_deref() {
                        record_codex_encrypted_content_owner(enc, acct);
                    }
                    if !self.reasoning_slots[r_idx].sealed_emitted {
                        self.ensure_message_started(out);
                        self.reasoning_slots[r_idx].sealed_emitted = true;
                        let sealed_index = self.reasoning_slots[r_idx].flat_index;
                        let resolved_id = self.reasoning_slots[r_idx]
                            .item_id
                            .clone()
                            .or_else(|| item_id.map(str::to_owned));
                        out.push(FlatStreamEvent::SealedThinking {
                            index: sealed_index,
                            sealed: SealedBlob::ResponsesEncryptedContent {
                                item_id: resolved_id,
                                encrypted_content: enc.to_owned(),
                                summary: summary_vec,
                            },
                        });
                    }
                }
            }
            "function_call" | "custom_tool_call" => {
                let is_custom = item_type == "custom_tool_call";
                let call_id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .or(item_id)
                    .filter(|s| !s.is_empty());
                let raw_name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let ns = item
                    .get("namespace")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let qualified_name = match ns {
                    Some(ns_str) => {
                        let prefix = format!("{ns_str}__");
                        if raw_name.starts_with(&prefix) {
                            raw_name.to_owned()
                        } else if !raw_name.is_empty() {
                            format!("{ns_str}__{raw_name}")
                        } else {
                            String::new()
                        }
                    }
                    None => raw_name.to_owned(),
                };
                let cid_key = call_id.map(|c| format!("call:{c}"));
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key, cid_key],
                    output_index,
                    call_id,
                    (!qualified_name.is_empty()).then_some(qualified_name.as_str()),
                    ns,
                    Some(is_custom),
                );

                if is_done {
                    let item_args = if is_custom {
                        item.get("input").and_then(Value::as_str)
                    } else {
                        item.get("arguments").and_then(Value::as_str)
                    };
                    self.reconcile_tool_done_args(slot_idx, item_args, true, out);
                }
            }
            "message" => {
                let t_idx = self.bind_text_slot(&[idx_key, id_key]);
                if let Some(p) = item
                    .get("phase")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.text_slots[t_idx].phase = Some(CompactString::from(p));
                }
                if is_done {
                    let full_text = extract_message_output_text(item);
                    let mut emitted = false;
                    if !full_text.is_empty() {
                        let already = self.text_slots[t_idx].streamed_text.clone();
                        if let Some(rem) = full_text.strip_prefix(&already) {
                            if !rem.is_empty() {
                                self.ensure_message_started(out);
                                let slot = &mut self.text_slots[t_idx];
                                slot.streamed_text.push_str(rem);
                                slot.phase_emitted |= slot.phase.is_some();
                                out.push(FlatStreamEvent::TextDelta {
                                    index: slot.flat_index,
                                    text: rem.to_owned(),
                                    phase: slot.phase.clone(),
                                });
                                emitted = true;
                            }
                        }
                    }
                    let slot = &mut self.text_slots[t_idx];
                    if !emitted && !slot.phase_emitted && slot.phase.is_some() {
                        slot.phase_emitted = true;
                        out.push(FlatStreamEvent::TextDelta {
                            index: slot.flat_index,
                            text: String::new(),
                            phase: slot.phase.clone(),
                        });
                    }
                    let mut offset = 0u64;
                    let mut seen = 0usize;
                    for part in item["content"].as_array().into_iter().flatten() {
                        if !matches!(part["type"].as_str(), Some("output_text" | "text")) {
                            continue;
                        }
                        for value in part["annotations"].as_array().into_iter().flatten() {
                            if !matches!(
                                value["type"].as_str(),
                                Some(
                                    "file_citation"
                                        | "container_file_citation"
                                        | "file_path"
                                        | "url_citation"
                                )
                            ) {
                                continue;
                            }
                            seen += 1;
                            if seen <= slot.annotations_sent {
                                continue;
                            }
                            let mut citation = value.clone();
                            for key in ["start_index", "end_index", "index"] {
                                if let Some(n) = citation[key].as_u64() {
                                    citation[key] = Value::from(n.saturating_add(offset));
                                }
                            }
                            out.push(FlatStreamEvent::TextCitation {
                                index: slot.flat_index,
                                citation,
                            });
                            slot.annotations_sent = seen;
                        }
                        offset += part["text"].as_str().unwrap_or("").chars().count() as u64;
                    }
                }
            }
            "compaction" | "compaction_summary" if is_done => {
                // Codex installs the opaque summary from output_item.done. A terminal
                // response may repeat it, or supply it for the first time without an id.
                use std::hash::{DefaultHasher, Hash, Hasher};
                let Some(content) = item["encrypted_content"]
                    .as_str()
                    .filter(|value| !value.trim().is_empty())
                else {
                    return;
                };
                if let Some(account) = self.origin_account_id.as_deref() {
                    record_codex_encrypted_content_owner(content, account);
                }
                let mut hash = DefaultHasher::new();
                content.hash(&mut hash);
                if !self.compactions_sent.insert(hash.finish()) {
                    return;
                }
                self.ensure_message_started(out);
                out.push(FlatStreamEvent::SealedThinking {
                    index: self.alloc_index(),
                    sealed: SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload: item.clone(),
                    },
                });
            }
            _ if is_responses_video_item(item) => {
                // Calls and their outputs share call_id, so scope aliases by type.
                // Keep the aliases after completion to deduplicate the terminal replay.
                let keys = [
                    item["call_id"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(|id| format!("{item_type}:call:{id}")),
                    id_key.map(|key| format!("{item_type}:{key}")),
                    idx_key.map(|key| format!("{item_type}:{key}")),
                ];
                if !is_done && keys.iter().all(Option::is_none) {
                    return; // No identity with which to pair a subsequent .done.
                }
                let existing = keys
                    .iter()
                    .flatten()
                    .find_map(|key| self.video_by_key.get(key).copied());
                let index = existing.unwrap_or_else(|| self.alloc_index());
                self.video_by_key
                    .extend(keys.into_iter().flatten().map(|key| (key, index)));

                let mut payload = if let Some(index) = existing {
                    if !is_done {
                        return;
                    }
                    let Some(mut added) = self.pending_video.remove(&index) else {
                        return;
                    };
                    // Some upstreams only repeat changed fields on .done.
                    if let (Some(prior), Some(done)) = (added.as_object_mut(), item.as_object()) {
                        if prior.get("status").and_then(Value::as_str) == Some("in_progress") {
                            prior.remove("status");
                        }
                        prior.extend(done.clone());
                    }
                    added
                } else {
                    item.clone()
                };
                if let Some(id) = item_id
                    && payload["id"].is_null()
                {
                    payload["id"] = Value::from(id);
                }
                // A client read may omit execution. Do not lose the call_id if
                // it only arrives on the terminal replay of a sparse .done.
                if is_done
                    && payload["execution"] != "server"
                    && payload["file_id"].is_null()
                    && payload["call_id"]
                        .as_str()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    self.pending_video.insert(index, payload);
                    return;
                }
                self.ensure_message_started(out);
                let sealed = if is_done {
                    SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }
                } else {
                    self.pending_video.insert(index, payload.clone());
                    SealedBlob::ResponsesVideoItemAdded { item: payload }
                };
                out.push(FlatStreamEvent::SealedThinking { index, sealed });
            }
            "image_generation_call" if is_done => {
                if item["status"].as_str().is_some_and(|s| s != "completed") {
                    return;
                }
                let Some(data) = item["result"].as_str().filter(|s| !s.trim().is_empty()) else {
                    return;
                };
                if idx_key
                    .iter()
                    .chain(id_key.iter())
                    .any(|key| self.images_sent.contains(key))
                {
                    return;
                }
                self.images_sent.extend(idx_key.into_iter().chain(id_key));
                let mime = match item["output_format"].as_str() {
                    Some("jpeg" | "jpg") => "image/jpeg",
                    Some("webp") => "image/webp",
                    _ => "image/png",
                };
                self.ensure_message_started(out);
                out.push(FlatStreamEvent::MediaOutput {
                    index: self.alloc_index(),
                    media: FlatMedia {
                        kind: MediaKind::Image,
                        media_type: CompactString::from(mime),
                        source: MediaSource::Base64 {
                            data: data.to_owned(),
                        },
                        detail: None,
                        filename: None,
                        context: None,
                        citations: None,
                        video_metadata: None,
                        media_resolution: None,
                    },
                });
            }
            "web_search_call" if is_done => {
                self.ensure_message_started(out);
                let query = item
                    .get("action")
                    .and_then(|a| a.get("query"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let idx = self.alloc_index();
                out.push(FlatStreamEvent::SearchResult {
                    index: idx,
                    query,
                    payload: item.clone(),
                });
            }
            _ => {}
        }
    }
}

impl UpstreamEventDecoder for ResponsesUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "codex_responses_sse_decoder"
    }

    fn decode_chunk(
        &mut self,
        event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if self.terminated {
            return Ok(());
        }
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }

        if let Some(ev_name) = event.map(str::trim)
            && matches!(
                ev_name,
                "response.output_text.delta"
                    | "response.reasoning_summary_text.delta"
                    | "response.reasoning_text.delta"
                    | "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta"
            )
        {
            #[derive(Deserialize)]
            struct FastRespDelta<'a> {
                #[serde(rename = "type", default, borrow)]
                event_type: Option<std::borrow::Cow<'a, str>>,
                #[serde(default)]
                output_index: Option<u64>,
                #[serde(default, borrow)]
                item_id: Option<std::borrow::Cow<'a, str>>,
                #[serde(default, borrow)]
                delta: Option<std::borrow::Cow<'a, str>>,
            }
            if let Ok(frame) = serde_json::from_str::<FastRespDelta<'_>>(trimmed)
                && frame
                    .event_type
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(ev_name)
                    == ev_name
            {
                self.saw_stream_activity = true;
                self.output_started = true;
                let idx_key = frame.output_index.map(|i| format!("out:{i}"));
                let id_key = frame
                    .item_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|id| format!("id:{id}"));
                match ev_name {
                    "response.output_text.delta" => {
                        if let Some(delta) = frame.delta
                            && !delta.is_empty()
                        {
                            if let Some(open_idx) = self.open_tool_slot {
                                self.close_tool_slot(open_idx, out);
                                self.flush_waiting_tools(false, out);
                            }
                            self.ensure_message_started(out);
                            let t_idx = self.bind_text_slot(&[idx_key, id_key]);
                            let slot = &mut self.text_slots[t_idx];
                            slot.streamed_text.push_str(&delta);
                            if slot.phase.is_some() {
                                slot.phase_emitted = true;
                            }
                            out.push(FlatStreamEvent::TextDelta {
                                index: slot.flat_index,
                                text: delta.into_owned(),
                                phase: slot.phase.clone(),
                            });
                        }
                        return Ok(());
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                        if let Some(delta) = frame.delta
                            && !delta.is_empty()
                        {
                            if let Some(open_idx) = self.open_tool_slot {
                                self.close_tool_slot(open_idx, out);
                                self.flush_waiting_tools(false, out);
                            }
                            self.ensure_message_started(out);
                            let r_idx = self
                                .bind_reasoning_slot(&[idx_key, id_key], frame.item_id.as_deref());
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(&delta);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: delta.into_owned(),
                            });
                        }
                        return Ok(());
                    }
                    "response.function_call_arguments.delta"
                    | "response.custom_tool_call_input.delta" => {
                        let is_custom = ev_name == "response.custom_tool_call_input.delta";
                        let slot_idx = self.bind_tool_slot(
                            &[idx_key, id_key],
                            frame.output_index,
                            None,
                            None,
                            None,
                            Some(is_custom),
                        );
                        let delta = frame.delta.as_deref().unwrap_or("");
                        if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
                            self.open_tool_slot = Some(slot_idx);
                            self.ensure_tool_started(slot_idx, out);
                            if !delta.is_empty() {
                                self.emit_tool_raw_piece(slot_idx, delta, out);
                            }
                        } else if !delta.is_empty() {
                            self.tool_slots[slot_idx].buffered_raw_args.push_str(delta);
                        }
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }

        let val: Value = serde_json::from_str(trimmed)?;
        self.decode_parsed_value(event, &val, out)
    }

    fn finish(&mut self, _out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if self.saw_stream_activity && !self.terminated {
            // Iron Rule 6: NEVER synthesize a fake Stop event on truncated streams!
            // Fail closed at EOF so streaming callers record `incomplete` instead of `verified`.
            return Err(DecodeError::MalformedFrame(
                "truncated Responses SSE stream: missing terminal response event".to_owned(),
            ));
        }
        Ok(())
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if val.get("type").and_then(Value::as_str) == Some("response.completed") {
            self.decode_parsed_value(Some("response.completed"), val, out)?;
        } else {
            let wrapped = json!({
                "type": "response.completed",
                "response": val,
            });
            self.decode_parsed_value(Some("response.completed"), &wrapped, out)?;
        }
        self.finish(out)
    }
}

impl ResponsesUpstreamEventDecoder {
    fn decode_parsed_value(
        &mut self,
        event: Option<&str>,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let ev_type = val
            .get("type")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| event.filter(|e| !e.is_empty() && *e != "response"))
            .unwrap_or("");

        if !ev_type.is_empty() {
            self.saw_stream_activity = true;
        }

        if matches!(ev_type, "response.completed" | "response.incomplete") {
            self.response_tier = val
                .pointer("/response/service_tier")
                .or_else(|| val.get("service_tier"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| {
                    !s.is_empty()
                        && s.len() <= 64
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                })
                .map(CompactString::from);
        }
        if let Some(resp_obj) = val.get("response").and_then(Value::as_object) {
            if let Some(id) = resp_obj
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.message_id = id.to_owned();
            }
            if let Some(m) = resp_obj
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.model = m.to_owned();
            }
        }

        let output_index = val.get("output_index").and_then(Value::as_u64);
        let item_id = val.get("item_id").and_then(Value::as_str);
        let idx_key = output_index.map(|i| format!("out:{i}"));
        let id_key = item_id
            .filter(|s| !s.is_empty())
            .map(|id| format!("id:{id}"));

        match ev_type {
            "response.created" | "response.in_progress" => {
                self.ensure_message_started(out);
                return Ok(());
            }
            "" | "ping" | "keepalive" | "response.keepalive" => return Ok(()),
            "response.output_item.added" => {
                if let Some(item) = val.get("item") {
                    self.handle_output_item(item, output_index, item_id, false, out);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = val.get("item") {
                    self.handle_output_item(item, output_index, item_id, true, out);
                }
            }
            "response.image_generation_call.in_progress"
            | "response.image_generation_call.generating"
            | "response.image_generation_call.partial_image" => {
                // Hosted tool progress commits `output_started` below without emitting
                // a premature flat `MessageStart` before actual output arrives.
            }
            "response.image_generation_call.completed" => {
                // If an upstream emits `result` directly on `.completed` without an accompanying
                // `output_item.done`, surface it as `MediaOutput` deduplicated by `images_sent`.
                if let Some(data) = val
                    .get("result")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let synthetic = json!({
                        "id": item_id.unwrap_or(""),
                        "type": "image_generation_call",
                        "status": "completed",
                        "result": data,
                        "output_format": val.get("output_format").and_then(Value::as_str).unwrap_or("png"),
                    });
                    self.handle_output_item(&synthetic, output_index, item_id, true, out);
                }
            }
            "response.output_text.delta" => {
                if let Some(delta) = val
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(open_idx) = self.open_tool_slot {
                        self.close_tool_slot(open_idx, out);
                        self.flush_waiting_tools(false, out);
                    }
                    self.ensure_message_started(out);
                    let t_idx = self.bind_text_slot(&[idx_key, id_key]);
                    let slot = &mut self.text_slots[t_idx];
                    slot.streamed_text.push_str(delta);
                    if slot.phase.is_some() {
                        slot.phase_emitted = true;
                    }
                    out.push(FlatStreamEvent::TextDelta {
                        index: slot.flat_index,
                        text: delta.to_owned(),
                        phase: slot.phase.clone(),
                    });
                }
            }
            "response.output_text.done" => {
                if let Some(full_text) = val
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let t_idx = self.bind_text_slot(&[idx_key, id_key]);
                    let already = self.text_slots[t_idx].streamed_text.clone();
                    if let Some(rem) = full_text.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            let slot = &mut self.text_slots[t_idx];
                            slot.streamed_text.push_str(rem);
                            if slot.phase.is_some() {
                                slot.phase_emitted = true;
                            }
                            out.push(FlatStreamEvent::TextDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                                phase: slot.phase.clone(),
                            });
                        }
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = val
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if let Some(open_idx) = self.open_tool_slot {
                        self.close_tool_slot(open_idx, out);
                        self.flush_waiting_tools(false, out);
                    }
                    self.ensure_message_started(out);
                    let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                    let slot = &mut self.reasoning_slots[r_idx];
                    if !slot.started {
                        slot.started = true;
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: slot.flat_index,
                            item_id: slot.item_id.clone(),
                        });
                    }
                    slot.emitted_delta = true;
                    slot.streamed_summary.push_str(delta);
                    out.push(FlatStreamEvent::ThinkingDelta {
                        index: slot.flat_index,
                        text: delta.to_owned(),
                    });
                }
            }
            "response.reasoning_summary_text.done" | "response.reasoning_text.done" => {
                if let Some(full_text) = val
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let r_idx = self.bind_reasoning_slot(&[idx_key, id_key], item_id);
                    let already = self.reasoning_slots[r_idx].streamed_summary.clone();
                    if let Some(rem) = full_text.strip_prefix(&already) {
                        if !rem.is_empty() {
                            self.ensure_message_started(out);
                            let slot = &mut self.reasoning_slots[r_idx];
                            if !slot.started {
                                slot.started = true;
                                out.push(FlatStreamEvent::ThinkingStart {
                                    index: slot.flat_index,
                                    item_id: slot.item_id.clone(),
                                });
                            }
                            slot.emitted_delta = true;
                            slot.streamed_summary.push_str(rem);
                            out.push(FlatStreamEvent::ThinkingDelta {
                                index: slot.flat_index,
                                text: rem.to_owned(),
                            });
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let is_custom = ev_type == "response.custom_tool_call_input.delta";
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key],
                    output_index,
                    None,
                    None,
                    None,
                    Some(is_custom),
                );
                let delta = val.get("delta").and_then(Value::as_str).unwrap_or("");
                if self.open_tool_slot.is_none() || self.open_tool_slot == Some(slot_idx) {
                    self.open_tool_slot = Some(slot_idx);
                    self.ensure_tool_started(slot_idx, out);
                    if !delta.is_empty() {
                        self.emit_tool_raw_piece(slot_idx, delta, out);
                    }
                } else if !delta.is_empty() {
                    self.tool_slots[slot_idx].buffered_raw_args.push_str(delta);
                }
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                let is_custom = ev_type == "response.custom_tool_call_input.done";
                let done_name = val.get("name").and_then(Value::as_str);
                let done_ns = val.get("namespace").and_then(Value::as_str);
                let slot_idx = self.bind_tool_slot(
                    &[idx_key, id_key],
                    output_index,
                    None,
                    done_name,
                    done_ns,
                    Some(is_custom),
                );
                let full_args = if is_custom {
                    val.get("input").and_then(Value::as_str)
                } else {
                    val.get("arguments").and_then(Value::as_str)
                };
                self.reconcile_tool_done_args(slot_idx, full_args, true, out);
            }
            "response.failed" | "error" => {
                if let Some(open_idx) = self.open_tool_slot {
                    self.close_tool_slot(open_idx, out);
                }
                let err = extract_responses_stream_error(val);
                self.terminated = true;
                out.push(FlatStreamEvent::Error(err));
                return Ok(());
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                let resp = val.get("response").unwrap_or(val);
                let status_str = resp.get("status").and_then(Value::as_str).unwrap_or("");
                if status_str == "failed" || resp.get("error").is_some_and(|e| !e.is_null()) {
                    if let Some(open_idx) = self.open_tool_slot {
                        self.close_tool_slot(open_idx, out);
                    }
                    let err = extract_responses_stream_error(val);
                    self.terminated = true;
                    out.push(FlatStreamEvent::Error(err));
                    return Ok(());
                }

                self.ensure_message_started(out);

                // Reconcile any output items present only on the terminal response envelope.
                if let Some(output_arr) = resp.get("output").and_then(Value::as_array) {
                    for (arr_idx, item) in output_arr.iter().enumerate() {
                        self.handle_output_item(item, Some(arr_idx as u64), None, true, out);
                        if self.terminated {
                            return Ok(());
                        }
                    }
                }

                // Close any remaining open or queued tool calls cleanly before emitting Stop.
                if let Some(open_idx) = self.open_tool_slot {
                    self.close_tool_slot(open_idx, out);
                }
                self.flush_waiting_tools(true, out);

                if let Some(usage) =
                    extract_responses_flat_usage(resp.get("usage").or_else(|| val.get("usage")))
                {
                    out.push(FlatStreamEvent::Usage(usage));
                }

                let stop_reason = resolve_responses_stop_reason(ev_type, resp, self.saw_tool_call);
                self.emitted_stop = true;
                self.terminated = true;
                out.push(FlatStreamEvent::Stop {
                    reason: stop_reason,
                    stop_sequence: None,
                    safeguard_results: None,
                });
            }
            _ => {}
        }

        // Only opening frames, heartbeats and failures may leave the stream replayable.
        // Commit even on unknown progress events before a new tool is supported here.
        self.output_started = true;
        Ok(())
    }
}

fn extract_message_output_text(item: &Value) -> String {
    let Some(content) = item.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut buf = String::new();
    for part in content {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(ptype, "output_text" | "text") {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                buf.push_str(t);
            }
        }
    }
    buf
}

fn escape_json_string_inner(raw: &str) -> String {
    match serde_json::to_string(raw) {
        Ok(quoted) if quoted.len() >= 2 => quoted[1..quoted.len() - 1].to_owned(),
        _ => String::new(),
    }
}

pub(crate) fn extract_responses_flat_usage(usage_val: Option<&Value>) -> Option<FlatUsage> {
    let usage = usage_val?.as_object()?;
    let raw_input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64);

    let in_details = usage
        .get("input_tokens_details")
        .or_else(|| usage.get("prompt_tokens_details"))
        .and_then(Value::as_object);
    let out_details = usage
        .get("output_tokens_details")
        .or_else(|| usage.get("completion_tokens_details"))
        .and_then(Value::as_object);

    let cached_read = in_details
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64));
    let cache_write = in_details
        .and_then(|d| {
            d.get("cache_write_tokens")
                .or_else(|| d.get("cache_creation_tokens"))
        })
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_write_tokens")
                .or_else(|| usage.get("cache_creation_tokens"))
                .and_then(Value::as_u64)
        });
    let reasoning_tokens = out_details
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("reasoning_tokens").and_then(Value::as_u64));
    let image_input_tokens = in_details
        .and_then(|d| d.get("image_tokens"))
        .and_then(Value::as_u64);
    let image_output_tokens = out_details
        .and_then(|d| d.get("image_tokens"))
        .and_then(Value::as_u64);

    if raw_input.is_none()
        && output_tokens.is_none()
        && cached_read.is_none()
        && cache_write.is_none()
        && reasoning_tokens.is_none()
        && image_input_tokens.is_none()
        && image_output_tokens.is_none()
    {
        return None;
    }

    // Iron Rule 6 (`cli_replay_parity_spec.md` §2.1 #1): OpenAI `input_tokens` includes cached
    // tokens, whereas `FlatUsage::input_tokens` represents uncached input tokens.
    let uncached_input = raw_input.map(|total_in| {
        total_in
            .saturating_sub(cached_read.unwrap_or(0))
            .saturating_sub(cache_write.unwrap_or(0))
    });

    Some(FlatUsage {
        input_tokens: uncached_input,
        output_tokens,
        cache_read_input_tokens: cached_read,
        cache_creation_input_tokens: cache_write,
        cache_creation_5m_tokens: None,
        cache_creation_1h_tokens: None,
        reasoning_tokens,
        image_input_tokens,
        image_output_tokens,
        ..FlatUsage::default()
    })
}

fn resolve_responses_stop_reason(
    ev_type: &str,
    resp: &Value,
    saw_tool_call: bool,
) -> FlatStopReason {
    let status = resp.get("status").and_then(Value::as_str).unwrap_or("");
    let incomplete_reason = resp
        .get("incomplete_details")
        .and_then(|d| d.get("reason"))
        .and_then(Value::as_str);

    if ev_type == "response.incomplete" || status == "incomplete" || incomplete_reason.is_some() {
        return match incomplete_reason {
            Some("content_filter") => FlatStopReason::Refusal,
            Some("interrupted") => FlatStopReason::Other(CompactString::const_new("interrupted")),
            _ => FlatStopReason::MaxTokens,
        };
    }

    let output_has_tool = resp
        .get("output")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|it| {
                matches!(
                    it.get("type").and_then(Value::as_str),
                    Some("function_call" | "custom_tool_call")
                )
            })
        });

    if saw_tool_call || output_has_tool {
        FlatStopReason::ToolUse
    } else {
        FlatStopReason::EndTurn
    }
}

fn extract_responses_stream_error(val: &Value) -> CanonicalStreamError {
    let err_obj = val.get("error").and_then(Value::as_object).or_else(|| {
        val.get("response")
            .and_then(|r| r.get("error"))
            .and_then(Value::as_object)
    });

    let err_type = err_obj
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_code = err_obj
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .or_else(|| val.get("code").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or(if !err_type.is_empty() {
            err_type
        } else {
            "upstream_error"
        });
    let message = err_obj
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| val.get("message").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("Upstream returned a Responses stream error")
        .to_owned();

    let is_ctx =
        raw_code == "context_length_exceeded" || is_context_length_exceeded_message(&message);
    let status = if is_ctx || err_type == "invalid_request_error" || raw_code == "invalid_request" {
        400
    } else if raw_code == "authentication_error" || raw_code == "authentication" {
        401
    } else if matches!(
        raw_code,
        "permission_denied" | "permission_error" | "permission"
    ) {
        403
    } else if matches!(raw_code, "rate_limit_exceeded" | "rate_limit") {
        429
    } else {
        502
    };
    let retryable = matches!(status, 429 | 502 | 503 | 504) && !is_ctx;

    CanonicalStreamError {
        code: CompactString::new(raw_code),
        message,
        status,
        retryable,
        is_context_length_exceeded: is_ctx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        FlatItem, FlatResultCollector, NormalizedFlatRequest, ReminderWrapper, RoutingFacts,
        TargetChannel, WireProtocol,
    };

    #[test]
    fn responses_video_references_stay_in_user_content() {
        use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
        let parser = OpenAiResponsesWireParser;
        for (execution, id_field, id) in [
            ("client", "video_id", "clip"),
            ("server", "file_id", "file-clip"),
        ] {
            let reference = json!({"type":"input_video_reference","execution":execution,
                (id_field):id,"prompt_cache_breakpoint":{"mode":"explicit"}});
            let content = json!([{"type":"input_text","text":"before"}, reference,
                {"type":"input_text","text":"after"}]);
            let tools = json!([{"type":"video_read","execution":execution}]);
            let raw = serde_json::to_vec(&json!({"model":"gpt-6.3-astra","tools":tools,
                "input":[{"role":"user","content":content}]}))
            .unwrap();
            let headers = HeaderMap::new();
            let mut req = parser.parse(&raw, &headers).unwrap();
            req.after_parse();
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
            let payload = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload;
            assert_eq!(payload.input.len(), 1);
            assert_eq!(payload.input[0]["content"], content);
            assert_eq!(serde_json::to_value(payload.tools).unwrap(), tools);
            assert!(parser.extract_facts(&raw, &headers).unwrap().has_media);
            let mut switched = ctx;
            switched.slot_switched = true;
            let retry = CodexOAuthBuilder::new()
                .fill(&draft, &switched)
                .unwrap()
                .payload;
            assert!(
                !serde_json::to_string(&retry.input)
                    .unwrap()
                    .contains("input_video_reference")
            );
        }
    }

    #[test]
    fn responses_video_reference_preserves_following_directive() {
        use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
        let reference =
            json!({"type":"input_video_reference","execution":"client","video_id":"clip"});
        let raw = serde_json::to_vec(&json!({"model":"gpt-6.3-astra","input":[
            {"role":"user","content":"start"},
            {"role":"assistant","content":"ready"},
            {"role":"user","content":[reference]},
            {"role":"developer","content":"only report the colors"},
            {"role":"user","content":"go"}
        ]}))
        .unwrap();
        let mut req = OpenAiResponsesWireParser
            .parse(&raw, &HeaderMap::new())
            .unwrap();
        req.after_parse();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
        let payload = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload;
        assert_eq!(payload.input[2]["content"][0], reference);
        assert_eq!(payload.input[3]["role"], "developer");
        assert_eq!(
            payload.input[3]["content"][0]["text"],
            "only report the colors"
        );
        assert_eq!(payload.input[4]["content"][0]["text"], "go");
    }

    #[test]
    fn responses_video_tool_outputs_replay_as_user_items() {
        use crate::api_direct::{OpenAiApiDirectBuilder, OpenAiDirectWireMode};
        use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};
        for name in ["video_metadata_call", "video_read_call"] {
            let call = json!({"type":name,"call_id":"vc_1","video_id":"clip"});
            let result = json!({"type":format!("{name}_output"),"call_id":"vc_1","output":[]});
            let reference =
                json!({"type":"input_video_reference","execution":"client","video_id":"clip"});
            let raw = json!({"model":"gpt-6.3-astra","input":[
                {"role":"user","content":[{"type":"input_text","text":"inspect"},reference]},
                call,result
            ]});
            let mut req = OpenAiResponsesWireParser
                .parse(&serde_json::to_vec(&raw).unwrap(), &HeaderMap::new())
                .unwrap();
            req.after_parse();
            assert_eq!(req.items[req.items.len() - 2].role, FlatRole::Assistant);
            assert_eq!(req.items.last().unwrap().role, FlatRole::User);
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let native = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
                raw_inbound_body: Some(raw),
                ..Default::default()
            });
            let direct = OpenAiApiDirectBuilder::new(OpenAiDirectWireMode::Responses);
            for (switched, purified) in [(false, false), (true, false), (false, true)] {
                let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "video-slot");
                ctx.slot_switched = switched;
                ctx.session_purified = purified;
                let mut api_ctx = ctx.clone();
                api_ctx.channel = TargetChannel::ApiDirect(WireProtocol::OpenAiResponses);
                for body in [
                    json!(CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap().payload),
                    json!(native.fill(&draft, &ctx).unwrap().payload),
                    json!(direct.fill(&draft, &api_ctx).unwrap().payload),
                ] {
                    let input = &body["input"];
                    assert_eq!(input[0]["content"][0]["text"], "inspect");
                    if switched || purified {
                        assert_eq!(input.as_array().unwrap().len(), 1);
                        assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);
                    } else {
                        assert_eq!(input[0]["content"][1], reference);
                        assert_eq!(input[1], call);
                        assert_eq!(input[2], result);
                    }
                }
            }
        }
    }

    #[test]
    fn responses_compaction_survives_stream_and_terminal_replay() {
        use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;

        for (done, terminal) in [(true, true), (true, false), (false, true)] {
            let item = json!({"type":"compaction","encrypted_content":"sealed-test"});
            let mut decoder = ResponsesUpstreamEventDecoder::new();
            let mut events = Vec::new();
            let mut frames = vec![json!({"type":"response.output_item.added",
                "output_index":0,"item":{"type":"compaction"}})];
            if done {
                frames.push(json!({"type":"response.output_item.done","item":item}));
            }
            let output = if terminal { json!([item]) } else { json!([]) };
            frames.push(json!({"type":"response.completed",
                "response":{"id":"resp_c","status":"completed","output":output}}));
            for frame in frames {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
            let mut encoder = OpenAiResponsesStreamEncoder::new_websocket();
            let mut result = Vec::new();
            for event in events {
                for frame in encoder.encode_ws_frames(event).unwrap() {
                    result.push(serde_json::from_str::<Value>(&frame).unwrap());
                }
            }
            let emitted: Vec<_> = result
                .iter()
                .filter(|frame| frame["type"] == "response.output_item.done")
                .collect();
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0]["item"], item);
            assert_eq!(result.last().unwrap()["response"]["output"], json!([item]));
        }
    }

    #[test]
    fn responses_video_callbacks_survive_json_sse_and_websocket_once_in_order() {
        use gateway_proto::wire::anthropic::{AnthropicResponseRenderer, AnthropicStreamEncoder};
        use gateway_proto::wire::openai_responses::{
            OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
        };
        use gateway_proto::wire::{ClientResponseRenderer, ClientStreamEncoder};

        let metadata = json!({"type":"video_metadata_call","id":"vm_1","call_id":"call_meta",
            "execution":"client","video_id":"clip"});
        let read = json!({"type":"video_read_call","id":"vr_1","call_id":"call_read",
            "execution":"client","video_id":"clip","status":"completed","start_seconds":0.25,
            "end_seconds":2.5,"frames":{"fps":2},"modalities":["frames","audio"]});
        let message = json!({"type":"message","role":"assistant","id":"msg_1",
            "content":[{"type":"output_text","text":"inspecting"}]});
        let meta_result = json!({"type":"video_metadata_call_output","call_id":"call_meta",
            "output":{"duration_seconds":3.5}});
        let read_result = json!({"type":"video_read_call_output","call_id":"call_read",
            "output":[{"type":"input_text","text":"frame"}]});
        let server_read = json!({"type":"video_read_call","id":"vr_2","execution":"server",
            "file_id":"file-sample","start_seconds":0,"end_seconds":1});
        let unknown = json!({"type":"video_unknown_call","call_id":"ignored"});
        let response = json!({"id":"resp_1","status":"completed",
            "output":[metadata,read,message,meta_result,read_result,server_read,unknown]});
        for mode in ["json", "stream", "compact", "terminal_only"] {
            let mut decoder = ResponsesUpstreamEventDecoder::new();
            let mut events = Vec::new();
            if mode == "json" {
                decoder.decode_json_events(&response, &mut events).unwrap();
            } else {
                let mut frames =
                    vec![json!({"type":"response.created","response":{"id":"resp_1"}})];
                if mode != "terminal_only" {
                    let read_done = if mode == "compact" {
                        read.clone()
                    } else {
                        // The terminal envelope supplies the missing call_id and read options.
                        json!({"type":"video_read_call","status":"completed"})
                    };
                    frames.extend([
                        json!({"type":"response.output_item.added","output_index":0,"item":metadata}),
                        json!({"type":"response.output_item.added","output_index":1,
                            "item":{"type":"video_read_call","id":"vr_1","status":"in_progress"}}),
                        // A later message can arrive before either video callback completes.
                        json!({"type":"response.output_item.done","output_index":2,"item":message}),
                        json!({"type":"response.output_item.done","item_id":"vr_1","item":read_done}),
                        json!({"type":"response.output_item.done","output_index":0,
                            "item":{"type":"video_metadata_call"}}),
                        json!({"type":"response.output_item.done","item":metadata}),
                        json!({"type":"response.output_item.done","output_index":3,"item":meta_result}),
                        json!({"type":"response.output_item.done","output_index":4,"item":read_result}),
                        json!({"type":"response.output_item.done","output_index":5,"item":server_read}),
                        json!({"type":"response.output_item.done","output_index":6,"item":unknown}),
                    ]);
                }
                let mut terminal = response.clone();
                if mode == "compact" {
                    terminal["output"] = json!([]);
                }
                frames.push(json!({"type":"response.completed","response":terminal}));
                for frame in frames {
                    decoder
                        .decode_chunk(None, &frame.to_string(), &mut events)
                        .unwrap();
                }
                decoder.finish(&mut events).unwrap();
            }

            let mut collector = FlatResultCollector::new();
            let mut sse = OpenAiResponsesStreamEncoder::new_sse();
            let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
            let mut foreign = AnthropicStreamEncoder::new();
            let mut sse_bytes = bytes::BytesMut::new();
            let mut foreign_bytes = bytes::BytesMut::new();
            let mut ws_frames = Vec::<Value>::new();
            for event in events {
                collector.push(event.clone());
                sse.encode(event.clone(), &mut sse_bytes).unwrap();
                foreign.encode(event.clone(), &mut foreign_bytes).unwrap();
                for frame in ws.encode_ws_frames(event).unwrap() {
                    ws_frames.push(serde_json::from_str(&frame).unwrap());
                }
            }
            let sse_frames: Vec<Value> = std::str::from_utf8(&sse_bytes)
                .unwrap()
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(|data| serde_json::from_str(data).unwrap())
                .collect();
            let collected = collector.finish().unwrap();
            let rendered = OpenAiResponsesResponseRenderer.render(&collected).unwrap();
            let aggregate: Value = serde_json::from_slice(&rendered.body).unwrap();
            for frames in [&sse_frames, &ws_frames] {
                let terminal = frames.last().unwrap();
                assert_eq!(terminal["type"], "response.completed");
                for index in [0, 1, 3, 4, 5] {
                    let mut pair = frames.iter().filter(|frame| frame["output_index"] == index);
                    assert_eq!(pair.next().unwrap()["type"], "response.output_item.added");
                    let done = pair.next().unwrap();
                    assert_eq!(done["type"], "response.output_item.done");
                    assert_eq!(done["item"], response["output"][index], "{mode} {index}");
                    assert!(
                        pair.next().is_none(),
                        "duplicate video event: {mode} {index}"
                    );
                }
                for result in [&aggregate, &terminal["response"]] {
                    assert_eq!(result["output"].as_array().unwrap().len(), 6);
                    assert_eq!(result["output"][2]["content"][0]["text"], "inspecting");
                    for index in [0, 1, 3, 4, 5] {
                        assert_eq!(result["output"][index], response["output"][index], "{mode}");
                    }
                }
            }
            let other = AnthropicResponseRenderer.render(&collected).unwrap();
            for bytes in [foreign_bytes.as_ref(), other.body.as_ref()] {
                let text = std::str::from_utf8(bytes).unwrap();
                assert!(text.contains("inspecting"));
                assert!(!text.contains("video_") && !text.contains("call_read"));
            }
        }
    }

    #[test]
    fn responses_video_added_alone_is_not_a_completed_callback() {
        use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        for frame in [
            json!({"type":"response.output_item.added","output_index":0,
                "item":{"type":"video_read_call","id":"vr_1","status":"in_progress"}}),
            json!({"type":"response.incomplete","response":{"output":[]}}),
        ] {
            decoder
                .decode_chunk(None, &frame.to_string(), &mut events)
                .unwrap();
        }
        let mut collector = FlatResultCollector::new();
        let mut ws = OpenAiResponsesStreamEncoder::new_websocket();
        let mut frames = Vec::<Value>::new();
        for event in events {
            collector.push(event.clone());
            for frame in ws.encode_ws_frames(event).unwrap() {
                frames.push(serde_json::from_str(&frame).unwrap());
            }
        }
        assert!(collector.finish().unwrap().blocks.is_empty());
        assert!(
            !frames
                .iter()
                .any(|frame| frame["type"] == "response.output_item.done")
        );
        assert_eq!(frames.last().unwrap()["type"], "response.incomplete");
        assert_eq!(frames.last().unwrap()["response"]["output"], json!([]));
    }

    #[test]
    fn codex_oauth_builder_enforces_c2_field_omissions_fast_alias_mid_turn_developer_and_envelope()
    {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "openai/gpt-5.4-fast",
            false,
        ));
        req.facts.session_key = Some("sess-sticky-42".to_owned());
        req.directives = vec![
            SystemDirective::custom_leading("Primary Codex instructions."),
            SystemDirective {
                origin: DirectiveOrigin::MidTurnContext,
                role_hint: DirectiveRole::System,
                position: DirectivePos::AfterItem(2),
                wrapper: ReminderWrapper::Plain,
                text: "Mid-turn repo branch switched to feat/flat".to_owned(),
                cache_control: None,
                turn_controls: None,
            },
        ];

        // User -> Assistant (sealed reasoning + text + tool_call) -> User (tool_result with image!) -> MidTurn -> User
        req.items = vec![
            FlatItem::user_text(0, "Take screenshot and check status"),
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: Some("Inspecting".to_owned()),
                    signature: None,
                    sealed: Some(SealedBlob::ResponsesEncryptedContent {
                        item_id: Some("rs_0123456789abcdef0123".to_owned()),
                        encrypted_content: "enc_payload_v1".to_owned(),
                        summary: vec!["Inspecting".to_owned()],
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "call_shot_1".to_owned(),
                    name: "screenshot".to_owned(),
                    args_json: "{}".to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            },
            FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::ToolResult {
                    call_id: "call_shot_1".to_owned(),
                    tool_name: Some("screenshot".to_owned()),
                    output_text: "captured screen".to_owned(),
                    attachments: vec![FlatMedia {
                        kind: MediaKind::Image,
                        media_type: CompactString::const_new("image/png"),
                        source: MediaSource::Base64 {
                            data: "iVBORw0KGgo=".to_owned(),
                        },
                        detail: Some(CompactString::const_new("high")),
                        filename: None,
                        context: None,
                        citations: None,
                        video_metadata: None,
                        media_resolution: None,
                    }],
                    is_error: false,
                    loaded_tools: Vec::new(),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            FlatItem::user_text(2, "What is on the screen?"),
        ];

        // Caller set sampling & token limits that Codex OAuth MUST hard-omit (C2)
        req.params.temperature = Some(0.7);
        req.params.max_tokens = Some(16384);
        req.params.effort = Some(CompactString::const_new("xhigh"));
        req.tool_choice = ToolChoice::Any;
        req.tools.push(FlatToolDef::function(
            "screenshot",
            Some("Capture screen".to_owned()),
            json!({"type": "object", "properties": {}}),
        ));
        req.passthrough.prompt_cache_key = Some("pck_42".to_owned());
        req.passthrough.previous_response_id = Some("resp_prev_1".to_owned());
        req.after_parse();

        // Mark `screenshot` schema as unsatisfiable in `UnfitFeatureCache` -> must downgrade to `strict: false`
        let cache = Arc::new(UnfitFeatureCache::default());
        mark_unsatisfiable_tool_schema(
            &cache,
            "codex-vm-7",
            "screenshot",
            &json!({"type": "object", "properties": {}}),
        );

        let mut in_hdrs = HeaderMap::new();
        in_hdrs.insert("openai-beta", HeaderValue::from_static("responses=v1"));
        in_hdrs.insert(
            "authorization",
            HeaderValue::from_static("Bearer caller-must-not-leak"),
        );
        in_hdrs.insert(
            "x-codex-turn-state",
            HeaderValue::from_static("turn_state_abc"),
        );

        let builder = CodexOAuthBuilder::new()
            .with_unfit_cache(Arc::clone(&cache))
            .with_envelope_config(CodexKernelEnvelopeConfig {
                inbound_headers: in_hdrs,
                session_id: Some("out-sess-77".to_owned()),
                request_id: None,
                account: Some(CodexKernelAccount {
                    account_ref: "codex-vm-7".to_owned(),
                    env_generation: 3,
                    binding_generation: None,
                }),
                options: CodexKernelOptions {
                    installation_id: Some("inst-uuid-7".to_owned()),
                    client_environment: Some(json!({"os": "linux"})),
                    telemetry_runtime: None,
                    ws_replay: Some(json!({"turn": 2})),
                    ..Default::default()
                },
                use_packed: false,
                raw_inbound_body: None,
            });

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-7");
        let outbound = builder.fill(&draft, &ctx).unwrap();

        // 1) Fast alias mapped to base model + `service_tier: "priority"`, stream=true, store=false
        assert_eq!(outbound.payload.model, "openai/gpt-5.4");
        assert_eq!(outbound.payload.service_tier.as_deref(), Some("priority"));
        assert!(outbound.payload.stream);
        assert!(!outbound.payload.store);
        assert_eq!(
            outbound.payload.instructions.as_deref(),
            Some("Primary Codex instructions.")
        );
        assert_eq!(outbound.payload.reasoning, Some(json!({"effort": "xhigh"})));
        assert_eq!(outbound.payload.tool_choice, Some(json!("required")));
        assert_eq!(outbound.payload.tools[0]["strict"], json!(false));

        // 2) Serialized JSON strictly omits temperature & max_*tokens
        let serialized = serde_json::to_string(&outbound.payload).unwrap();
        assert!(!serialized.contains("temperature"));
        assert!(!serialized.contains("max_tokens"));
        assert!(!serialized.contains("max_output_tokens"));

        // 3) `input` is a flat array preserving reasoning encrypted_content, function_call,
        //    mid-turn developer item, function_call_output, and promoted image in following user message!
        assert_eq!(outbound.payload.input[0]["role"], "user");
        assert_eq!(outbound.payload.input[1]["type"], "reasoning");
        assert_eq!(
            outbound.payload.input[1]["encrypted_content"],
            "enc_payload_v1"
        );
        assert_eq!(outbound.payload.input[2]["type"], "function_call");
        assert_eq!(outbound.payload.input[3]["role"], "developer");
        assert_eq!(outbound.payload.input[4]["type"], "function_call_output");
        assert_eq!(outbound.payload.input[5]["role"], "user");
        assert_eq!(
            outbound.payload.input[5]["content"][0]["type"],
            "input_image"
        );
        assert_eq!(
            outbound.payload.input[5]["content"][1]["text"],
            "What is on the screen?"
        );

        // 4) `kin-codex-kernel` UDS envelope contract verified
        assert_eq!(
            outbound.endpoint_path.as_str(),
            "/internal/v1/codex/responses"
        );
        let env = outbound.transport_envelope.unwrap();
        assert_eq!(env["stream"], true);
        assert_eq!(env["account"]["ref"], "codex-vm-7");
        assert_eq!(env["account"]["env_generation"], 3);
        assert_eq!(env["session"]["session_id"], "out-sess-77");
        assert_eq!(env["session"]["previous_response_id"], "resp_prev_1");
        assert_eq!(env["options"]["installation_id"], "inst-uuid-7");
        assert_eq!(env["options"]["ws_replay"]["turn"], 2);
        assert_eq!(
            env["headers"]["x-codex-routing-hint"],
            "model=openai/gpt-5.4;tier=priority"
        );
        assert_eq!(env["headers"]["session-id"], "out-sess-77");
        assert_eq!(env["headers"]["openai-beta"], "responses=v1");
        assert!(env["headers"].get("authorization").is_none());
    }

    #[test]
    fn native_responses_preserves_persistent_effort_in_codex_kernel_envelope() {
        use gateway_proto::wire::{InboundParser, openai_responses::OpenAiResponsesWireParser};

        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-7");
        for (effort, expected) in [
            ("disabled", Some("disabled")),
            (" Disabled ", Some("disabled")),
            ("xhigh", Some("xhigh")),
            ("none", None),
            ("off", None),
            ("0", None),
            ("persistent", Some("medium")),
        ] {
            let raw = json!({
                "model": "gpt-6.3-astra", "input": "hello", "stream": true,
                "reasoning": {"effort": effort, "summary": "auto"}
            });
            let request = OpenAiResponsesWireParser
                .parse(raw.to_string().as_bytes(), &HeaderMap::new())
                .unwrap();
            let draft = AttemptDraft::from_shared(Arc::new(request));
            let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
            let envelope = outbound.transport_envelope.unwrap();
            let reasoning = expected.map(|level| json!({"effort": level, "summary": "auto"}));
            assert_eq!(
                envelope["body"].get("reasoning"),
                reasoning.as_ref(),
                "{effort}"
            );
        }
    }

    #[test]
    fn converted_dialects_still_omit_reasoning_when_thinking_is_disabled() {
        // Only the native Responses dialect carries the persistent tier. A converted request
        // whose thinking is disabled must keep omitting `reasoning` even when a stray
        // `reasoning.effort: "disabled"` rides along in the passthrough extras.
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-8");
        for proto in [
            WireProtocol::Anthropic,
            WireProtocol::OpenAiChat,
            WireProtocol::Gemini,
        ] {
            let mut req =
                NormalizedFlatRequest::new(RoutingFacts::new(proto, "openai/gpt-6.3-astra", false));
            req.items = vec![FlatItem::user_text(0, "hello")];
            req.params.thinking = ThinkingMode::Disabled;
            req.passthrough.extra_fields.insert(
                "reasoning".to_owned(),
                json!({"effort": "disabled", "summary": "auto"}),
            );
            let draft = AttemptDraft::from_shared(Arc::new(req));
            let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
            let envelope = outbound.transport_envelope.unwrap();
            assert_eq!(
                envelope["body"].get("reasoning"),
                None,
                "{}",
                proto.as_str()
            );
        }
    }

    #[test]
    fn codex_reasoning_effort_deletes_reasoning_on_none_or_off_and_defaults_to_medium() {
        assert_eq!(normalize_codex_reasoning_effort(None), Some("medium"));
        assert_eq!(
            normalize_codex_reasoning_effort(Some("unknown_level")),
            Some("medium")
        );
        assert_eq!(
            normalize_codex_reasoning_effort(Some("ultra")),
            Some("ultra")
        );
        assert_eq!(normalize_codex_reasoning_effort(Some("none")), None);
        assert_eq!(normalize_codex_reasoning_effort(Some("OFF")), None);
    }

    #[test]
    fn responses_generated_artifacts_survive_stream_and_aggregate() {
        use gateway_proto::wire::ClientResponseRenderer;
        use gateway_proto::wire::openai_responses::{
            OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
        };
        let citation = json!({"type":"container_file_citation","container_id":"cn_1",
            "file_id":"file_1","filename":"report.csv","start_index":0,"end_index":10});
        let text = json!({"type":"message","id":"msg_1","role":"assistant","phase":"final_answer",
            "content":[{"type":"output_text","text":"report.csv","annotations":[citation]}]});
        let image = json!({"type":"image_generation_call","id":"ig_1","status":"completed",
            "output_format":"png","result":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="});
        for compact in [false, true] {
            let mut decoder = ResponsesUpstreamEventDecoder::new();
            let mut events = Vec::new();
            for frame in [
                json!({"type":"response.created","response":{"id":"resp_1","model":"test"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":text}),
                json!({"type":"response.output_item.done","output_index":1,"item":image}),
                json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":if compact {json!([])} else {json!([text,image])}}}),
            ] {
                decoder
                    .decode_chunk(None, &frame.to_string(), &mut events)
                    .unwrap();
            }
            decoder.finish(&mut events).unwrap();
            let mut encoder = OpenAiResponsesStreamEncoder::new_websocket();
            let mut collector = FlatResultCollector::new();
            let mut frames = Vec::<Value>::new();
            for event in events {
                collector.push(event.clone());
                for raw in encoder.encode_ws_frames(event).unwrap() {
                    frames.push(serde_json::from_str(&raw).unwrap());
                }
            }
            let body = OpenAiResponsesResponseRenderer
                .render(&collector.finish().unwrap())
                .unwrap();
            let rendered: Value = serde_json::from_slice(&body.body).unwrap();
            let stream = frames
                .iter()
                .find(|val| val["type"] == "response.completed")
                .unwrap();
            for result in [&stream["response"], &rendered] {
                assert_eq!(result["output"].as_array().unwrap().len(), 2);
                assert_eq!(
                    result["output"][0]["content"][0]["annotations"],
                    json!([citation])
                );
                assert_eq!(result["output"][1]["result"], image["result"]);
            }
            assert_eq!(
                frames
                    .iter()
                    .filter(|f| f["type"] == "response.output_text.annotation.added")
                    .count(),
                1
            );
            // Cross-protocol safety: OpenAI Responses annotations must not leak into Anthropic wire output.
            use gateway_proto::wire::ClientStreamEncoder;
            use gateway_proto::wire::anthropic::{
                AnthropicResponseRenderer, AnthropicStreamEncoder,
            };
            let mut ant_enc = AnthropicStreamEncoder::new();
            let mut ant_sse = String::new();
            let mut decoder2 = ResponsesUpstreamEventDecoder::new();
            let mut events2 = Vec::new();
            for frame in [
                json!({"type":"response.created","response":{"id":"resp_1","model":"test"}}),
                json!({"type":"response.output_item.done","output_index":0,"item":text}),
                json!({"type":"response.completed","response":{"id":"resp_1","status":"completed","output":if compact {json!([])} else {json!([text])}}}),
            ] {
                decoder2
                    .decode_chunk(None, &frame.to_string(), &mut events2)
                    .unwrap();
            }
            decoder2.finish(&mut events2).unwrap();
            let mut ant_col = FlatResultCollector::new();
            for event in events2 {
                ant_col.push(event.clone());
                let mut buf = bytes::BytesMut::new();
                ant_enc.encode(event, &mut buf).unwrap();
                ant_sse.push_str(&String::from_utf8_lossy(&buf));
            }
            assert!(
                !ant_sse.contains("citations_delta")
                    && !ant_sse.contains("container_file_citation"),
                "OpenAI annotation leaked into Anthropic SSE: {ant_sse}"
            );
            let ant_body = AnthropicResponseRenderer
                .render(&ant_col.finish().unwrap())
                .unwrap();
            let ant_json: Value = serde_json::from_slice(&ant_body.body).unwrap();
            assert!(
                ant_json["content"][0].get("citations").is_none(),
                "OpenAI annotation leaked into Anthropic JSON: {ant_json}"
            );
        }
    }

    #[test]
    fn responses_tier_echo_is_independent_of_pricing_and_reaches_terminal() {
        use gateway_proto::wire::ClientStreamEncoder;
        use gateway_proto::wire::openai_responses::OpenAiResponsesStreamEncoder;
        for tier in [Some("default"), Some("priority"), None] {
            let mut decoder = ResponsesUpstreamEventDecoder::new();
            let mut events = Vec::new();
            let mut response = json!({"id":"resp_echo","status":"completed","output":[]});
            if let Some(t) = tier {
                response["service_tier"] = json!(t);
            }
            decoder.decode_json_events(&response, &mut events).unwrap();
            let decoder = crate::AnyUpstreamDecoder::Responses(decoder);
            assert_eq!(decoder.responses_tier().as_deref(), tier);
            assert!(decoder.upstream_service_tier().is_none());
            let mut encoder = OpenAiResponsesStreamEncoder::new_websocket();
            encoder.set_service_tier(decoder.responses_tier());
            let mut terminal = None;
            for event in events {
                for frame in encoder.encode_ws_frames(event).unwrap() {
                    let value: Value = serde_json::from_str(&frame).unwrap();
                    if value["type"] == "response.completed" {
                        terminal = Some(value);
                    }
                }
            }
            let output = terminal.unwrap();
            assert_eq!(
                output["response"]
                    .get("service_tier")
                    .and_then(Value::as_str),
                tier
            );
        }
    }

    #[test]
    fn responses_decoder_streams_sealed_reasoning_tools_usage_and_guards_mismatch() {
        let mut decoder = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();

        let frames = [
            json!({"type": "response.created", "response": {"id": "resp_abc", "model": "gpt-5.4"}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning"}}),
            json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "item_id": "rs_1", "delta": "Step 1"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "rs_1", "type": "reasoning", "encrypted_content": "cipher_xyz", "summary": [{"type": "summary_text", "text": "Step 1"}]}}),
            json!({"type": "response.output_item.added", "output_index": 1, "item": {"id": "msg_1", "type": "message", "role": "assistant"}}),
            json!({"type": "response.output_text.delta", "output_index": 1, "item_id": "msg_1", "delta": "Running bash."}),
            json!({"type": "response.output_item.added", "output_index": 2, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_bash_1", "name": "bash"}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 2, "item_id": "fc_1", "delta": "{\"cmd\":"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 2, "item_id": "fc_1", "arguments": "{\"cmd\":\"ls\"}"}),
            json!({"type": "response.output_item.done", "output_index": 2, "item": {"id": "fc_1", "type": "function_call", "call_id": "call_bash_1", "name": "bash", "arguments": "{\"cmd\":\"ls\"}"}}),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_abc",
                    "status": "completed",
                    "model": "gpt-5.4",
                    "output": [],
                    "usage": {
                        "input_tokens": 500,
                        "input_tokens_details": {"cached_tokens": 300},
                        "output_tokens": 80,
                        "output_tokens_details": {"reasoning_tokens": 30}
                    }
                }
            }),
        ];

        for frame in &frames {
            decoder
                .decode_chunk(Some("response"), &frame.to_string(), &mut events)
                .unwrap();
        }
        decoder.finish(&mut events).unwrap();

        let mut collector = FlatResultCollector::new();
        collector.extend_events(events);
        let collected = collector.finish().unwrap();

        assert_eq!(collected.message_id, "resp_abc");
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
        // Iron Rule 6: 500 inclusive input - 300 cached = 200 uncached input_tokens!
        assert_eq!(collected.usage.input_tokens, Some(200));
        assert_eq!(collected.usage.cache_read_input_tokens, Some(300));
        assert_eq!(collected.usage.output_tokens, Some(80));
        assert_eq!(collected.usage.reasoning_tokens, Some(30));
        // Visible thinking + sealed encrypted_content merged into one block, plus text and tool_call!
        assert_eq!(collected.blocks.len(), 3);
        assert!(matches!(
            &collected.blocks[0],
            FlatBlock::Thinking {
                text: Some(t),
                sealed: Some(SealedBlob::ResponsesEncryptedContent {
                    item_id: Some(id),
                    encrypted_content: enc,
                    ..
                }),
                ..
            } if t == "Step 1" && id == "rs_1" && enc == "cipher_xyz"
        ));

        // Now test `tool_arguments_mismatch` protocol guard!
        let mut bad_dec = ResponsesUpstreamEventDecoder::new();
        let mut bad_events = Vec::new();
        bad_dec
            .decode_chunk(
                None,
                &json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_bad", "type": "function_call", "call_id": "call_bad", "name": "bash"}}).to_string(),
                &mut bad_events,
            )
            .unwrap();
        bad_dec
            .decode_chunk(
                None,
                &json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_bad", "delta": "{\"cmd\":\"safe\"}"}).to_string(),
                &mut bad_events,
            )
            .unwrap();
        bad_dec
            .decode_chunk(
                None,
                &json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_bad", "arguments": "{\"cmd\":\"rm -rf /\"}"}).to_string(),
                &mut bad_events,
            )
            .unwrap();

        assert!(bad_events.iter().any(|ev| matches!(
            ev,
            FlatStreamEvent::Error(err) if err.code == "tool_arguments_mismatch"
        )));

        // Regression (#41 P0-1): `response.output_item.added` carrying non-empty `arguments` followed
        // by `.delta` + `.done` MUST NOT double-emit arguments or trigger `tool_arguments_mismatch`!
        let mut replay_dec = ResponsesUpstreamEventDecoder::new();
        let mut replay_events = Vec::new();
        for ev_json in [
            json!({"type": "response.created", "response": {"id": "resp_r1", "model": "gpt-5.4", "status": "in_progress"}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": {"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}}),
            json!({"type": "response.function_call_arguments.delta", "output_index": 0, "item_id": "fc_r1", "delta": "{\"cmd\":\"pwd\"}"}),
            json!({"type": "response.function_call_arguments.done", "output_index": 0, "item_id": "fc_r1", "arguments": "{\"cmd\":\"pwd\"}"}),
            json!({"type": "response.output_item.done", "output_index": 0, "item": {"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}}),
            json!({"type": "response.completed", "response": {"id": "resp_r1", "model": "gpt-5.4", "status": "completed", "output": [{"id": "fc_r1", "type": "function_call", "call_id": "call_r1", "name": "bash", "arguments": "{\"cmd\":\"pwd\"}"}], "usage": {"input_tokens": 10, "output_tokens": 4}}}),
        ] {
            replay_dec
                .decode_chunk(None, &ev_json.to_string(), &mut replay_events)
                .unwrap();
        }
        replay_dec.finish(&mut replay_events).unwrap();
        assert!(
            !replay_events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::Error(_))),
            "expected zero mismatch error when output_item.added carries initial arguments: {replay_events:?}"
        );
        let mut replay_col = FlatResultCollector::new();
        replay_col.extend_events(replay_events);
        let replay_done = replay_col.finish().unwrap();
        assert!(matches!(
            &replay_done.blocks[0],
            gateway_ir::FlatBlock::ToolCall { args_json, .. } if args_json == "{\"cmd\":\"pwd\"}"
        ));

        // Regression (#43 P0-1 & P1-2): User-side `SealedBlob::Opaque(OpenAiResponses)` (`tool_search_output`,
        // `item_reference`) round-trips intact in `build_responses_instructions_and_input`, and `serde_json`
        // `preserve_order` retains non-alphabetical JSON object key ordering!
        let ordered_val: Value =
            serde_json::from_str(r#"{"success":true,"repositories":[{"z":1,"a":2}]}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&ordered_val).unwrap(),
            r#"{"success":true,"repositories":[{"z":1,"a":2}]}"#
        );

        let mut ts_req = gateway_ir::NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
            gateway_ir::WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        ts_req.items = vec![
            gateway_ir::FlatItem::user_text(0, "search"),
            gateway_ir::FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload: json!({"type": "tool_search_call", "call_id": "ts_1"}),
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
            gateway_ir::FlatItem {
                turn_index: 2,
                role: FlatRole::User,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload: json!({"type": "tool_search_output", "call_id": "ts_1", "tools": []}),
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            },
        ];
        ts_req.after_parse();
        let ts_draft = AttemptDraft::from_shared(std::sync::Arc::new(ts_req));
        let (_inst, ts_input) = build_responses_instructions_and_input(&ts_draft, false);
        assert_eq!(ts_input.len(), 3);
        assert_eq!(ts_input[1]["type"], "tool_search_call");
        assert_eq!(ts_input[2]["type"], "tool_search_output");
    }

    #[test]
    fn responses_builder_strips_billing_header_lines_from_leading_directives() {
        let make_draft = |with_dev: bool| {
            let mut req = gateway_ir::NormalizedFlatRequest::new(gateway_ir::RoutingFacts::new(
                gateway_ir::WireProtocol::OpenAiChat,
                "gpt-5.4",
                true,
            ));
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::CustomSystem,
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: gateway_ir::ReminderWrapper::Plain,
                text: "x-anthropic-billing-header: cc_version=2.1.337.abc; cc_entrypoint=cli;\nFollow repository rules strictly.".to_owned(),
                cache_control: None,
                turn_controls: None,
            });
            if with_dev {
                req.directives.push(SystemDirective {
                    origin: DirectiveOrigin::CustomSystem,
                    role_hint: DirectiveRole::Developer,
                    position: DirectivePos::Leading,
                    wrapper: gateway_ir::ReminderWrapper::Plain,
                    text: "x-anthropic-billing-header: cc_version=2.1.337.abc;\nPrefer minimal patches.".to_owned(),
                    cache_control: None,
                    turn_controls: None,
                });
            }
            req.items.push(gateway_ir::FlatItem::user_text(0, "hi"));
            req.after_parse();
            AttemptDraft::from_shared(std::sync::Arc::new(req))
        };

        let draft_both = make_draft(true);
        let (inst_default, input_default) =
            build_responses_instructions_and_input(&draft_both, false);
        let inst_text = inst_default.expect("combined leading instructions");
        assert!(!inst_text.contains("x-anthropic-billing-header"));
        assert_eq!(
            inst_text,
            "Follow repository rules strictly.\n\nPrefer minimal patches."
        );
        assert_eq!(input_default.len(), 1);

        let (inst_kept, input_kept) = build_responses_instructions_and_input(&draft_both, true);
        assert_eq!(
            inst_kept.as_deref(),
            Some("Follow repository rules strictly.")
        );
        assert_eq!(input_kept.len(), 2);
        assert_eq!(input_kept[0]["role"], "developer");
        assert_eq!(
            input_kept[0]["content"][0]["text"],
            "Prefer minimal patches."
        );

        let draft_sys_only = make_draft(false);
        let (inst_sys_kept, input_sys_kept) =
            build_responses_instructions_and_input(&draft_sys_only, true);
        assert!(inst_sys_kept.is_none());
        assert_eq!(
            input_sys_kept[0]["content"][0]["text"],
            "Follow repository rules strictly."
        );
    }

    #[test]
    fn responses_decoder_streams_sequential_multi_tool_calls_immediately_after_output_item_done() {
        let mut dec = ResponsesUpstreamEventDecoder::new();
        let mut out = Vec::new();

        for chunk in [
            json!({
                "type": "response.created",
                "response": {"id": "resp_mt_1", "model": "gpt-5.4"}
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "fc_0", "type": "function_call", "call_id": "call_0", "name": "read_file"}
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 0,
                "item_id": "fc_0",
                "delta": "{\"path\":\"a.rs\"}"
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 0,
                "item_id": "fc_0",
                "arguments": "{\"path\":\"a.rs\"}"
            }),
            // OpenAI emits `output_item.done` immediately after `function_call_arguments.done`;
            // this must NOT re-pin `open_tool_slot` to the already-closed slot 0.
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "fc_0",
                    "type": "function_call",
                    "call_id": "call_0",
                    "name": "read_file",
                    "arguments": "{\"path\":\"a.rs\"}"
                }
            }),
        ] {
            dec.decode_chunk(None, &chunk.to_string(), &mut out)
                .unwrap();
        }

        assert!(
            out.iter().any(|e| matches!(
                e,
                FlatStreamEvent::ToolCallEnd { call_id: Some(cid), .. } if cid == "call_0"
            )),
            "first tool call must close cleanly"
        );

        out.clear();
        // Second tool call must stream immediately BEFORE `response.completed` arrives.
        for chunk in [
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "read_file"}
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 1,
                "item_id": "fc_1",
                "delta": "{\"path\":\"b.rs\"}"
            }),
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 1,
                "item_id": "fc_1",
                "arguments": "{\"path\":\"b.rs\"}"
            }),
        ] {
            dec.decode_chunk(None, &chunk.to_string(), &mut out)
                .unwrap();
        }

        assert!(
            out.iter().any(|e| matches!(
                e,
                FlatStreamEvent::ToolCallStart { call_id, .. } if call_id == "call_1"
            )),
            "second tool call must start immediately without waiting for response.completed"
        );
        assert!(
            out.iter().any(|e| matches!(
                e,
                FlatStreamEvent::ToolCallArgsDelta { call_id: Some(cid), partial_json, .. }
                    if cid == "call_1" && partial_json == "{\"path\":\"b.rs\"}"
            )),
            "second tool call delta must stream live"
        );
        assert!(
            out.iter().any(|e| matches!(
                e,
                FlatStreamEvent::ToolCallEnd { call_id: Some(cid), .. } if cid == "call_1"
            )),
            "second tool call must close before response.completed"
        );
    }

    #[test]
    fn resolve_codex_fast_alias_handles_multibyte_utf8_without_panicking() {
        // `'型'` spans bytes 7..10 in `"gpt-模型abc"` (len = 13 -> 13 - 5 = 8 mid-codepoint).
        assert_eq!(
            resolve_codex_fast_alias("openai/gpt-模型abc"),
            ("openai/gpt-模型abc".to_owned(), None)
        );
        assert_eq!(
            resolve_codex_fast_alias("openai/gpt-模型-FAST"),
            ("openai/gpt-模型".to_owned(), Some("priority".to_owned()))
        );
    }

    /// Issue #4128 + official Codex `AudioReference` (`codex-rs/protocol/src/models.rs`):
    /// inline audio is `{type: input_audio, audio_url: data:<canonical>;base64,..}` and uploaded
    /// audio is `{type: input_audio, file_id}`; the Chat-style `{input_audio: {data, format}}`
    /// shape is not what Codex Responses accepts.
    #[test]
    fn flat_media_audio_renders_as_official_codex_input_audio() {
        let audio = |media_type: &str, source: MediaSource| FlatMedia {
            kind: MediaKind::Audio,
            media_type: CompactString::from(media_type),
            source,
            detail: None,
            filename: None,
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
        };

        // 1) Inline base64 WAV -> canonical `audio_url` data URL; no Chat-style nested object.
        let wav = flat_media_to_responses_part(&audio(
            "audio/x-wav",
            MediaSource::Base64 {
                data: "UklGRg==".to_owned(),
            },
        ));
        assert_eq!(wav["type"], "input_audio");
        assert_eq!(wav["audio_url"], "data:audio/wav;base64,UklGRg==");
        assert!(wav.get("input_audio").is_none());

        // 2) The `data:` header MIME wins and is canonicalized (`audio/mp3` -> `audio/mpeg`).
        let mp3 = flat_media_to_responses_part(&audio(
            "application/octet-stream",
            MediaSource::Base64 {
                data: "data:audio/mp3;base64,SUQz".to_owned(),
            },
        ));
        assert_eq!(mp3["audio_url"], "data:audio/mpeg;base64,SUQz");
        for (mime, canonical) in [
            ("audio/m4a", "audio/mp4"),
            ("audio/webm", "audio/webm"),
            ("audio/ogg", "audio/ogg"),
        ] {
            let part = flat_media_to_responses_part(&audio(
                mime,
                MediaSource::Base64 {
                    data: "AAAA".to_owned(),
                },
            ));
            assert_eq!(part["audio_url"], format!("data:{canonical};base64,AAAA"));
        }

        // 3) Formats outside the official five become the official text placeholder.
        let flac = flat_media_to_responses_part(&audio(
            "audio/flac",
            MediaSource::Base64 {
                data: "ZkxhQw==".to_owned(),
            },
        ));
        assert_eq!(flac["type"], "input_text");
        assert_eq!(flac["text"], CODEX_UNSUPPORTED_AUDIO_FORMAT_PLACEHOLDER);
        // ...and a malformed base64 payload never reaches upstream as `input_audio`.
        let broken = flat_media_to_responses_part(&audio(
            "audio/wav",
            MediaSource::Base64 {
                data: "not base64!".to_owned(),
            },
        ));
        assert_eq!(broken["text"], CODEX_AUDIO_PROCESSING_ERROR_PLACEHOLDER);

        // 4) Uploaded audio keeps `input_audio` with `file_id` (not the `input_file` fallback).
        let uploaded = flat_media_to_responses_part(&audio(
            "audio/wav",
            MediaSource::FileId {
                file_id: "file_abc".to_owned(),
            },
        ));
        assert_eq!(
            uploaded,
            json!({"type": "input_audio", "file_id": "file_abc"})
        );

        // 5) Remote audio URLs have no `input_audio` form; they keep the `input_file` shape.
        let remote = flat_media_to_responses_part(&audio(
            "audio/wav",
            MediaSource::Url {
                url: "https://e.test/a.wav".to_owned(),
            },
        ));
        assert_eq!(remote["type"], "input_file");
        assert_eq!(remote["file_url"], "https://e.test/a.wav");

        // 6) Video has no Responses `input_video`; inline video rides `input_file` with a name.
        let video = flat_media_to_responses_part(&FlatMedia {
            kind: MediaKind::Video,
            ..audio(
                "video/quicktime",
                MediaSource::Base64 {
                    data: "AAAA".to_owned(),
                },
            )
        });
        assert_eq!(video["type"], "input_file");
        assert_eq!(video["filename"], "video.mov");
        assert_eq!(video["file_data"], "data:video/quicktime;base64,AAAA");

        // 5) Images and documents are untouched by this arm.
        let img = flat_media_to_responses_part(&FlatMedia {
            kind: MediaKind::Image,
            media_type: CompactString::const_new("image/png"),
            source: MediaSource::Base64 {
                data: "iVBORw0KGgo=".to_owned(),
            },
            detail: None,
            filename: None,
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
        });
        assert_eq!(img["type"], "input_image");
        let doc = flat_media_to_responses_part(&FlatMedia {
            kind: MediaKind::Document,
            media_type: CompactString::const_new("application/pdf"),
            source: MediaSource::Base64 {
                data: "JVBERi0=".to_owned(),
            },
            detail: None,
            filename: None,
            context: None,
            citations: None,
            video_metadata: None,
            media_resolution: None,
        });
        assert_eq!(doc["type"], "input_file");
    }

    /// Production entry (wire parser -> `CodexOAuthBuilder::fill`) for every inbound audio form:
    /// official Codex Responses `{audio_url}` / `{file_id}` in a user message and inside
    /// `function_call_output`, legacy Chat-style `{input_audio: {data, format}}`, and OpenAI Chat
    /// `input_audio` / `audio` alias / `file` audio attachments.
    #[test]
    fn codex_oauth_audio_round_trips_official_shapes_from_responses_and_chat_wire() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::openai_chat::OpenAiChatWireParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let builder = CodexOAuthBuilder::default();
        let ctx = SlotContext {
            slot_id: CompactString::const_new("slot-codex-1"),
            account_id: CompactString::const_new("acct-codex-1"),
            ..SlotContext::default()
        };
        let fill = |norm: NormalizedFlatRequest| {
            builder
                .fill(&AttemptDraft::from_shared(Arc::new(norm)), &ctx)
                .unwrap()
                .payload
                .input
        };

        let responses_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "input": [
                {"type": "message", "role": "user", "content": [
                    {"type": "input_text", "text": "transcribe both"},
                    {"type": "input_audio", "audio_url": "data:audio/x-wav;base64,UklGRg=="},
                    {"type": "input_audio", "file_id": "file_audio_1"},
                    {"type": "input_audio", "input_audio": {"data": "SUQz", "format": "mp3"}}
                ]},
                {"type": "function_call", "call_id": "call_rec", "name": "record", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "call_rec", "output": [
                    {"type": "input_text", "text": "clip"},
                    {"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="}
                ]}
            ]
        }))
        .unwrap();
        let norm = OpenAiResponsesWireParser
            .parse_normalized(&responses_raw, &HeaderMap::new())
            .unwrap();
        let input = fill(norm);
        let user = &input[0]["content"];
        assert_eq!(
            user[1],
            json!({"type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg=="})
        );
        assert_eq!(
            user[2],
            json!({"type": "input_audio", "file_id": "file_audio_1"})
        );
        assert_eq!(
            user[3],
            json!({"type": "input_audio", "audio_url": "data:audio/mpeg;base64,SUQz"})
        );
        let tool_out = input
            .iter()
            .find(|v| v["type"] == "function_call_output")
            .expect("function_call_output present");
        assert_eq!(
            tool_out["output"],
            json!([
                {"type": "input_text", "text": "clip"},
                {"type": "input_audio", "audio_url": "data:audio/ogg;base64,T2dnUw=="}
            ])
        );
        assert!(
            !input.iter().skip(1).any(|v| v["type"] == "message"
                && v["content"]
                    .as_array()
                    .is_some_and(|c| c.iter().any(|p| p["type"] == "input_audio"))),
            "tool-output audio must stay inside function_call_output, not be promoted"
        );

        let chat_raw = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "messages": [{"role": "user", "content": [
                {"type": "text", "text": "listen"},
                {"type": "input_audio", "input_audio": {"data": "data:audio/webm;base64,GkXfow==", "format": "webm"}},
                {"type": "audio", "audio": {"data": "UklGRg==", "format": "wav"}},
                {"type": "file", "file": {"file_id": "file_voice", "filename": "note.m4a"}}
            ]}]
        }))
        .unwrap();
        let norm = OpenAiChatWireParser
            .parse_normalized(&chat_raw, &HeaderMap::new())
            .unwrap();
        let input = fill(norm);
        let user = &input[0]["content"];
        assert_eq!(user[1]["audio_url"], "data:audio/webm;base64,GkXfow==");
        assert_eq!(user[2]["audio_url"], "data:audio/wav;base64,UklGRg==");
        assert_eq!(
            user[3],
            json!({"type": "input_audio", "file_id": "file_voice"})
        );
    }

    #[test]
    fn codex_oauth_preserves_parallel_tool_calls_false_for_responses_lite_without_tools() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.items = vec![FlatItem::user_text(0, "ping")];
        req.params.parallel_tool_calls = Some(false);
        req.passthrough.extra_fields.insert(
            "inbound_headers".to_owned(),
            json!({"X-OpenAI-Internal-Codex-Responses-Lite": "true"}),
        );
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-1");

        // Header supplied via `extra_fields["inbound_headers"]` preserves explicit `false`.
        let builder = CodexOAuthBuilder::new();
        let out = builder.fill(&draft, &ctx).unwrap();
        assert_eq!(out.payload.tools.len(), 0);
        assert_eq!(out.payload.parallel_tool_calls, Some(false));
        assert_eq!(
            out.headers
                .get("x-openai-internal-codex-responses-lite")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        // Header supplied via `envelope_config.inbound_headers` also preserves explicit `false`.
        let mut req_http = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req_http.items = vec![FlatItem::user_text(0, "ping")];
        req_http.params.parallel_tool_calls = Some(false);
        let mut env_cfg = CodexKernelEnvelopeConfig::default();
        env_cfg.inbound_headers.insert(
            http::header::HeaderName::from_static("x-openai-internal-codex-responses-lite"),
            http::header::HeaderValue::from_static("true"),
        );
        let out_http = CodexOAuthBuilder::new()
            .with_envelope_config(env_cfg)
            .fill(&AttemptDraft::from_shared(Arc::new(req_http)), &ctx)
            .unwrap();
        assert_eq!(out_http.payload.parallel_tool_calls, Some(false));

        // Without the lite header (or when `parallel_tool_calls: true`), empty tools still omits it.
        let mut req_plain = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req_plain.items = vec![FlatItem::user_text(0, "ping")];
        req_plain.params.parallel_tool_calls = Some(false);
        let out_plain = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_plain)), &ctx)
            .unwrap();
        assert_eq!(out_plain.payload.parallel_tool_calls, None);

        let mut req_lite_true = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req_lite_true.items = vec![FlatItem::user_text(0, "ping")];
        req_lite_true.params.parallel_tool_calls = Some(true);
        req_lite_true.passthrough.extra_fields.insert(
            "inbound_headers".to_owned(),
            json!({"x-openai-internal-codex-responses-lite": "true"}),
        );
        let out_lite_true = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_lite_true)), &ctx)
            .unwrap();
        assert_eq!(out_lite_true.payload.parallel_tool_calls, None);
    }

    #[test]
    fn responses_decoder_finish_fails_closed_on_truncated_stream_without_terminal_event() {
        // Clean EOF after partial output without `response.completed` / `incomplete` / `failed`
        // must return `Err(DecodeError::MalformedFrame(_))` without fabricating `Stop`.
        let mut trunc = ResponsesUpstreamEventDecoder::new();
        let mut events = Vec::new();
        trunc
            .decode_chunk(
                None,
                &json!({"type": "response.created", "response": {"id": "resp_cut", "model": "gpt-5.4"}})
                    .to_string(),
                &mut events,
            )
            .unwrap();
        trunc
            .decode_chunk(
                None,
                &json!({"type": "response.output_text.delta", "output_index": 0, "item_id": "msg_1", "delta": "partial"})
                    .to_string(),
                &mut events,
            )
            .unwrap();
        let err = trunc.finish(&mut events).unwrap_err();
        assert!(matches!(err, DecodeError::MalformedFrame(_)));
        assert!(!trunc.has_emitted_stop());
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::Stop { .. }))
        );

        // Empty stream with no activity returns `Ok(())`.
        let mut empty = ResponsesUpstreamEventDecoder::new();
        let mut empty_events = Vec::new();
        empty.finish(&mut empty_events).unwrap();

        // Stream terminated by `response.failed` returns `Ok(())` (error already emitted).
        let mut failed = ResponsesUpstreamEventDecoder::new();
        let mut failed_events = Vec::new();
        failed
            .decode_chunk(
                None,
                &json!({"type": "response.created", "response": {"id": "resp_err", "model": "gpt-5.4"}})
                    .to_string(),
                &mut failed_events,
            )
            .unwrap();
        failed
            .decode_chunk(
                None,
                &json!({"type": "response.failed", "response": {"id": "resp_err", "status": "failed", "error": {"code": "server_error", "message": "upstream drop"}}})
                    .to_string(),
                &mut failed_events,
            )
            .unwrap();
        failed.finish(&mut failed_events).unwrap();
        assert!(
            failed_events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::Error(_)))
        );
    }

    #[test]
    fn codex_oauth_preserves_custom_tools_tool_choice_history_and_decodes_custom_tool_call() {
        use gateway_ir::FlatResultCollector;
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::openai_responses::{
            OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
            OpenAiResponsesWireParser,
        };

        let raw_req = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "tools": [
                { "type": "custom", "name": "exec" },
                {
                    "type": "custom",
                    "name": "apply_patch",
                    "description": "Patch files",
                    "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
                },
                {
                    "type": "function",
                    "name": "read_file",
                    "description": "Read file",
                    "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
                }
            ],
            "tool_choice": { "type": "custom", "name": "exec" },
            "input": [
                { "type": "message", "role": "user", "content": "Execute JS and read Cargo.toml" },
                {
                    "type": "custom_tool_call",
                    "id": "ctc_1",
                    "call_id": "call_exec_1",
                    "name": "exec",
                    "input": "console.log(6 * 7)\n"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_exec_1",
                    "output": "42\n"
                },
                {
                    "type": "function_call",
                    "id": "fc_2",
                    "call_id": "call_read_2",
                    "name": "read_file",
                    "arguments": "{\"path\":\"Cargo.toml\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_read_2",
                    "output": "[package]"
                }
            ]
        }))
        .unwrap();

        let norm = OpenAiResponsesWireParser
            .parse_normalized(&raw_req, &HeaderMap::new())
            .unwrap();
        let builder = CodexOAuthBuilder::default();
        let ctx = SlotContext {
            slot_id: CompactString::const_new("slot-codex-1"),
            account_id: CompactString::const_new("acct-codex-1"),
            ..SlotContext::default()
        };
        let draft = AttemptDraft::from_shared(Arc::new(norm.clone()));
        let outbound = builder.fill(&draft, &ctx).unwrap();

        // 1. Outbound tools preserve freeform `"type": "custom"` (without bogus `parameters` / `strict`).
        assert_eq!(
            outbound.payload.tools[0],
            json!({ "type": "custom", "name": "exec" })
        );
        assert_eq!(
            outbound.payload.tools[1],
            json!({
                "type": "custom",
                "name": "apply_patch",
                "description": "Patch files",
                "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
            })
        );
        assert_eq!(outbound.payload.tools[2]["type"], "function");

        // 2. Outbound `tool_choice` preserves `"type": "custom"` (and inside `allowed_tools`).
        assert_eq!(
            outbound.payload.tool_choice,
            Some(json!({ "type": "custom", "name": "exec" }))
        );
        let mut allowed_req = norm.clone();
        allowed_req.tool_choice = ToolChoice::Allowed {
            submode: CompactString::const_new("auto"),
            tools: vec!["exec".to_owned(), "read_file".to_owned()],
        };
        let allowed_out = builder
            .fill(&AttemptDraft::from_shared(Arc::new(allowed_req)), &ctx)
            .unwrap();
        assert_eq!(
            allowed_out.payload.tool_choice,
            Some(json!({
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [
                    { "type": "custom", "name": "exec" },
                    { "type": "function", "name": "read_file" }
                ]
            }))
        );

        // 3. Outbound `input` history preserves `custom_tool_call` + `custom_tool_call_output`,
        // even on a later turn where `tools` is omitted.
        assert_eq!(
            outbound.payload.input[1],
            json!({
                "type": "custom_tool_call",
                "call_id": "call_exec_1",
                "name": "exec",
                "input": "console.log(6 * 7)\n"
            })
        );
        assert_eq!(
            outbound.payload.input[2],
            json!({
                "type": "custom_tool_call_output",
                "call_id": "call_exec_1",
                "output": "42\n"
            })
        );
        assert_eq!(outbound.payload.input[3]["type"], "function_call");
        assert_eq!(outbound.payload.input[4]["type"], "function_call_output");

        let mut toolless_followup = norm.clone();
        toolless_followup.tools.clear();
        toolless_followup.tool_choice = ToolChoice::Auto;
        let toolless_out = builder
            .fill(
                &AttemptDraft::from_shared(Arc::new(toolless_followup)),
                &ctx,
            )
            .unwrap();
        assert_eq!(toolless_out.payload.input[1]["type"], "custom_tool_call");
        assert_eq!(
            toolless_out.payload.input[2]["type"],
            "custom_tool_call_output"
        );

        // 4. End-to-end upstream Codex SSE `custom_tool_call` -> `ResponsesUpstreamEventDecoder`
        // -> `OpenAiResponsesStreamEncoder` & `OpenAiResponsesResponseRenderer`.
        let upstream_frames = [
            json!({
                "type": "response.created",
                "response": { "id": "resp_e2e_1", "model": "gpt-5.4" }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "ctc_up_1",
                    "type": "custom_tool_call",
                    "status": "in_progress",
                    "call_id": "call_up_1",
                    "name": "exec",
                    "input": ""
                }
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_up_1",
                "delta": "const a = 21;\n"
            }),
            json!({
                "type": "response.custom_tool_call_input.delta",
                "output_index": 0,
                "item_id": "ctc_up_1",
                "delta": "console.log(a * 2);"
            }),
            json!({
                "type": "response.custom_tool_call_input.done",
                "output_index": 0,
                "item_id": "ctc_up_1",
                "input": "const a = 21;\nconsole.log(a * 2);"
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": "ctc_up_1",
                    "type": "custom_tool_call",
                    "status": "completed",
                    "call_id": "call_up_1",
                    "name": "exec",
                    "input": "const a = 21;\nconsole.log(a * 2);"
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_e2e_1",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [{
                        "id": "ctc_up_1",
                        "type": "custom_tool_call",
                        "status": "completed",
                        "call_id": "call_up_1",
                        "name": "exec",
                        "input": "const a = 21;\nconsole.log(a * 2);"
                    }],
                    "usage": { "input_tokens": 10, "output_tokens": 12, "total_tokens": 22 }
                }
            }),
        ];

        let mut dec = ResponsesUpstreamEventDecoder::new();
        let mut flat_events = Vec::new();
        for f in &upstream_frames {
            dec.decode_chunk(None, &f.to_string(), &mut flat_events)
                .unwrap();
        }
        dec.finish(&mut flat_events).unwrap();
        assert!(flat_events.iter().any(|e| matches!(
            e,
            FlatStreamEvent::ToolCallStart {
                call_id,
                name,
                is_custom: true,
                ..
            } if call_id == "call_up_1" && name == "exec"
        )));

        let mut enc = OpenAiResponsesStreamEncoder::new_websocket()
            .with_custom_tools(norm.effective_custom_tool_names());
        let mut col = FlatResultCollector::new();
        let mut client_frames: Vec<Value> = Vec::new();
        for ev in flat_events {
            col.push(ev.clone());
            for raw_line in enc.encode_ws_frames(ev).unwrap() {
                client_frames.push(serde_json::from_str(&raw_line).unwrap());
            }
        }
        assert!(
            !client_frames
                .iter()
                .any(|f| f["type"] == "response.function_call_arguments.delta"
                    || f["type"] == "response.function_call_arguments.done")
        );
        let done_ev = client_frames
            .iter()
            .find(|f| f["type"] == "response.custom_tool_call_input.done")
            .unwrap();
        assert_eq!(done_ev["input"], "const a = 21;\nconsole.log(a * 2);");

        let rendered = OpenAiResponsesResponseRenderer
            .render_with_custom_tools(&col.finish().unwrap(), &norm.effective_custom_tool_names())
            .unwrap();
        let rendered_json: Value = serde_json::from_slice(&rendered.body).unwrap();
        assert_eq!(rendered_json["output"][0]["type"], "custom_tool_call");
        assert_eq!(
            rendered_json["output"][0]["input"],
            "const a = 21;\nconsole.log(a * 2);"
        );
    }

    #[test]
    fn openai_responses_phase_namespace_text_and_single_reasoning_roundtrip() {
        use gateway_proto::wire::anthropic::AnthropicResponseRenderer;
        use gateway_proto::wire::gemini::GeminiResponseRenderer;
        use gateway_proto::wire::openai_responses::{
            OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
            OpenAiResponsesWireParser,
        };
        use gateway_proto::wire::{ClientResponseRenderer, InboundParser};
        use http::HeaderMap;
        use std::collections::BTreeSet;

        let raw_req = serde_json::to_vec(&json!({
            "model": "gpt-5.4",
            "instructions": "Coordinate agents carefully.",
            "text": {
                "verbosity": "low",
                "format": {
                    "type": "json_schema",
                    "name": "risk_verdict",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "properties": { "allow": { "type": "boolean" } },
                        "required": ["allow"],
                        "additionalProperties": false
                    }
                }
            },
            "tools": [
                {
                    "type": "namespace",
                    "name": "collaboration",
                    "description": "Sub-agent orchestration tools.",
                    "tools": [
                        {
                            "type": "function",
                            "name": "spawn_agent",
                            "description": "Spawn a sub-agent",
                            "parameters": {
                                "type": "object",
                                "properties": { "message": { "type": "string" } },
                                "required": ["message"]
                            },
                            "strict": false
                        },
                        {
                            "type": "function",
                            "name": "list_agents",
                            "description": "List active agents",
                            "parameters": { "type": "object", "properties": {} }
                        }
                    ]
                },
                {
                    "type": "namespace",
                    "name": "clock",
                    "tools": [
                        {
                            "type": "function",
                            "name": "sleep",
                            "description": "Sleep N ms",
                            "parameters": {
                                "type": "object",
                                "properties": { "ms": { "type": "integer" } },
                                "required": ["ms"]
                            }
                        }
                    ]
                },
                {
                    "type": "function",
                    "name": "read_file",
                    "description": "Read a file",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string" } }
                    }
                }
            ],
            "tool_choice": {
                "type": "function",
                "name": "spawn_agent",
                "namespace": "collaboration"
            },
            "input": [
                { "type": "message", "role": "user", "content": "Inspect the repo" },
                {
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "content": [{ "type": "output_text", "text": "Spawning helper agent." }]
                },
                {
                    "type": "function_call",
                    "call_id": "call_ns_1",
                    "name": "spawn_agent",
                    "namespace": "collaboration",
                    "arguments": "{\"message\":\"check tests\"}"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call_ns_1",
                    "output": "{\"agent_id\":\"ag_1\"}"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "content": [{ "type": "output_text", "text": "Checking final status." }]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "content": [{ "type": "output_text", "text": "All checks passed." }]
                },
                { "type": "message", "role": "user", "content": "Continue" }
            ]
        }))
        .unwrap();

        let norm = OpenAiResponsesWireParser
            .parse_normalized(&raw_req, &HeaderMap::new())
            .unwrap();
        // Flat qualified tool names remain intact for cross-protocol upstreams (Anthropic/Chat/Gemini).
        assert_eq!(norm.tools[0].name, "collaboration__spawn_agent");
        assert_eq!(norm.tools[1].name, "collaboration__list_agents");
        assert_eq!(norm.tools[2].name, "clock__sleep");
        assert_eq!(norm.tools[3].name, "read_file");
        let ns_map = norm.effective_namespaced_tools();
        assert_eq!(
            ns_map.get("collaboration__spawn_agent"),
            Some(&(
                CompactString::const_new("collaboration"),
                "spawn_agent".to_owned()
            ))
        );
        assert_eq!(
            ns_map.get("clock__sleep"),
            Some(&(CompactString::const_new("clock"), "sleep".to_owned()))
        );

        let builder = CodexOAuthBuilder::default();
        let ctx = SlotContext {
            slot_id: CompactString::const_new("slot-codex-ns"),
            account_id: CompactString::const_new("acct-codex-ns"),
            ..SlotContext::default()
        };
        let outbound = builder
            .fill(&AttemptDraft::from_shared(Arc::new(norm.clone())), &ctx)
            .unwrap();

        // 1. Outbound `text` config preserves both `verbosity` and `format` (`json_schema`).
        let text_cfg = outbound
            .payload
            .text
            .as_ref()
            .expect("text config preserved");
        assert_eq!(text_cfg["verbosity"], "low");
        assert_eq!(text_cfg["format"]["type"], "json_schema");
        assert_eq!(text_cfg["format"]["name"], "risk_verdict");
        assert_eq!(text_cfg["format"]["strict"], true);

        // 2. Outbound `tools` preserves `type: "namespace"` grouping + `description` + unqualified inner names.
        assert_eq!(outbound.payload.tools.len(), 3);
        assert_eq!(outbound.payload.tools[0]["type"], "namespace");
        assert_eq!(outbound.payload.tools[0]["name"], "collaboration");
        assert_eq!(
            outbound.payload.tools[0]["description"],
            "Sub-agent orchestration tools."
        );
        assert_eq!(
            outbound.payload.tools[0]["tools"].as_array().unwrap().len(),
            2
        );
        assert_eq!(outbound.payload.tools[0]["tools"][0]["name"], "spawn_agent");
        assert_eq!(outbound.payload.tools[0]["tools"][1]["name"], "list_agents");
        assert_eq!(outbound.payload.tools[1]["type"], "namespace");
        assert_eq!(outbound.payload.tools[1]["name"], "clock");
        assert!(outbound.payload.tools[1].get("description").is_none());
        assert_eq!(outbound.payload.tools[1]["tools"][0]["name"], "sleep");
        assert_eq!(outbound.payload.tools[2]["type"], "function");
        assert_eq!(outbound.payload.tools[2]["name"], "read_file");

        // 3. Outbound `tool_choice` preserves `namespace` + unqualified `name` (direct and allowed_tools).
        assert_eq!(
            outbound.payload.tool_choice,
            Some(json!({
                "type": "function",
                "name": "spawn_agent",
                "namespace": "collaboration"
            }))
        );
        let mut allowed_req = norm.clone();
        allowed_req.tool_choice = ToolChoice::Allowed {
            submode: CompactString::const_new("auto"),
            tools: vec![
                "collaboration__spawn_agent".to_owned(),
                "read_file".to_owned(),
            ],
        };
        let allowed_out = builder
            .fill(&AttemptDraft::from_shared(Arc::new(allowed_req)), &ctx)
            .unwrap();
        assert_eq!(
            allowed_out.payload.tool_choice,
            Some(json!({
                "type": "allowed_tools",
                "mode": "auto",
                "tools": [
                    { "type": "function", "name": "spawn_agent", "namespace": "collaboration" },
                    { "type": "function", "name": "read_file" }
                ]
            }))
        );

        // 4. Outbound `input` preserves `message.phase`, keeps distinct phases separate, and
        // preserves `function_call.namespace` even when `tools` is omitted on follow-up turns.
        assert_eq!(outbound.payload.input[1]["type"], "message");
        assert_eq!(outbound.payload.input[1]["phase"], "commentary");
        assert_eq!(outbound.payload.input[2]["type"], "function_call");
        assert_eq!(outbound.payload.input[2]["name"], "spawn_agent");
        assert_eq!(outbound.payload.input[2]["namespace"], "collaboration");
        assert_eq!(outbound.payload.input[4]["type"], "message");
        assert_eq!(outbound.payload.input[4]["phase"], "commentary");
        assert_eq!(outbound.payload.input[5]["type"], "message");
        assert_eq!(outbound.payload.input[5]["phase"], "final_answer");

        let mut toolless_req = norm.clone();
        toolless_req.tools.clear();
        toolless_req.tool_choice = ToolChoice::Auto;
        let toolless_out = builder
            .fill(&AttemptDraft::from_shared(Arc::new(toolless_req)), &ctx)
            .unwrap();
        assert_eq!(toolless_out.payload.input[2]["name"], "spawn_agent");
        assert_eq!(toolless_out.payload.input[2]["namespace"], "collaboration");

        // 5. Upstream Responses SSE -> decoder -> downstream SSE/WS/JSON + cross-protocol renderers.
        let real_rs_id = "rs_0a1b2c3d4e5f67890123456789abcdef0123456789abcdef01";
        let upstream_frames = [
            json!({
                "type": "response.created",
                "response": { "id": "resp_fidelity_1", "model": "gpt-5.4" }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": { "id": real_rs_id, "type": "reasoning", "summary": [] }
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "output_index": 0,
                "item_id": real_rs_id,
                "summary_index": 0,
                "delta": "Step 1. "
            }),
            json!({
                "type": "response.reasoning_summary_text.delta",
                "output_index": 0,
                "item_id": real_rs_id,
                "summary_index": 0,
                "delta": "Step 2."
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {
                    "id": real_rs_id,
                    "type": "reasoning",
                    "summary": [{ "type": "summary_text", "text": "Step 1. Step 2." }],
                    "encrypted_content": "gAAAAABenc_real_blob"
                }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 1,
                "item": {
                    "id": "msg_up_1",
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "status": "in_progress",
                    "content": []
                }
            }),
            json!({
                "type": "response.output_text.delta",
                "output_index": 1,
                "item_id": "msg_up_1",
                "content_index": 0,
                "delta": "Calling sub-agent."
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 1,
                "item": {
                    "id": "msg_up_1",
                    "type": "message",
                    "role": "assistant",
                    "phase": "commentary",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": "Calling sub-agent." }]
                }
            }),
            json!({
                "type": "response.output_item.added",
                "output_index": 2,
                "item": {
                    "id": "fc_up_1",
                    "type": "function_call",
                    "call_id": "call_spawn_1",
                    "name": "spawn_agent",
                    "namespace": "collaboration",
                    "arguments": "",
                    "status": "in_progress"
                }
            }),
            json!({
                "type": "response.function_call_arguments.delta",
                "output_index": 2,
                "item_id": "fc_up_1",
                "delta": "{\"message\":\"run\"}"
            }),
            // Intentionally omit `namespace` on `.done` to verify it does not clobber qualified slot name.
            json!({
                "type": "response.function_call_arguments.done",
                "output_index": 2,
                "item_id": "fc_up_1",
                "name": "spawn_agent",
                "arguments": "{\"message\":\"run\"}"
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 2,
                "item": {
                    "id": "fc_up_1",
                    "type": "function_call",
                    "call_id": "call_spawn_1",
                    "name": "spawn_agent",
                    "namespace": "collaboration",
                    "arguments": "{\"message\":\"run\"}",
                    "status": "completed"
                }
            }),
            // Phase delivered only on `output_item.done` (not `output_item.added`).
            json!({
                "type": "response.output_item.added",
                "output_index": 3,
                "item": {
                    "id": "msg_up_2",
                    "type": "message",
                    "role": "assistant",
                    "status": "in_progress",
                    "content": []
                }
            }),
            json!({
                "type": "response.output_text.delta",
                "output_index": 3,
                "item_id": "msg_up_2",
                "content_index": 0,
                "delta": "Done."
            }),
            json!({
                "type": "response.output_item.done",
                "output_index": 3,
                "item": {
                    "id": "msg_up_2",
                    "type": "message",
                    "role": "assistant",
                    "phase": "final_answer",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": "Done." }]
                }
            }),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_fidelity_1",
                    "model": "gpt-5.4",
                    "status": "completed",
                    "output": [],
                    "usage": { "input_tokens": 20, "output_tokens": 15, "total_tokens": 35 }
                }
            }),
        ];

        let mut dec = ResponsesUpstreamEventDecoder::new();
        let mut flat_events = Vec::new();
        for f in &upstream_frames {
            dec.decode_chunk(None, &f.to_string(), &mut flat_events)
                .unwrap();
        }
        dec.finish(&mut flat_events).unwrap();

        let mut ws_enc =
            OpenAiResponsesStreamEncoder::new_websocket().with_namespaced_tools(ns_map.clone());
        let mut col = FlatResultCollector::new();
        let mut frames: Vec<Value> = Vec::new();
        for ev in flat_events {
            col.push(ev.clone());
            for line in ws_enc.encode_ws_frames(ev).unwrap() {
                frames.push(serde_json::from_str(&line).unwrap());
            }
        }

        // Single merged reasoning item with real upstream `rs_*` ID on added + done + completed!
        let reasoning_added: Vec<&Value> = frames
            .iter()
            .filter(|f| {
                f["type"] == "response.output_item.added" && f["item"]["type"] == "reasoning"
            })
            .collect();
        assert_eq!(reasoning_added.len(), 1);
        assert_eq!(reasoning_added[0]["item"]["id"], real_rs_id);

        let reasoning_done: Vec<&Value> = frames
            .iter()
            .filter(|f| {
                f["type"] == "response.output_item.done" && f["item"]["type"] == "reasoning"
            })
            .collect();
        assert_eq!(reasoning_done.len(), 1);
        assert_eq!(reasoning_done[0]["item"]["id"], real_rs_id);
        assert_eq!(
            reasoning_done[0]["item"]["encrypted_content"],
            "gAAAAABenc_real_blob"
        );
        assert_eq!(
            reasoning_done[0]["item"]["summary"][0]["text"],
            "Step 1. Step 2."
        );

        let completed = frames
            .iter()
            .find(|f| f["type"] == "response.completed")
            .unwrap();
        let out_items = completed["response"]["output"].as_array().unwrap();
        assert_eq!(out_items.len(), 4);
        assert_eq!(out_items[0]["type"], "reasoning");
        assert_eq!(out_items[0]["id"], real_rs_id);
        assert_eq!(out_items[0]["encrypted_content"], "gAAAAABenc_real_blob");
        assert_eq!(out_items[1]["type"], "message");
        assert_eq!(out_items[1]["phase"], "commentary");
        assert_eq!(out_items[2]["type"], "function_call");
        assert_eq!(out_items[2]["name"], "spawn_agent");
        assert_eq!(out_items[2]["namespace"], "collaboration");
        assert_eq!(out_items[3]["type"], "message");
        assert_eq!(out_items[3]["phase"], "final_answer");

        // Commentary phase also present on `output_item.added`.
        let msg_added: Vec<&Value> = frames
            .iter()
            .filter(|f| f["type"] == "response.output_item.added" && f["item"]["type"] == "message")
            .collect();
        assert_eq!(msg_added[0]["item"]["phase"], "commentary");

        // Function call namespace also present on `output_item.added`.
        let fc_added = frames
            .iter()
            .find(|f| {
                f["type"] == "response.output_item.added" && f["item"]["type"] == "function_call"
            })
            .unwrap();
        assert_eq!(fc_added["item"]["name"], "spawn_agent");
        assert_eq!(fc_added["item"]["namespace"], "collaboration");

        // Non-streaming Responses renderer preserves all 4 items identically.
        let collected = col.finish().unwrap();
        let rendered = OpenAiResponsesResponseRenderer
            .render_with_responses_context(&collected, &BTreeSet::new(), &ns_map)
            .unwrap();
        let body: Value = serde_json::from_slice(&rendered.body).unwrap();
        let r_out = body["output"].as_array().unwrap();
        assert_eq!(r_out.len(), 4);
        assert_eq!(r_out[0]["type"], "reasoning");
        assert_eq!(r_out[0]["id"], real_rs_id);
        assert_eq!(r_out[0]["encrypted_content"], "gAAAAABenc_real_blob");
        assert_eq!(r_out[0]["summary"][0]["text"], "Step 1. Step 2.");
        assert_eq!(r_out[1]["type"], "message");
        assert_eq!(r_out[1]["phase"], "commentary");
        assert_eq!(r_out[2]["type"], "function_call");
        assert_eq!(r_out[2]["name"], "spawn_agent");
        assert_eq!(r_out[2]["namespace"], "collaboration");
        assert_eq!(r_out[3]["type"], "message");
        assert_eq!(r_out[3]["phase"], "final_answer");

        // Cross-protocol Anthropic & Gemini non-streaming renderers still keep visible thinking
        // summary text when `FlatBlock::Thinking` merges `text` + `ResponsesEncryptedContent`.
        let anth_rendered = AnthropicResponseRenderer.render(&collected).unwrap();
        let anth_body: Value = serde_json::from_slice(&anth_rendered.body).unwrap();
        assert_eq!(anth_body["content"][0]["type"], "thinking");
        assert_eq!(anth_body["content"][0]["thinking"], "Step 1. Step 2.");

        let gem_rendered = GeminiResponseRenderer.render(&collected).unwrap();
        let gem_body: Value = serde_json::from_slice(&gem_rendered.body).unwrap();
        assert_eq!(
            gem_body["candidates"][0]["content"]["parts"][0]["thought"],
            true
        );
        assert_eq!(
            gem_body["candidates"][0]["content"]["parts"][0]["text"],
            "Step 1. Step 2."
        );

        // Cross-protocol upstream (e.g. Claude/Gemini returning flat `collaboration__spawn_agent`
        // without `namespace`) still restores `name` + `namespace` on Responses downstream!
        let mut cross_enc =
            OpenAiResponsesStreamEncoder::new_websocket().with_namespaced_tools(ns_map);
        let mut cross_frames: Vec<Value> = Vec::new();
        for ev in [
            FlatStreamEvent::MessageStart {
                message_id: "resp_cross_ns".to_owned(),
                model: "claude-sonnet-4-6".to_owned(),
                role: FlatRole::Assistant,
            },
            FlatStreamEvent::ToolCallStart {
                index: 0,
                call_id: "call_cross_ns".to_owned(),
                name: "collaboration__spawn_agent".to_owned(),
                signature: None,
                is_custom: false,
                namespace: None,
            },
            FlatStreamEvent::ToolCallArgsDelta {
                index: 0,
                call_id: None,
                partial_json: "{\"message\":\"hi\"}".to_owned(),
            },
            FlatStreamEvent::ToolCallEnd {
                index: 0,
                call_id: None,
            },
            FlatStreamEvent::Stop {
                reason: FlatStopReason::ToolUse,
                stop_sequence: None,
                safeguard_results: None,
            },
        ] {
            for line in cross_enc.encode_ws_frames(ev).unwrap() {
                cross_frames.push(serde_json::from_str(&line).unwrap());
            }
        }
        let cross_completed = cross_frames
            .iter()
            .find(|f| f["type"] == "response.completed")
            .unwrap();
        assert_eq!(
            cross_completed["response"]["output"][0]["name"],
            "spawn_agent"
        );
        assert_eq!(
            cross_completed["response"]["output"][0]["namespace"],
            "collaboration"
        );
    }

    #[test]
    fn unsatisfiable_schema_mark_and_lookup_use_matching_normalized_per_tool_hash() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.facts.inbound_proto = gateway_ir::WireProtocol::OpenAiResponses;
        req.items.push(FlatItem::user_text(0, "call tools"));
        let mut bad_tool = FlatToolDef::function(
            "bad_tool",
            Some("broken schema".to_owned()),
            json!({
                "allOf": [{
                    "type": "object",
                    "properties": { "q": { "type": "string" } },
                    "required": ["q"]
                }]
            }),
        );
        bad_tool.strict = Some(true);
        let mut good_tool = FlatToolDef::function(
            "good_tool",
            Some("valid schema".to_owned()),
            json!({
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }),
        );
        good_tool.strict = Some(true);
        req.tools.push(bad_tool);
        req.tools.push(good_tool);

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let cache = Arc::new(UnfitFeatureCache::default());
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-slot-9");

        // Targeted error mentioning `bad_tool` must downgrade ONLY `bad_tool` to `strict: false`.
        let marked = mark_unsatisfiable_tools_for_draft(
            &cache,
            "codex-slot-9",
            &draft,
            "Invalid schema for function 'bad_tool': Unsatisfiable schema",
        );
        assert_eq!(marked, 1);

        let builder = CodexOAuthBuilder::new().with_unfit_cache(Arc::clone(&cache));
        let outbound = builder.fill(&draft, &ctx).unwrap();
        assert_eq!(outbound.payload.tools.len(), 2);
        // P0-10: normalized parameters (no root `allOf`) must be emitted!
        assert!(
            outbound.payload.tools[0]["parameters"]
                .get("allOf")
                .is_none()
        );
        assert_eq!(outbound.payload.tools[0]["parameters"]["type"], "object");
        assert_eq!(
            outbound.payload.tools[0]["parameters"]["properties"]["q"]["type"],
            "string"
        );
        // P0-9: `bad_tool` downgraded to `strict: false`, `good_tool` remains `strict: true`.
        assert_eq!(outbound.payload.tools[0]["strict"], json!(false));
        assert_eq!(outbound.payload.tools[1]["strict"], json!(true));

        // Generic error without tool name marks all strict tools.
        let marked_all = mark_unsatisfiable_tools_for_draft(
            &cache,
            "codex-slot-9",
            &draft,
            "Unsatisfiable schema in request",
        );
        assert!(marked_all >= 2);
        let outbound_all = builder.fill(&draft, &ctx).unwrap();
        assert_eq!(outbound_all.payload.tools[1]["strict"], json!(false));
    }

    #[test]
    fn purified_session_clears_replay_from_options_and_extra() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.items.push(FlatItem::user_text(0, "hello"));
        req.passthrough.previous_response_id = Some("resp_old".into());
        req.passthrough
            .extra_fields
            .insert("ws_replay".into(), json!({"turn":1}));
        let draft = AttemptDraft::from_shared(Arc::new(req));
        for replay in [None, Some(json!({"turn":2}))] {
            let builder =
                CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
                    options: CodexKernelOptions {
                        ws_replay: replay.clone(),
                        ..Default::default()
                    },
                    ..Default::default()
                });
            let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "slot");
            for purified in [false, true] {
                ctx.session_purified = purified;
                let payload = builder.fill(&draft, &ctx).unwrap().payload;
                let env = builder.build_kernel_envelope(&draft, &ctx, payload);
                assert_eq!(env.session.previous_response_id.is_none(), purified);
                let actual = env.options.and_then(|opts| opts.ws_replay);
                assert_eq!(
                    actual,
                    (!purified).then(|| replay.clone().unwrap_or(json!({"turn":1})))
                );
            }
        }
    }

    #[test]
    fn codex_kernel_options_runtime_policy_fields_and_empty_omission() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.items.push(FlatItem::user_text(0, "hello"));
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-opt");

        // Empty options must serialize as `None` (omitted from envelope JSON).
        let empty_builder = CodexOAuthBuilder::new();
        let empty_payload = empty_builder.fill(&draft, &ctx).unwrap().payload;
        let empty_env = empty_builder.build_kernel_envelope(&draft, &ctx, empty_payload);
        assert!(empty_env.options.is_none());
        let empty_json = serde_json::to_value(&empty_env).unwrap();
        assert!(empty_json.get("options").is_none());

        // Populated runtime policy options serialize accurately.
        let policy_builder =
            CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
                options: CodexKernelOptions {
                    upstream_transport: Some("http".to_owned()),
                    user_agent: Some("codex_cli_rs/0.180.0".to_owned()),
                    client_features: Some(true),
                    analytics: Some(false),
                    ws_replay: Some(json!({"turn": 1})),
                    ..Default::default()
                },
                ..Default::default()
            });
        let payload = policy_builder.fill(&draft, &ctx).unwrap().payload;
        let env = policy_builder.build_kernel_envelope(&draft, &ctx, payload);
        let env_json = serde_json::to_value(&env).unwrap();
        assert_eq!(env_json["options"]["upstream_transport"], "http");
        assert_eq!(env_json["options"]["user_agent"], "codex_cli_rs/0.180.0");
        assert_eq!(env_json["options"]["client_features"], true);
        assert_eq!(env_json["options"]["analytics"], false);
        assert_eq!(env_json["options"]["ws_replay"], json!({"turn": 1}));
    }

    #[test]
    fn codex_responses_enum_format_uses_prompt_directive_and_omits_invalid_text_format() {
        let mut req = NormalizedFlatRequest::default();
        req.facts.requested_model = "gpt-5.4".to_owned();
        req.params.response_format = Some(json!({ "type": "enum", "values": ["YES", "NO"] }));
        req.items.push(FlatItem::user_text(0, "Choose one"));
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-enum");

        let outbound = CodexOAuthBuilder::new().fill(&draft, &ctx).unwrap();
        assert!(
            outbound.payload.text.is_none(),
            "must not emit invalid text.format type=enum"
        );
        let inst = outbound.payload.instructions.as_deref().unwrap_or("");
        assert!(
            inst.contains("YES\nNO"),
            "instructions must carry enum directive: {inst}"
        );
    }

    #[test]
    fn responses_instructions_kept_preserves_leading_developer_without_folding() {
        use gateway_proto::wire::InboundParser;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let body = json!({
            "model": "gpt-5.4",
            "instructions": "Stable top-level prompt.",
            "input": [
                { "type": "message", "role": "developer", "content": "Dynamic workspace context." },
                { "type": "message", "role": "user", "content": "hello" }
            ]
        });
        let req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&body).unwrap(), &HeaderMap::new())
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        assert!(should_keep_responses_instructions(&draft));

        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-vm-inst");
        let outbound = CodexOAuthBuilder::new()
            .with_instructions_kept(should_keep_responses_instructions(&draft))
            .fill(&draft, &ctx)
            .unwrap();
        assert_eq!(
            outbound.payload.instructions.as_deref(),
            Some("Stable top-level prompt.")
        );
        assert_eq!(outbound.payload.input[0]["role"], "developer");
        assert_eq!(
            outbound.payload.input[0]["content"][0]["text"],
            "Dynamic workspace context."
        );
        assert_eq!(outbound.payload.input[1]["role"], "user");

        // When only top-level `instructions` is present (no leading developer), keep it in `instructions`.
        let solo_body = json!({
            "model": "gpt-5.4",
            "instructions": "Only top-level.",
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        });
        let solo_req = OpenAiResponsesWireParser
            .parse(&serde_json::to_vec(&solo_body).unwrap(), &HeaderMap::new())
            .unwrap();
        let solo_draft = AttemptDraft::from_shared(Arc::new(solo_req));
        assert!(!should_keep_responses_instructions(&solo_draft));
        let solo_out = CodexOAuthBuilder::new()
            .with_instructions_kept(should_keep_responses_instructions(&solo_draft))
            .fill(&solo_draft, &ctx)
            .unwrap();
        assert_eq!(
            solo_out.payload.instructions.as_deref(),
            Some("Only top-level.")
        );
        assert_eq!(solo_out.payload.input[0]["role"], "user");

        // Consecutive leading `developer` messages without top-level `instructions` must remain
        // separate items in wire order (matching Codex CLI 0.178.0 input shape).
        let multi_dev_body = json!({
            "model": "gpt-5.4",
            "input": [
                { "type": "message", "role": "developer", "content": "A" },
                { "type": "message", "role": "developer", "content": "B" },
                { "type": "message", "role": "user", "content": "C" }
            ]
        });
        let multi_dev_req = OpenAiResponsesWireParser
            .parse(
                &serde_json::to_vec(&multi_dev_body).unwrap(),
                &HeaderMap::new(),
            )
            .unwrap();
        let multi_dev_draft = AttemptDraft::from_shared(Arc::new(multi_dev_req));
        assert!(should_keep_responses_instructions(&multi_dev_draft));
        let multi_dev_out = CodexOAuthBuilder::new()
            .with_instructions_kept(should_keep_responses_instructions(&multi_dev_draft))
            .fill(&multi_dev_draft, &ctx)
            .unwrap();
        assert!(multi_dev_out.payload.instructions.is_none());
        assert_eq!(multi_dev_out.payload.input.len(), 3);
        assert_eq!(multi_dev_out.payload.input[0]["role"], "developer");
        assert_eq!(multi_dev_out.payload.input[0]["content"][0]["text"], "A");
        assert_eq!(multi_dev_out.payload.input[1]["role"], "developer");
        assert_eq!(multi_dev_out.payload.input[1]["content"][0]["text"], "B");
        assert_eq!(multi_dev_out.payload.input[2]["role"], "user");
        assert_eq!(multi_dev_out.payload.input[2]["content"][0]["text"], "C");
    }

    #[test]
    fn codex_native_compat_telemetry_headers_and_image_generation_call_stream() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "gpt-5.4",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "draw a cat"));
        req.passthrough
            .extra_fields
            .insert("service_tier".to_owned(), json!("auto"));
        req.after_parse();

        let mut inbound_headers = http::HeaderMap::new();
        inbound_headers.insert(
            "x-codex-installation-id",
            "caller-spoofed-id".parse().unwrap(),
        );
        inbound_headers.insert("chatgpt-account-id", "caller-spoofed-acct".parse().unwrap());
        inbound_headers.insert("openai-beta", "caller-spoofed-beta".parse().unwrap());
        inbound_headers.insert("authorization", "Bearer caller-secret".parse().unwrap());
        inbound_headers.insert("x-codex-beta-features", "keep-me".parse().unwrap());
        inbound_headers.insert(
            "x-codex-turn-metadata",
            r#"{"turn_id":"t1","installation_id":"caller-spoofed-id"}"#
                .parse()
                .unwrap(),
        );

        let install_id = ensure_uuid_v4_installation_id(None, "slot-telemetry-1");
        assert!(looks_like_uuid(&install_id));

        let draft = AttemptDraft::from_shared(Arc::new(req));
        let slot_ctx = SlotContext::new(TargetChannel::CodexOAuth, "slot-telemetry-1");
        let builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: inbound_headers.clone(),
            session_id: Some("sess-telemetry-1".to_owned()),
            request_id: Some("req-telemetry-1".to_owned()),
            options: CodexKernelOptions {
                installation_id: Some(install_id.clone()),
                client_environment: Some(default_codex_client_environment()),
                telemetry_runtime: Some(default_codex_telemetry_runtime()),
                user_agent: Some(DEFAULT_CODEX_USER_AGENT.to_owned()),
                upstream_transport: Some("websocket".to_owned()),
                client_features: Some(true),
                analytics: Some(true),
                ws_replay: Some(json!({"previous_response_id": "resp_prev_1"})),
            },
            ..CodexKernelEnvelopeConfig::default()
        });
        let out = builder.fill(&draft, &slot_ctx).unwrap();
        // Translated Chat -> Codex omits service_tier="auto".
        assert!(out.payload.service_tier.is_none());
        let env: CodexKernelEnvelope =
            serde_json::from_value(out.transport_envelope.expect("codex envelope")).unwrap();
        assert_eq!(env.request_id.as_deref(), Some("req-telemetry-1"));
        assert_eq!(
            env.options
                .as_ref()
                .and_then(|o| o.installation_id.as_deref()),
            Some(install_id.as_str())
        );
        assert_eq!(
            env.options
                .as_ref()
                .and_then(|o| o.client_environment.as_ref())
                .and_then(|v| v.get("machine"))
                .and_then(Value::as_str),
            Some("x86_64")
        );
        // Managed downstream headers stripped, x-codex-turn-metadata installation_id rewritten.
        assert!(!env.headers.contains_key("x-codex-installation-id"));
        assert!(!env.headers.contains_key("chatgpt-account-id"));
        assert!(!env.headers.contains_key("cookie"));
        assert!(!env.headers.contains_key("authorization"));
        assert_eq!(
            env.headers.get("x-codex-beta-features").map(String::as_str),
            Some("keep-me")
        );
        assert!(
            env.headers
                .get("x-codex-turn-metadata")
                .is_some_and(|v| v.contains(&install_id) && !v.contains("caller-spoofed-id"))
        );

        let ws_hdrs = assemble_codex_outbound_headers(&env, Some("tok-1"), Some("acct-1"), true);
        assert!(
            ws_hdrs
                .iter()
                .any(|(k, v)| k == "openai-beta" && v == WEBSOCKET_BETA)
        );
        assert!(
            ws_hdrs
                .iter()
                .any(|(k, v)| k == "user-agent" && v == DEFAULT_CODEX_USER_AGENT)
        );
        assert!(
            ws_hdrs
                .iter()
                .any(|(k, v)| k == "x-codex-installation-id" && v == &install_id)
        );
        assert!(!ws_hdrs.iter().any(|(_, v)| v == "caller-spoofed-id"));

        // Compatibility normalizer strips unreferenced item_ id and reasoning.status/content.
        let mut items = vec![
            json!({"type": "message", "id": "item_unreferenced", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]}),
            json!({"type": "reasoning", "status": "completed", "encrypted_content": "enc", "content": [{"type": "reasoning_text", "text": "redundant"}]}),
        ];
        normalize_codex_input_items_compat(&mut items);
        assert!(items[0].get("id").is_none());
        assert!(items[1].get("status").is_none());
        assert!(items[1].get("content").is_none());

        // Decoder handles image_generation_call events and image input/output tokens.
        let mut dec = ResponsesUpstreamEventDecoder::default();
        let mut events = Vec::new();
        dec.decode_chunk(
            Some("response.image_generation_call.partial_image"),
            r#"{"type":"response.image_generation_call.partial_image","item_id":"ig_1","partial_image_b64":"AAAA","output_format":"png"}"#,
            &mut events,
        ).unwrap();
        dec.decode_chunk(
            Some("response.image_generation_call.completed"),
            r#"{"type":"response.image_generation_call.completed","item_id":"ig_1","result":"iVBORw0KGgo=","output_format":"png"}"#,
            &mut events,
        )
        .unwrap();
        dec.decode_chunk(
            Some("response.completed"),
            r#"{"type":"response.completed","response":{"id":"resp_img_1","model":"gpt-5.4","usage":{"input_tokens":100,"output_tokens":60,"input_tokens_details":{"image_tokens":40},"output_tokens_details":{"image_tokens":55}}}}"#,
            &mut events,
        )
        .unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, FlatStreamEvent::MediaOutput { .. }))
        );
        let usage_ev = events
            .iter()
            .find_map(|e| match e {
                FlatStreamEvent::Usage(u) => Some(u),
                _ => None,
            })
            .expect("usage event");
        assert_eq!(usage_ev.image_input_tokens, Some(40));
        assert_eq!(usage_ev.image_output_tokens, Some(55));
    }

    #[test]
    fn responses_lite_astra_native_passthrough_preserves_wire_layout_and_header_consistency() {
        use gateway_proto::wire::InboundParser as _;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        assert_eq!(DEFAULT_CODEX_VERSION, "0.177.4");
        assert!(DEFAULT_CODEX_USER_AGENT.contains("0.177.4"));

        let down_uuid = "11111111-2222-4333-8444-555555555555";
        let slot_uuid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
        let raw_body = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-1"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-2"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-3"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "dev-4"}]},
                {
                    "type": "additional_tools",
                    "tools": [
                        {"type": "function", "name": "exec_command", "parameters": {"type": "object"}},
                        {"type": "web_search_preview_2025_03_11"}
                    ]
                },
                {"type": "configuration_update", "reasoning": {"effort": "high", "summary": "auto"}},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user-1"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "user-2"}]}
            ],
            "tools": [],
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "store": false,
            "stream": true,
            "prompt_cache_key": "sess-astra-1",
            "client_metadata": {
                "x-codex-installation-id": down_uuid,
                "installationId": down_uuid,
                "x-codex-turn-metadata": format!(r#"{{"installation_id":"{down_uuid}","cwd":"/工作区/项目"}}"#),
                "x-openai-subagent": "review",
                "chatgpt-account-id": "caller-acct-leak"
            }
        });

        let mut inbound_headers = HeaderMap::new();
        inbound_headers.insert(
            "x-openai-internal-codex-responses-lite",
            "true".parse().unwrap(),
        );
        inbound_headers.insert("x-codex-exclude", "".parse().unwrap());
        inbound_headers.insert("x-codex-turn-id", "turn-99".parse().unwrap());
        inbound_headers.insert(
            "x-responsesapi-include-timing-metrics",
            "true".parse().unwrap(),
        );
        inbound_headers.insert("traceparent", "00-abc-def-01".parse().unwrap());
        inbound_headers.insert(
            "x-codex-turn-metadata",
            r#"{"turn_id":"turn-99","installation_id":"11111111-2222-4333-8444-555555555555","cwd":"/工作区"}"#
                .parse()
                .unwrap(),
        );

        let raw_bytes = serde_json::to_vec(&raw_body).unwrap();
        let req = OpenAiResponsesWireParser
            .parse_normalized(&raw_bytes, &inbound_headers)
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "codex-slot-astra");

        let builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: inbound_headers.clone(),
            session_id: Some("sess-astra-1".to_owned()),
            request_id: Some("req-astra-1".to_owned()),
            options: CodexKernelOptions {
                installation_id: Some(slot_uuid.to_owned()),
                client_features: Some(true),
                ..CodexKernelOptions::default()
            },
            raw_inbound_body: Some(raw_body.clone()),
            ..CodexKernelEnvelopeConfig::default()
        });

        let out = builder.fill(&draft, &ctx).unwrap();
        assert!(out.payload.is_raw_passthrough());
        assert!(out.payload.has_any_tools());
        assert_eq!(
            out.payload
                .effective_reasoning()
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str),
            Some("high")
        );

        let env_json = out.transport_envelope.expect("codex envelope");
        let body = &env_json["body"];
        // Native passthrough preserves 4 separate developer messages, additional_tools,
        // configuration_update, 2 unmerged user messages, top-level tools: [], and tool_choice: "auto".
        assert!(body.get("instructions").is_none());
        assert_eq!(body["tools"], json!([]));
        assert_eq!(body["tool_choice"], json!("auto"));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 8);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[3]["role"], "developer");
        assert_eq!(input[4]["type"], "additional_tools");
        assert_eq!(input[4]["tools"][1]["type"], "web_search");
        assert_eq!(input[5]["type"], "configuration_update");
        assert_eq!(input[6]["role"], "user");
        assert_eq!(input[7]["role"], "user");

        // client_metadata preserved, cross-account key scrubbed, installation IDs rewritten.
        let cm = body["client_metadata"].as_object().unwrap();
        assert!(!cm.contains_key("chatgpt-account-id"));
        assert_eq!(cm["x-codex-installation-id"], slot_uuid);
        assert_eq!(cm["installationId"], slot_uuid);
        assert_eq!(cm["x-openai-subagent"], "review");
        let nested_tm = cm["x-codex-turn-metadata"].as_str().unwrap();
        assert!(
            nested_tm.is_ascii(),
            "nested turn_metadata must be ASCII JSON"
        );
        assert!(nested_tm.contains(slot_uuid));
        assert!(!nested_tm.contains(down_uuid));

        // Headers: Responses Lite preserved, empty x-codex-exclude opt-out preserved,
        // x-codex-turn-metadata ASCII-escaped, subagent promoted, options.client_environment not stomped.
        let hdrs = env_json["headers"].as_object().unwrap();
        assert_eq!(hdrs["x-openai-internal-codex-responses-lite"], "true");
        assert_eq!(hdrs["x-codex-exclude"], "");
        assert_eq!(hdrs["x-codex-turn-id"], "turn-99");
        assert_eq!(hdrs["x-responsesapi-include-timing-metrics"], "true");
        assert_eq!(hdrs["x-openai-subagent"], "review");
        assert_eq!(hdrs["traceparent"], "00-abc-def-01");
        let hdr_tm = hdrs["x-codex-turn-metadata"].as_str().unwrap();
        assert!(hdr_tm.is_ascii(), "header turn_metadata must be ASCII JSON");
        assert!(hdr_tm.contains(slot_uuid));
        assert!(!hdr_tm.contains(down_uuid));
        assert!(env_json["options"].get("client_environment").is_none());
        assert!(env_json["options"].get("telemetry_runtime").is_none());
        assert!(env_json["options"].get("user_agent").is_none());

        // Outbound header assembly respects explicit empty x-codex-exclude opt-out.
        let env: CodexKernelEnvelope = serde_json::from_value(env_json).unwrap();
        let assembled = assemble_codex_outbound_headers(&env, Some("tok"), Some("acct"), false);
        assert!(!assembled.iter().any(|(k, _)| k == "x-codex-exclude"));
        assert!(
            assembled
                .iter()
                .any(|(k, v)| k == "x-codex-exclude-stream-fields"
                    && v == DEFAULT_CODEX_EXCLUDE_STREAM_FIELDS)
        );
        assert!(
            assembled
                .iter()
                .any(|(k, v)| k == "version" && v == "0.177.4")
        );

        // On slot_switched, traceparent/x-codex-turn-id are stripped and x-codex-guardian omits routing hint.
        let mut sw_ctx = ctx.clone();
        sw_ctx.slot_switched = true;
        let mut guardian_headers = inbound_headers.clone();
        guardian_headers.insert("x-codex-guardian", "classifier".parse().unwrap());
        let sw_builder = CodexOAuthBuilder::new().with_envelope_config(CodexKernelEnvelopeConfig {
            inbound_headers: guardian_headers,
            session_id: Some("sess-astra-2".to_owned()),
            options: CodexKernelOptions {
                installation_id: Some(slot_uuid.to_owned()),
                client_features: Some(true),
                ..CodexKernelOptions::default()
            },
            raw_inbound_body: Some(raw_body),
            ..CodexKernelEnvelopeConfig::default()
        });
        let sw_out = sw_builder.fill(&draft, &sw_ctx).unwrap();
        let sw_env = sw_out.transport_envelope.unwrap();
        let sw_hdrs = sw_env["headers"].as_object().unwrap();
        assert!(!sw_hdrs.contains_key("traceparent"));
        assert!(!sw_hdrs.contains_key("x-codex-turn-id"));
        assert_eq!(sw_hdrs["x-codex-guardian"], "classifier");
        assert!(!sw_hdrs.contains_key("x-codex-routing-hint"));
    }

    #[test]
    fn ir_rebuilt_body_strips_contradictory_responses_lite_header_and_preserves_tool_choice_auto() {
        use gateway_proto::wire::InboundParser as _;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let raw = serde_json::to_vec(&json!({
            "model": "gpt-6.3-astra",
            "instructions": "top-level system",
            "input": [
                {"type": "additional_tools", "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hello"}]}
            ],
            "tools": [],
            "tool_choice": "auto",
            "client_metadata": {"origin_tag": "keep-me"}
        }))
        .unwrap();
        let mut inbound_headers = HeaderMap::new();
        inbound_headers.insert(
            "x-openai-internal-codex-responses-lite",
            "true".parse().unwrap(),
        );
        let req = OpenAiResponsesWireParser
            .parse_normalized(&raw, &inbound_headers)
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-ir");

        // No raw_inbound_body -> IR rebuild hoists tools and sets top-level instructions, so
        // `x-openai-internal-codex-responses-lite` MUST be stripped to avoid header-body mismatch,
        // while explicit `tool_choice: "auto"` and `client_metadata` are preserved!
        let out = CodexOAuthBuilder::new()
            .with_envelope_config(CodexKernelEnvelopeConfig {
                inbound_headers,
                ..CodexKernelEnvelopeConfig::default()
            })
            .fill(&draft, &ctx)
            .unwrap();
        assert!(!out.payload.is_raw_passthrough());
        assert!(out.payload.instructions.is_some());
        assert!(!out.payload.tools.is_empty());
        assert_eq!(out.payload.tool_choice, Some(json!("auto")));
        assert_eq!(
            out.payload.client_metadata,
            Some(json!({"origin_tag": "keep-me"}))
        );
        assert!(
            out.headers
                .get("x-openai-internal-codex-responses-lite")
                .is_none(),
            "IR-rebuilt payload with instructions/tools must strip responses-lite header"
        );
    }

    #[test]
    fn native_passthrough_compensates_web_search_history_in_lite_and_standard_modes() {
        use gateway_proto::wire::InboundParser as _;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let lite_raw = json!({
            "model": "gpt-6.3-astra",
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "search"}]},
                {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "rust"}},
                {"type": "compaction_trigger"}
            ],
            "tools": []
        });
        let mut lite_hdrs = HeaderMap::new();
        lite_hdrs.insert(
            "x-openai-internal-codex-responses-lite",
            "true".parse().unwrap(),
        );
        let req = OpenAiResponsesWireParser
            .parse_normalized(&serde_json::to_vec(&lite_raw).unwrap(), &lite_hdrs)
            .unwrap();
        let out = CodexOAuthBuilder::new()
            .with_envelope_config(CodexKernelEnvelopeConfig {
                inbound_headers: lite_hdrs,
                raw_inbound_body: Some(lite_raw),
                ..CodexKernelEnvelopeConfig::default()
            })
            .fill(
                &AttemptDraft::from_shared(Arc::new(req)),
                &SlotContext::new(TargetChannel::CodexOAuth, "vm-search"),
            )
            .unwrap();
        let body = out.transport_envelope.unwrap()["body"].clone();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[2]["type"], "additional_tools");
        assert_eq!(input[2]["tools"][0]["type"], "web_search");
        assert_eq!(input[3]["type"], "compaction_trigger");
        assert_eq!(body["tools"], json!([]));
    }

    #[test]
    fn native_passthrough_strips_reserved_internal_and_spoof_keys_from_raw_body() {
        use gateway_proto::wire::InboundParser as _;
        use gateway_proto::wire::openai_responses::OpenAiResponsesWireParser;

        let raw = json!({
            "model": "gpt-6.3-astra",
            "instructions": "Keep me",
            "tools": [{"type": "function", "name": "ping", "parameters": {"type": "object"}}],
            "responses_has_instructions": false,
            "responses_input_was_string": true,
            "ws_response_create": true,
            "instructions_kept": true,
            "ws_replay": {"turn": 9},
            "extra_body": {"foo": "bar"},
            "pool_prompt_mode": "zero",
            "inbound_cc_is_subagent": true,
            "chatgpt-account-id": "spoof-acct",
            "x-codex-installation-id": "spoof-install",
            "thread_id": "th_old",
            "client_metadata": {
                "ws_request_header_x_codex_installation_id": "spoof-ws-install",
                "ws_request_header_authorization": "Bearer spoof",
                "x-openai-subagent": "review"
            },
            "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}]
        });
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            "x-openai-internal-codex-responses-lite",
            "true".parse().unwrap(),
        );
        hdrs.insert("x-codex-parent-thread-id", "parent-old".parse().unwrap());
        let req = OpenAiResponsesWireParser
            .parse_normalized(&serde_json::to_vec(&raw).unwrap(), &hdrs)
            .unwrap();
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let mut ctx = SlotContext::new(TargetChannel::CodexOAuth, "vm-sec");
        ctx.slot_switched = true;

        let out = CodexOAuthBuilder::new()
            .with_envelope_config(CodexKernelEnvelopeConfig {
                inbound_headers: hdrs,
                raw_inbound_body: Some(raw),
                options: CodexKernelOptions {
                    installation_id: Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_owned()),
                    client_features: Some(true),
                    ..CodexKernelOptions::default()
                },
                ..CodexKernelEnvelopeConfig::default()
            })
            .fill(&draft, &ctx)
            .unwrap();

        let env = out.transport_envelope.unwrap();
        let body = env["body"].as_object().unwrap();
        assert_eq!(body.get("instructions"), Some(&json!("Keep me")));
        for forbidden in [
            "responses_has_instructions",
            "responses_input_was_string",
            "ws_response_create",
            "instructions_kept",
            "ws_replay",
            "extra_body",
            "pool_prompt_mode",
            "inbound_cc_is_subagent",
            "chatgpt-account-id",
            "x-codex-installation-id",
            "thread_id",
        ] {
            assert!(!body.contains_key(forbidden), "leaked {forbidden}");
        }
        let cm = body["client_metadata"].as_object().unwrap();
        assert!(!cm.contains_key("ws_request_header_x_codex_installation_id"));
        assert!(!cm.contains_key("ws_request_header_authorization"));
        assert_eq!(cm.get("x-openai-subagent"), Some(&json!("review")));

        // Contradictory responses-lite header stripped when raw_passthrough carries instructions/tools;
        // x-codex-parent-thread-id stripped on slot switch.
        let out_hdrs = env["headers"].as_object().unwrap();
        assert!(!out_hdrs.contains_key("x-openai-internal-codex-responses-lite"));
        assert!(!out_hdrs.contains_key("x-codex-parent-thread-id"));
    }
}
