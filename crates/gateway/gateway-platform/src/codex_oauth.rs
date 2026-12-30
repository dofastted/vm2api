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

use crate::{BuildError, OutboundRequest, PlatformBuilder, UnfitFeatureCache, UnfitFeatureKey};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock, FlatMedia, FlatRole,
    FlatToolDef, MediaKind, MediaSource, OfficialHarnessKind, SealedBlob, SlotContext,
    SystemDirective, ThinkingMode, ToolChoice, VendorProto, WireProtocol,
    extract_custom_tool_raw_input,
};
use gateway_proto::wire::openai_responses::{
    claim_codex_ciphertext, codex_ciphertext_claim, codex_encrypted_content_allowed_on_account,
    codex_encrypted_content_owner, codex_named_ciphertext, codex_sealed_arg_names,
    decode_compaction_summary, is_compaction_block_type, is_responses_video_item,
    parse_responses_tools, sanitize_codex_client_metadata_map, serialize_ascii_json_string,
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
pub const DEFAULT_CODEX_VERSION: &str = "0.180.0";
pub const DEFAULT_CODEX_USER_AGENT: &str =
    "codex-tui/0.180.0 (Debian 12.0.0; x86_64) xterm-256color (codex-tui; 0.180.0)";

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
    /// `codex.workspace_privacy.enabled`: drop workspace metadata from everything sent upstream.
    /// Gateway policy only, so it stays out of the serialized [`CodexKernelOptions`].
    pub strip_workspace_metadata: bool,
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

        // Last step, so no earlier rebuild or injection can put the fields back.
        if self.envelope_config.strip_workspace_metadata {
            strip_envelope_workspace_metadata(&mut payload, &mut headers);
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
    ) -> Result<Option<CodexOAuthPayload>, BuildError> {
        if draft.facts().inbound_proto != WireProtocol::OpenAiResponses
            || draft.passthrough().responses_prev_expanded
            || ctx.redaction_enabled
            || !draft.id_map.tool_name_restore_map().is_empty()
            || draft.id_map.has_tool_param_rewrites()
            || draft.id_map.has_redactions()
            || draft.id_map.has_git_shas()
            || draft.home_path_rewrote_text
            || (!ctx.home_path_unify && draft.id_map.has_text_path_rewrites())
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
            return Ok(None);
        }
        let raw_val = self.envelope_config.raw_inbound_body.as_ref();
        let Some(mut obj) = raw_val.and_then(unwrap_native_responses_object) else {
            return Ok(None);
        };
        gateway_proto::wire::openai_responses::reconcile_mcp_snapshots(&mut obj);
        let is_native_responses_shape = obj.contains_key("input")
            || obj.contains_key("previous_response_id")
            || obj.get("generate").and_then(Value::as_bool) == Some(false);
        if !is_native_responses_shape {
            return Ok(None);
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
                let lower = k.trim().to_ascii_lowercase();
                !matches!(lower.as_str(), "user_id" | "installation_id")
                    && !is_codex_local_identity_key(&lower)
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
                refuse_foreign_ciphertext(items, draft.tools(), ctx, false)?;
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

        Ok(Some(CodexOAuthPayload {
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
        }))
    }

    /// Typed dispatch avoids materializing a second JSON copy of the complete request.
    pub fn fill_payload(
        &self,
        draft: &AttemptDraft,
        ctx: &SlotContext,
    ) -> Result<CodexOAuthPayload, BuildError> {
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
        )? {
            native_payload
        } else {
            let instructions_kept = self.instructions_kept
                || draft
                    .passthrough()
                    .extra_fields
                    .get("instructions_kept")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);

            let sealed = flat_ciphertext_items(draft, true);
            refuse_foreign_ciphertext(&sealed, draft.tools(), ctx, true)?;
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

        Ok(payload)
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
        let payload = self.fill_payload(draft, ctx)?;
        let envelope = self.build_kernel_envelope(draft, ctx, payload);
        let wire_headers = btree_headers_to_header_map(&envelope.headers);
        let endpoint_path = if self.envelope_config.use_packed {
            CompactString::const_new(CODEX_KERNEL_RESPONSES_PACKED_PATH)
        } else {
            CompactString::const_new(CODEX_KERNEL_RESPONSES_PATH)
        };
        let transport_envelope = Some(serde_json::to_value(&envelope)?);

        Ok(OutboundRequest {
            payload: envelope.body,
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

/// Removes the workspace description Codex puts in its turn metadata: `workspaces` (keyed by
/// absolute repository path) and the Git fields it holds, should a client send those flat.
pub fn strip_codex_workspace_keys(metadata: &mut Map<String, Value>) {
    metadata.retain(|key, _| {
        !matches!(
            key.as_str(),
            "workspaces" | "associated_remote_urls" | "latest_git_commit_hash" | "has_changes"
        )
    });
}

/// [`strip_codex_workspace_keys`] for turn metadata in its serialized form. Returns `None` when
/// `raw` is not a JSON object: it cannot be cleaned, so it must not be sent.
pub fn strip_codex_turn_metadata_workspace(raw: &[u8]) -> Option<String> {
    let mut turn = serde_json::from_slice::<Map<String, Value>>(raw).ok()?;
    strip_codex_workspace_keys(&mut turn);
    serialize_ascii_json_string(&Value::Object(turn))
}

/// Cleans every turn metadata copy held directly in `map`, whichever spelling its key uses
/// (`x-codex-turn-metadata`, `turn_metadata`, `turnMetadata`).
fn strip_nested_turn_metadata_workspace(map: &mut Map<String, Value>) {
    map.retain(|key, value| {
        let name = key.to_ascii_lowercase().replace(['-', '_'], "");
        if !name.ends_with("turnmetadata") {
            return true;
        }
        match value {
            Value::Object(turn) => {
                strip_codex_workspace_keys(turn);
                true
            }
            Value::String(raw) => match strip_codex_turn_metadata_workspace(raw.as_bytes()) {
                Some(clean) => {
                    *raw = clean;
                    true
                }
                None => false,
            },
            _ => false,
        }
    });
}

fn strip_envelope_workspace_metadata(
    payload: &mut CodexOAuthPayload,
    headers: &mut BTreeMap<String, String>,
) {
    if let Some(raw) = headers.remove("x-codex-turn-metadata") {
        if let Some(clean) = strip_codex_turn_metadata_workspace(raw.as_bytes()) {
            headers.insert("x-codex-turn-metadata".to_owned(), clean);
        }
    }
    let strip_client_metadata = |value: &mut Value| {
        if let Some(map) = value.as_object_mut() {
            strip_codex_workspace_keys(map);
            strip_nested_turn_metadata_workspace(map);
        }
    };
    if let Some(client_metadata) = payload.client_metadata.as_mut() {
        strip_client_metadata(client_metadata);
    }
    if let Some(raw) = payload.raw_passthrough.as_mut() {
        strip_nested_turn_metadata_workspace(raw);
        if let Some(client_metadata) = raw.get_mut("client_metadata") {
            strip_client_metadata(client_metadata);
        }
        if let Some(Value::Object(metadata)) = raw.get_mut("metadata") {
            strip_nested_turn_metadata_workspace(metadata);
        }
    }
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

fn is_codex_local_identity_key(key: &str) -> bool {
    matches!(
        key,
        "device_id"
            | "deviceid"
            | "machine_id"
            | "machineid"
            | "meachine_id"
            | "meachineid"
            | "log_id"
            | "logid"
            | "request_id"
            | "requestid"
    )
}

/// Account operations have no client identity overrides. Their account ref selects the installation.
pub fn strip_codex_account_op_identity(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let keep = |key: &String, _: &mut Value| {
        let lower = key.trim().to_ascii_lowercase();
        !is_codex_local_identity_key(&lower)
            && !matches!(
                lower.as_str(),
                "x-codex-installation-id"
                    | "installation_id"
                    | "installationid"
                    | "ws_request_header_x_codex_installation_id"
                    | "x-codex-turn-metadata"
                    | "turn_metadata"
                    | "turnmetadata"
                    | "user_id"
            )
    };
    obj.retain(keep);
    for name in ["metadata", "client_metadata"] {
        if let Some(Value::Object(meta)) = obj.get_mut(name) {
            meta.retain(keep);
        }
    }
}

fn is_codex_passthrough_stripped_key(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    lower.starts_with("inbound_cc_")
        || lower.starts_with("inbound_claude_code_")
        || is_codex_local_identity_key(&lower)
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

/// Ciphertext of `item` that cannot be taken out without changing what the item says: arguments its
/// tool requires, parts of a message or tool result, a compaction summary. The flag tells of a label
/// that names a parameter which is not there: some ciphertext is in `arguments`, nobody knows where.
///
/// Only markers count, never the look of a string: a type, the `encrypted_function_args` label, the
/// issuer on record, or what the session (`scope`) said about that value before. Official Codex drops
/// the label for a provider not named "OpenAI", and takes a parameter declared `"encrypted": true` for
/// ciphertext unless the label is there and empty.
fn inseparable_ciphertext(item: &Value, tools: &[FlatToolDef], scope: &str) -> (Vec<String>, bool) {
    let mut found: Vec<String> = [&item["content"], &item["output"]]
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter(|part| part["type"] == "encrypted_content")
        .filter_map(|part| part["encrypted_content"].as_str())
        .map(str::to_owned)
        .collect();
    let mut unlocated = false;
    let kind = item["type"].as_str().unwrap_or_default();
    if is_compaction_block_type(kind) || kind == "context_compaction" {
        // A summary the gateway wrote itself is readable text.
        let sealed = item["encrypted_content"].as_str();
        let sealed = sealed.filter(|enc| decode_compaction_summary(enc).is_none());
        found.extend(sealed.map(str::to_owned));
    } else if kind == "function_call" {
        let label = codex_sealed_arg_names(item);
        let raw = item["arguments"].as_str().unwrap_or_default();
        let args = serde_json::from_str::<Map<String, Value>>(raw).ok();
        let nothing_sent = raw.trim().is_empty() || args.as_ref().is_some_and(Map::is_empty);
        let args = args.unwrap_or_default();
        unlocated = !nothing_sent && (label.iter().flatten()).any(|name| !args.contains_key(name));
        let names = label.unwrap_or_else(|| declared_encrypted_params(item, tools));
        for (name, value) in args {
            let text = match value {
                Value::String(text) => text,
                value => value.to_string(),
            };
            let named = names.contains(&name) || codex_encrypted_content_owner(&text).is_some();
            if codex_named_ciphertext(scope, &text, named) {
                found.push(text);
            }
        }
    }
    found.retain(|sealed| !sealed.trim().is_empty());
    (found, unlocated)
}

fn declared_encrypted_params(call: &Value, tools: &[FlatToolDef]) -> Vec<String> {
    let name = call["name"].as_str();
    let namespace = call["namespace"].as_str().filter(|ns| *ns != "functions");
    let tool = tools.iter().find(|tool| match namespace {
        None => Some(tool.name.as_str()) == name,
        Some(_) => {
            tool.namespace.as_deref() == namespace && tool.namespace_raw_name.as_deref() == name
        }
    });
    let params = tool.and_then(|tool| tool.input_schema["properties"].as_object());
    params
        .into_iter()
        .flatten()
        .filter(|(_, schema)| schema["encrypted"] == true)
        .map(|(name, _)| name.clone())
        .collect()
}

/// The account `blob` is tied to: its issuer on record, else the one it was first sent to.
fn ciphertext_holder(blob: &str) -> Option<CompactString> {
    codex_encrypted_content_owner(blob).or_else(|| codex_ciphertext_claim(blob))
}

/// Which account has to serve a Responses `body` holding [`inseparable_ciphertext`]. `None`: any,
/// it holds none. `Some(None)`: not known, or several. Ciphertext nobody has a record of, as after
/// a restart, is tied to `home`, the account that served this session last: it was sent all of it.
pub fn codex_ciphertext_account(
    body: &Value,
    scope: &str,
    home: impl FnOnce() -> Option<CompactString>,
) -> Option<Option<CompactString>> {
    fn declares(tool: &Value) -> bool {
        let params = tool
            .pointer("/parameters/properties")
            .and_then(Value::as_object);
        params.is_some_and(|params| params.values().any(|param| param["encrypted"] == true))
            || (tool["tools"].as_array()).is_some_and(|tools| tools.iter().any(declares))
    }
    let items = body["input"].as_array()?;
    let mut tools = Vec::new();
    let added = items.iter().filter(|i| i["type"] == "additional_tools");
    for tool in std::iter::once(body)
        .chain(added)
        .filter_map(|holder| holder["tools"].as_array())
        .flatten()
        .filter(|tool| declares(tool))
    {
        // A malformed tool is reported when the request itself is parsed.
        let _ = parse_responses_tools(std::slice::from_ref(tool), &mut tools);
    }
    let mut sealed = Vec::new();
    let mut any_unlocated = false;
    for item in items {
        let (found, unlocated) = inseparable_ciphertext(item, &tools, scope);
        sealed.extend(found);
        any_unlocated |= unlocated;
    }
    if sealed.is_empty() && !any_unlocated {
        return None;
    }
    let mut holders = sealed.iter().filter_map(|blob| ciphertext_holder(blob));
    let Some(account) = holders.next() else {
        let home = home();
        for blob in home.iter().flat_map(|_| &sealed) {
            claim_codex_ciphertext(blob, home.as_deref().unwrap_or_default());
        }
        return Some(home);
    };
    Some(holders.all(|other| other == account).then_some(account))
}

/// Refuses a history holding [`inseparable_ciphertext`] that is not `ctx`'s account to receive, under
/// the ownership rule of `reasoning.encrypted_content`: the issuer on record, and without one only a
/// session that never moved and holds nothing from another account.
///
/// The scheduler marks a session for good once it has moved or an account has failed it, and nobody
/// records what the servers behind a tool issue. Two things keep such a session usable: what it sends
/// without a recorded issuer is tied to that account, and the account that issued or was sent the
/// latest item on record, having been sent everything before it, is where the session lives now.
///
/// `rebuilt`: `items` are [`flat_ciphertext_items`], and foreign compactions get dropped, not refused.
pub(crate) fn refuse_foreign_ciphertext(
    items: &[Value],
    tools: &[FlatToolDef],
    ctx: &SlotContext,
    rebuilt: bool,
) -> Result<(), BuildError> {
    let account = ctx.account_id.trim();
    let mut sealed = Vec::new();
    let mut droppable = Vec::new();
    let mut any_unlocated = false;
    let mut foreign_history = ctx.slot_switched || ctx.session_purified;
    let mut latest_holder = None;
    for item in items {
        let (found, unlocated) = inseparable_ciphertext(item, tools, &ctx.ciphertext_scope);
        any_unlocated |= unlocated;
        let own_field = item["encrypted_content"].as_str();
        for blob in own_field
            .into_iter()
            .chain(found.iter().map(String::as_str))
        {
            let holder = ciphertext_holder(blob);
            foreign_history |= holder.as_ref().is_some_and(|holder| *holder != account);
            latest_holder = holder.or(latest_holder);
        }
        if rebuilt && item["type"] != "function_call" {
            droppable.extend(found);
        } else {
            sealed.extend(found);
        }
    }
    let lives_here = !ctx.slot_switched && latest_holder.is_some_and(|holder| holder == account);
    let unrecorded_allowed = !foreign_history || lives_here;
    let allowed =
        |blob: &String| ciphertext_holder(blob).map_or(unrecorded_allowed, |h| h == account);
    if (any_unlocated && !unrecorded_allowed) || !sealed.iter().all(allowed) {
        return Err(BuildError::InvalidDraft(
            "this conversation holds encrypted content that only the account it came from can read, \
             and this request went to another one; do not resend it, start a new conversation"
                .to_owned(),
        ));
    }
    // Only what goes out ties: the rebuild drops what this account may not have.
    let kept = droppable.iter().filter(|blob| allowed(blob));
    for blob in sealed.iter().chain(kept) {
        if codex_encrypted_content_owner(blob).is_none() {
            claim_codex_ciphertext(blob, account);
        }
    }
    Ok(())
}

/// What [`refuse_foreign_ciphertext`] looks at, for `input` rebuilt from the flat IR. Parsing already
/// dropped sealed message and tool result parts, and the rebuild drops foreign sealed items. A shape
/// that has no place for sealed items at all (`sends_items` = false) ties none of them.
pub(crate) fn flat_ciphertext_items(draft: &AttemptDraft, sends_items: bool) -> Vec<Value> {
    let labels = &draft.passthrough().sealed_tool_args;
    let blocks = draft.items().iter().map(|item| &item.block);
    blocks
        .filter_map(|block| match block {
            FlatBlock::ToolCall {
                call_id,
                name,
                args_json,
                ..
            } => Some(
                json!({"type": "function_call", "name": name, "arguments": args_json,
                "encrypted_function_args": labels.get(call_id)}),
            ),
            FlatBlock::Thinking { sealed, .. } => match sealed {
                Some(SealedBlob::ResponsesEncryptedContent {
                    encrypted_content, ..
                }) => Some(json!({"type": "reasoning", "encrypted_content": encrypted_content})),
                Some(SealedBlob::Opaque { payload, .. }) => {
                    let kind = payload["type"].as_str().filter(|_| sends_items);
                    let sealed = &payload["encrypted_content"];
                    Some(json!({"type": kind.unwrap_or("reasoning"), "encrypted_content": sealed}))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Drops the `encrypted_content` `account` did not issue from a replayed message or call, under the
/// ownership rule of `reasoning.encrypted_content`. Official Codex leaves the field out of these
/// items at times. Returns `false` for a message with nothing else to send.
fn strip_foreign_sealed_content(item: &mut Value, account: &str, foreign_history: bool) -> bool {
    let content_sealed = item["encrypted_content"].as_str().is_some_and(|enc| {
        !codex_encrypted_content_allowed_on_account(enc, account, foreign_history)
    });
    let Some(obj) = item.as_object_mut() else {
        return true;
    };
    if content_sealed {
        obj.remove("encrypted_content");
        let is_message = matches!(
            obj.get("type").and_then(Value::as_str),
            None | Some("message")
        );
        let has_content = match obj.get("content") {
            Some(Value::Array(parts)) => !parts.is_empty(),
            Some(Value::String(text)) => !text.is_empty(),
            _ => false,
        };
        return !is_message || has_content;
    }
    true
}

fn sanitize_native_codex_input_items(
    items: &mut Vec<Value>,
    ctx: &SlotContext,
    switched_or_purified: bool,
    unfit_cache: Option<&UnfitFeatureCache>,
    target_scope: &str,
    force_compatible_tools: bool,
) {
    let account = ctx.account_id.as_str();
    // One blob this account cannot read means the history came from elsewhere, so unrecorded blobs
    // are not trusted either. The `invalid_encrypted_content` retry marks reasoning blobs only.
    let foreign_history = switched_or_purified
        || items.iter().any(|item| {
            item["encrypted_content"].as_str().is_some_and(|enc| {
                !enc.trim().is_empty()
                    && !codex_encrypted_content_allowed_on_account(enc, account, false)
            })
        });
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
            None
            | Some(
                "message"
                | "function_call"
                | "custom_tool_call"
                | "tool_search_call"
                | "web_search_call"
                | "image_generation_call"
                | "local_shell_call",
            ) => {
                return strip_foreign_sealed_content(item, account, foreign_history);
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

#[cfg(test)]
/// Default Linux `x86_64` `client_environment` matching official Codex CLI TUI facts.
pub fn default_codex_client_environment() -> Value {
    json!({
        "os_release": { "id": "debian", "version_id": "12" },
        "machine": "x86_64",
        "term": "xterm-256color"
    })
}

#[cfg(test)]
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
                obj.retain(|key, _| !is_codex_local_identity_key(&key.to_ascii_lowercase()));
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
                    obj.retain(|key, _| !is_codex_local_identity_key(&key.to_ascii_lowercase()));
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
    meta.retain(|key, _| !is_codex_local_identity_key(&key.to_ascii_lowercase()));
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
                    obj.retain(|key, _| !is_codex_local_identity_key(&key.to_ascii_lowercase()));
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

    // Match the kernel's independent gates for body/turn metadata and the standalone header.
    let client_features = envelope.options.as_ref().and_then(|o| o.client_features);
    let turn_metadata = header_non_empty("x-codex-turn-metadata").map(|raw| {
        if let Some(dev_id) = installation_id.filter(|_| client_features != Some(false)) {
            rewrite_codex_turn_metadata_installation_id(Some(raw), dev_id)
        } else {
            raw.to_owned()
        }
    });
    let installation_id =
        installation_id.filter(|_| !is_codex_guardian_sampler_headers(&envelope.headers));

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

#[cfg(test)]
fn build_responses_instructions_and_input(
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
                // `refuse_foreign_ciphertext` has just tied the summaries this account may have.
                let sealed_summary =
                    slot_ctx.is_some() && !inseparable_ciphertext(payload, &[], "").0.is_empty();
                let foreign = codex_ciphertext_claim(enc)
                    .map_or(switched_or_purified || sealed_summary, |holder| {
                        holder != target_account_id.trim()
                    });
                if !codex_encrypted_content_allowed_on_account(enc, target_account_id, foreign) {
                    return None;
                }
            } else if switched_or_purified {
                // Codex sends this control item to request a checkpoint. Only the bare
                // trigger is independent of the previous session's replay state.
                let bare_trigger = payload["type"] == "compaction_trigger"
                    && payload.as_object().is_some_and(|item| item.len() == 1);
                if !bare_trigger {
                    return None;
                }
            }
            Some(payload.clone())
        }
        _ => None,
    }
}

mod decoder;
pub use decoder::ResponsesUpstreamEventDecoder;

mod key_scope;
pub use key_scope::CodexKeyScope;

#[cfg(test)]
mod tests;
