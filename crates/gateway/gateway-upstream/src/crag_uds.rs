use crate::cluster_direct::{
    ClusterDirectDialer, DirectSlotDialOutcome, GATE_DIAL_TIMEOUT_MS, GateDialError, GateSocketKind,
};
use crate::error::{GatewayError, UpstreamStreamError, UpstreamTransportKind};
use bytes::Bytes;
use compact_str::CompactString;
use dashmap::DashMap;
use gateway_proto::SseMode;
use gateway_risk::{CragLicenseVerdict, CragLicenseVerifier};
use gateway_store::{CragBodyCaps, FleetSnapshotStore, VmRuntimeRecord};
use http::header::{AUTHORIZATION, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, TE};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;

pub const DEFAULT_CRAG_MESSAGES_PATH: &str = "/internal/v1/messages";
pub const DEFAULT_CRAG_COUNT_TOKENS_PATH: &str = "/internal/v1/messages/count_tokens";
pub const DEFAULT_CRAG_CANCEL_PATH: &str = "/internal/v1/cancel";
pub const DEFAULT_CRAG_SPEC_RELOAD_PATH: &str = "/internal/v1/spec/reload";
pub const DEFAULT_NATIVE_TOOLS_MODE: &str = "caller";
pub const HEADER_KIN_INTERNAL_TOKEN: &str = "x-kin-internal-token";
pub(crate) const HEADER_MAX_REQUEST_BYTES: &str = "x-kin-max-request-bytes";
pub const HEADER_INTERNAL_TOKEN: &str = "x-internal-token";
pub const HEADER_GATEWAY_REQUEST_ID: &str = "x-gateway-request-id";
pub const HEADER_TENANT_ID: &str = "x-tenant-id";

#[derive(Clone, Debug)]
pub struct CragUdsConfig {
    pub connect_timeout: Duration,
    pub first_byte_timeout: Duration,
    pub stream_idle_timeout: Duration,
    pub max_idle_per_socket: usize,
    pub idle_ttl: Duration,
    pub require_internal_token: bool,
    pub send_bearer_auth: bool,
}

impl Default for CragUdsConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            first_byte_timeout: Duration::from_secs(600),
            stream_idle_timeout: Duration::from_secs(180),
            max_idle_per_socket: 8,
            idle_ttl: Duration::from_secs(60),
            require_internal_token: true,
            send_bearer_auth: false,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct CragGatewayPolicy {
    pub queue_wait_ms: u64,
    pub first_byte_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub native_handoff_v1: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub provider_result_v2: bool,
}

fn is_false(v: &bool) -> bool {
    !*v
}

// --- CRAG 6.0.5 (`#3053` / `#3057`) `prompt_spec` v1 & `caller_system` assembly ---

pub const CRAG_PROMPT_SPEC_VERSION: u32 = 1;
pub const CRAG_CLI_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CragPromptSpecMode {
    Official,
    #[default]
    OfficialFull,
    Zero,
    Custom,
}

impl CragPromptSpecMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Official => "official",
            Self::OfficialFull => "official_full",
            Self::Zero => "zero",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CragCallerSystemPolicy {
    #[default]
    Preserve,
    RelocateUser,
    Replace,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragPromptIdentitySpec {
    pub text: String,
    pub in_system: bool,
    pub in_billing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billing_format: Option<String>,
}

impl Default for CragPromptIdentitySpec {
    fn default() -> Self {
        Self {
            text: CRAG_CLI_IDENTITY.to_owned(),
            in_system: true,
            in_billing: false,
            billing_key: None,
            billing_format: None,
        }
    }
}

/// CRAG 6.0.5 environment section controls.
/// Keeps master `enabled` switch strictly separated from sub-switches
/// (`instructions` / `timezone` / `locale` / `model_extra`) without folding or collapsing
/// semantics: `enabled: true` with all sub-switches `false` remains `enabled: true` (base
/// `# Environment` block only), while `enabled: false` cleanly suppresses wire injection.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragEnvironmentSectionSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub slot_defaults: Vec<String>,
    pub enabled: bool,
    pub instructions: bool,
    pub timezone: bool,
    pub locale: bool,
    pub model_extra: bool,
    pub timezone_value: Option<String>,
    pub locale_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Client `# Memory` directory for `caller_paths_verbatim_v1` workers (vm2api#4806), which
    /// write `# Memory` as exactly this path. Kept regardless of `enabled`: `# Memory` is not part
    /// of the environment section. Older workers ignore the unknown key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_dir: Option<String>,
}

fn clean_short_spec_str(val: Option<&str>, max_len: usize) -> Option<String> {
    let trimmed = val?.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.contains(['\r', '\n', '\0']) {
        return None;
    }
    Some(trimmed.to_owned())
}

impl CragEnvironmentSectionSpec {
    pub fn sanitized(&self) -> Self {
        let memory_dir = self
            .memory_dir
            .as_deref()
            .and_then(gateway_ir::validate_caller_cwd);
        if !self.enabled {
            return Self {
                slot_defaults: self.slot_defaults.clone(),
                memory_dir,
                ..Self::default()
            };
        }
        Self {
            slot_defaults: Vec::new(),
            enabled: true,
            instructions: self.instructions,
            timezone: self.timezone,
            locale: self.locale,
            model_extra: self.model_extra,
            timezone_value: if self.timezone {
                clean_short_spec_str(self.timezone_value.as_deref(), 128)
            } else {
                None
            },
            locale_value: if self.locale {
                clean_short_spec_str(self.locale_value.as_deref(), 64)
            } else {
                None
            },
            cwd: self
                .cwd
                .as_deref()
                .and_then(gateway_ir::validate_caller_cwd),
            memory_dir,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragPromptSectionsSpec {
    pub core_prompt: bool,
    pub behavior_guidance: bool,
    pub environment: CragEnvironmentSectionSpec,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragCallerSystemSpec {
    pub policy: CragCallerSystemPolicy,
    pub strip_official_identity: bool,
}

impl Default for CragCallerSystemSpec {
    fn default() -> Self {
        Self {
            policy: CragCallerSystemPolicy::Preserve,
            strip_official_identity: true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragCustomBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    pub text: String,
    pub cache_control: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragCustomBlocksSpec {
    pub action: String,
    pub blocks: Vec<CragCustomBlock>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragEnvPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    pub inject_if_missing: bool,
}

/// Response payload returned by CRAG `2.1.337+` `POST /internal/v1/spec/reload`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragSpecReloadResponse {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub reloaded: bool,
    #[serde(default)]
    pub protocol_spec_version: String,
    #[serde(default)]
    pub protocol_spec_sha256: String,
    #[serde(default)]
    pub spec_revision: String,
    #[serde(default)]
    pub source: String,
}

fn default_native_tools_mode() -> String {
    DEFAULT_NATIVE_TOOLS_MODE.to_owned()
}

fn sanitize_native_tools_mode(raw: &str) -> String {
    match raw.trim() {
        "caller" => "caller".to_owned(),
        "preserve_native" => "preserve_native".to_owned(),
        "merge_native" => "merge_native".to_owned(),
        _ => DEFAULT_NATIVE_TOOLS_MODE.to_owned(),
    }
}

fn sanitize_builtin_task_kind(raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim) {
        Some("compact") => Some("compact".to_owned()),
        Some("title") => Some("title".to_owned()),
        Some("auto_mode_classifier") => Some("auto_mode_classifier".to_owned()),
        _ => None,
    }
}

fn sanitize_compaction_trigger(raw: Option<&str>) -> Option<&'static str> {
    raw.and_then(gateway_proto::wire::anthropic::normalize_compaction_trigger)
}

/// Canonical CRAG 6.0.5+ `prompt_spec` v1 (`#3053` / `#3057` / `2.1.337`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CragPromptSpec {
    pub version: u32,
    pub mode: CragPromptSpecMode,
    pub identity: CragPromptIdentitySpec,
    pub sections: CragPromptSectionsSpec,
    pub caller_system: CragCallerSystemSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_blocks: Option<CragCustomBlocksSpec>,
    pub passthrough: bool,
    #[serde(default = "default_native_tools_mode")]
    pub native_tools_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builtin_task_kind: Option<String>,
}

impl Default for CragPromptSpec {
    fn default() -> Self {
        Self {
            version: CRAG_PROMPT_SPEC_VERSION,
            mode: CragPromptSpecMode::OfficialFull,
            identity: CragPromptIdentitySpec::default(),
            sections: CragPromptSectionsSpec::default(),
            caller_system: CragCallerSystemSpec {
                policy: CragCallerSystemPolicy::Replace,
                strip_official_identity: true,
            },
            custom_blocks: None,
            passthrough: false,
            native_tools_mode: default_native_tools_mode(),
            builtin_task_kind: None,
        }
    }
}

impl CragPromptSpec {
    pub fn passthrough(mode: CragPromptSpecMode) -> Self {
        Self {
            version: CRAG_PROMPT_SPEC_VERSION,
            mode,
            identity: CragPromptIdentitySpec {
                text: CRAG_CLI_IDENTITY.to_owned(),
                in_system: false,
                in_billing: false,
                billing_key: None,
                billing_format: None,
            },
            sections: CragPromptSectionsSpec::default(),
            caller_system: CragCallerSystemSpec {
                policy: CragCallerSystemPolicy::Preserve,
                strip_official_identity: false,
            },
            custom_blocks: None,
            passthrough: true,
            native_tools_mode: default_native_tools_mode(),
            builtin_task_kind: None,
        }
    }

    pub fn fixed_official(mode: CragPromptSpecMode, sections: CragPromptSectionsSpec) -> Self {
        let effective_mode = match mode {
            CragPromptSpecMode::Official => CragPromptSpecMode::Official,
            _ => CragPromptSpecMode::OfficialFull,
        };
        Self {
            version: CRAG_PROMPT_SPEC_VERSION,
            mode: effective_mode,
            identity: CragPromptIdentitySpec {
                text: CRAG_CLI_IDENTITY.to_owned(),
                in_system: true,
                in_billing: false,
                billing_key: None,
                billing_format: None,
            },
            sections,
            caller_system: CragCallerSystemSpec {
                policy: CragCallerSystemPolicy::Replace,
                strip_official_identity: true,
            },
            custom_blocks: None,
            passthrough: false,
            native_tools_mode: default_native_tools_mode(),
            builtin_task_kind: None,
        }
    }

    pub fn zero(identity_text: Option<String>) -> Self {
        Self {
            version: CRAG_PROMPT_SPEC_VERSION,
            mode: CragPromptSpecMode::Zero,
            identity: CragPromptIdentitySpec {
                text: identity_text
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| CRAG_CLI_IDENTITY.to_owned()),
                in_system: false,
                in_billing: true,
                billing_key: Some("prompt".to_owned()),
                billing_format: Some("angle".to_owned()),
            },
            sections: CragPromptSectionsSpec::default(),
            caller_system: CragCallerSystemSpec {
                policy: CragCallerSystemPolicy::Preserve,
                strip_official_identity: true,
            },
            custom_blocks: None,
            passthrough: false,
            native_tools_mode: default_native_tools_mode(),
            builtin_task_kind: None,
        }
    }

    pub fn with_native_tools_mode(mut self, mode: impl Into<String>) -> Self {
        self.native_tools_mode = sanitize_native_tools_mode(&mode.into());
        self
    }

    pub fn with_builtin_task_kind(mut self, kind: Option<&str>) -> Self {
        self.builtin_task_kind = sanitize_builtin_task_kind(kind);
        self
    }

    pub fn sanitized(&self) -> Self {
        let id_text = clean_short_spec_str(Some(self.identity.text.as_str()), 512)
            .unwrap_or_else(|| CRAG_CLI_IDENTITY.to_owned());
        let custom_blocks = self.custom_blocks.as_ref().and_then(|cb| {
            let action = match cb.action.as_str() {
                "append" | "replace" => cb.action.clone(),
                _ => return None,
            };
            let blocks = cb
                .blocks
                .iter()
                .take(64)
                .map(|b| CragCustomBlock {
                    block_type: "text".to_owned(),
                    text: b.text.clone(),
                    cache_control: b.cache_control.clone(),
                })
                .collect();
            Some(CragCustomBlocksSpec { action, blocks })
        });
        Self {
            version: CRAG_PROMPT_SPEC_VERSION,
            mode: self.mode,
            identity: CragPromptIdentitySpec {
                text: id_text,
                in_system: self.identity.in_system,
                in_billing: self.identity.in_billing,
                billing_key: clean_short_spec_str(self.identity.billing_key.as_deref(), 64),
                billing_format: match clean_short_spec_str(
                    self.identity.billing_format.as_deref(),
                    32,
                )
                .map(|s| s.to_ascii_lowercase())
                .as_deref()
                {
                    Some("bare") => Some("bare".to_owned()),
                    Some("angle") => Some("angle".to_owned()),
                    Some(_) if self.identity.in_billing => Some("angle".to_owned()),
                    None if self.identity.in_billing => Some("angle".to_owned()),
                    _ => None,
                },
            },
            sections: CragPromptSectionsSpec {
                core_prompt: self.sections.core_prompt,
                behavior_guidance: self.sections.behavior_guidance,
                environment: self.sections.environment.sanitized(),
            },
            caller_system: self.caller_system.clone(),
            custom_blocks,
            passthrough: self.passthrough,
            native_tools_mode: sanitize_native_tools_mode(&self.native_tools_mode),
            builtin_task_kind: sanitize_builtin_task_kind(self.builtin_task_kind.as_deref()),
        }
    }

    /// Derive optional `crag_env` strictly from `sections.environment` (returns `None` when
    /// passthrough or `environment.enabled == false` or neither timezone nor locale value is active).
    pub fn derive_crag_env(&self) -> Option<CragEnvPayload> {
        if self.passthrough || !self.sections.environment.enabled {
            return None;
        }
        let env = self.sections.environment.sanitized();
        if env.timezone_value.is_none() && env.locale_value.is_none() {
            return None;
        }
        Some(CragEnvPayload {
            timezone: env.timezone_value,
            locale: env.locale_value,
            inject_if_missing: true,
        })
    }
}

#[cfg(test)]
std::thread_local! {
    static THREAD_DOM_REPARSE_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_thread_dom_reparse_count() {
    THREAD_DOM_REPARSE_COUNT.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn thread_dom_reparse_count() -> usize {
    THREAD_DOM_REPARSE_COUNT.with(std::cell::Cell::get)
}

/// Rolling-compat `body.crag_*` keys that only CRAG kernels advertising the matching capability
/// parse; every other kernel (`bin/kin-kernel` wrap/shm, `cli-node`, legacy CRAG) rejects them
/// (`crag_persona_preset: Extra inputs are not permitted`).
pub const CRAG_ROLLING_COMPAT_BODY_KEYS: [&str; 4] = [
    "crag_persona_preset",
    "crag_prompt_version",
    "crag_prompt_spec",
    "crag_env",
];

/// Which rolling-compat tail fields a kernel with `caps` accepts for `spec`
/// (Rust parity of Node `gateCragBody`):
/// - `crag_persona_preset` / `crag_env` need `headless_claude_bridge_v1`;
/// - `crag_prompt_spec` needs `prompt_spec_v1`;
/// - `official` / `custom` `crag_persona_preset` additionally need `prompt_spec_v1`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RollingCompatPlan {
    persona_preset: bool,
    prompt_spec: bool,
    env: bool,
}

fn rolling_compat_plan(spec: &CragPromptSpec, caps: CragBodyCaps) -> RollingCompatPlan {
    let preset_needs_spec_v1 = matches!(
        spec.mode,
        CragPromptSpecMode::Official | CragPromptSpecMode::Custom
    );
    RollingCompatPlan {
        persona_preset: !spec.passthrough
            && caps.headless_bridge
            && (caps.prompt_spec_v1 || !preset_needs_spec_v1),
        prompt_spec: caps.prompt_spec_v1,
        env: caps.headless_bridge,
    }
}

/// Serializes a strongly-typed outbound body struct in a single pass, optionally appending
/// CRAG `6.0.7` rolling-compatibility `crag_persona_preset` / `crag_prompt_spec` / `crag_env`
/// tail fields (gated by the target kernel's `caps`) directly onto the JSON object buffer
/// without any secondary `serde_json::Value` DOM deserialization or `#[serde(flatten)]` buffering.
pub fn serialize_crag_body_once_with_rolling_compat<T: Serialize>(
    payload: &T,
    clean_spec: Option<&CragPromptSpec>,
    caps: CragBodyCaps,
) -> Result<Bytes, GatewayError> {
    let mut buf = serde_json::to_vec(payload)
        .map_err(|e| GatewayError::Upstream(format!("serialize outbound payload: {e}")))?;
    if let Some(spec) = clean_spec {
        let plan = rolling_compat_plan(spec, caps);
        if plan != RollingCompatPlan::default()
            && buf.first() == Some(&b'{')
            && buf.last() == Some(&b'}')
        {
            buf.pop();
            let mut need_comma = buf.iter().skip(1).any(|b| !b.is_ascii_whitespace());
            let mut push_key = |buf: &mut Vec<u8>, key_json_prefix: &[u8]| {
                if need_comma {
                    buf.push(b',');
                }
                buf.extend_from_slice(key_json_prefix);
                need_comma = true;
            };
            if plan.persona_preset {
                push_key(&mut buf, br#""crag_persona_preset":"#);
                serde_json::to_writer(&mut buf, spec.mode.as_str()).map_err(|e| {
                    GatewayError::Upstream(format!("serialize crag_persona_preset: {e}"))
                })?;
            }
            if plan.prompt_spec {
                push_key(&mut buf, br#""crag_prompt_spec":"#);
                serde_json::to_writer(&mut buf, spec).map_err(|e| {
                    GatewayError::Upstream(format!("serialize crag_prompt_spec: {e}"))
                })?;
            }
            if let Some(crag_env) = spec.derive_crag_env().filter(|_| plan.env) {
                push_key(&mut buf, br#""crag_env":"#);
                serde_json::to_writer(&mut buf, &crag_env)
                    .map_err(|e| GatewayError::Upstream(format!("serialize crag_env: {e}")))?;
            }
            buf.push(b'}');
        }
    }
    Ok(Bytes::from(buf))
}

#[derive(Clone, Debug)]
pub struct CragDispatchRequest {
    pub request_id: CompactString,
    pub gateway_request_id: Option<CompactString>,
    pub tenant_id: Option<CompactString>,
    pub request_path: String,
    pub stream: bool,
    pub delivery_mode: SseMode,
    pub headers: BTreeMap<String, String>,
    /// Original untouched JSON body bytes (spliced directly to avoid double JSON serialization).
    pub raw_body_bytes: Bytes,
    pub fallback_body_json: Option<serde_json::Value>,
    pub queue_wait_ms: u64,
    pub first_byte_timeout_ms: u64,
    pub stream_idle_timeout_ms: u64,
    pub native_handoff_v1: bool,
    pub provider_result_v2: bool,
    pub cache_ttl: Option<String>,
    pub preserve_cache_breakpoints: Option<bool>,
    pub virtual_cwd: Option<String>,
    pub caller_cwd: Option<String>,
    pub first_user_prefix: Option<String>,
    pub slot_switched: Option<bool>,
    pub is_tool_continuation: Option<bool>,
    /// Verified pure built-in fixed task kind (`"compact" | "title" | "auto_mode_classifier"`).
    /// `None` for all custom subagents and normal turns (standard 4-block `cli` + `<system-reminder>`).
    pub builtin_task_kind: Option<String>,
    /// Validated compaction trigger (`"manual" | "auto" | "true"`) forwarded alongside
    /// `builtin_task_kind == Some("compact")` for CRAG's outer dispatch envelope.
    pub compaction_trigger: Option<String>,
    /// Optional explicit wall-clock timestamp (seconds) for deterministic license tests.
    pub now_sec: Option<i64>,
}

impl CragDispatchRequest {
    pub fn build_envelope_bytes(&self) -> Result<Bytes, GatewayError> {
        self.build_envelope_bytes_with_prompt_spec(None, None)
    }

    /// Build the UDS JSON envelope, optionally attaching CRAG 6.0.5 `prompt_spec` v1
    /// (`#3053` / `#3057`) at top-level `envelope.prompt_spec` and (when `body_caps` is `Some`)
    /// rewriting `body` for the target kernel: removing `body.system` when
    /// `caller_system.policy == Replace` in fixed `official` / `official_full` mode, dropping any
    /// caller-supplied rolling-compat `crag_*` keys, and re-adding only the `crag_prompt_spec` /
    /// `crag_persona_preset` / `crag_env` fields the kernel's capabilities accept.
    pub fn build_envelope_bytes_with_prompt_spec(
        &self,
        prompt_spec: Option<&CragPromptSpec>,
        body_caps: Option<CragBodyCaps>,
    ) -> Result<Bytes, GatewayError> {
        #[derive(Serialize)]
        struct EnvelopePrefix<'a> {
            request_id: &'a str,
            stream: bool,
            delivery_mode: &'static str,
            headers: &'a BTreeMap<String, String>,
            gateway_policy: CragGatewayPolicy,
            #[serde(skip_serializing_if = "Option::is_none")]
            cache_ttl: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            preserve_cache_breakpoints: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            virtual_cwd: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            caller_cwd: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            first_user_prefix: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            slot_switched: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            is_tool_continuation: Option<bool>,
            #[serde(skip_serializing_if = "Option::is_none")]
            builtin_task_kind: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            compaction_trigger: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            prompt_spec: Option<&'a CragPromptSpec>,
        }

        let clean_spec = prompt_spec.map(CragPromptSpec::sanitized);
        let clean_builtin_task_kind = sanitize_builtin_task_kind(self.builtin_task_kind.as_deref())
            .or_else(|| {
                clean_spec
                    .as_ref()
                    .and_then(|s| s.builtin_task_kind.clone())
            });
        let clean_compaction_trigger = if clean_builtin_task_kind.as_deref() == Some("compact") {
            sanitize_compaction_trigger(self.compaction_trigger.as_deref())
        } else {
            None
        };
        let policy = CragGatewayPolicy {
            queue_wait_ms: self.queue_wait_ms,
            first_byte_timeout_ms: self.first_byte_timeout_ms,
            stream_idle_timeout_ms: self.stream_idle_timeout_ms,
            native_handoff_v1: self.native_handoff_v1,
            provider_result_v2: self.provider_result_v2,
        };
        let vcwd = self
            .virtual_cwd
            .as_deref()
            .and_then(gateway_ir::validate_caller_cwd);
        let ccwd = self
            .caller_cwd
            .as_deref()
            .and_then(gateway_ir::validate_caller_cwd)
            .or_else(|| vcwd.clone());
        let prefix = EnvelopePrefix {
            request_id: self.request_id.as_str(),
            stream: self.stream,
            delivery_mode: match self.delivery_mode {
                SseMode::Realtime => "realtime",
                SseMode::Verified => "verified",
            },
            headers: &self.headers,
            gateway_policy: policy,
            cache_ttl: self.cache_ttl.as_deref().filter(|s| !s.is_empty()),
            preserve_cache_breakpoints: self.preserve_cache_breakpoints,
            virtual_cwd: vcwd.as_deref(),
            caller_cwd: ccwd.as_deref(),
            first_user_prefix: self.first_user_prefix.as_deref().filter(|s| !s.is_empty()),
            slot_switched: self.slot_switched,
            is_tool_continuation: self.is_tool_continuation,
            builtin_task_kind: clean_builtin_task_kind.as_deref(),
            compaction_trigger: clean_compaction_trigger,
            prompt_spec: clean_spec.as_ref(),
        };

        let mut buf = serde_json::to_vec(&prefix)
            .map_err(|e| GatewayError::Upstream(format!("serialize crag envelope prefix: {e}")))?;

        // Replace trailing `}` with `,"body":<body_json>}`.
        if buf.last() == Some(&b'}') {
            buf.pop();
        }
        buf.extend_from_slice(br#","body":"#);

        if let Some(caps) = body_caps {
            if let Some(ref spec) = clean_spec {
                let plan = rolling_compat_plan(spec, caps);
                #[cfg(test)]
                THREAD_DOM_REPARSE_COUNT.with(|c| c.set(c.get() + 1));
                let raw_trimmed = trim_ascii_whitespace(&self.raw_body_bytes);
                let mut body_val: serde_json::Value =
                    if raw_trimmed.first() == Some(&b'{') && raw_trimmed.last() == Some(&b'}') {
                        serde_json::from_slice(raw_trimmed).map_err(|e| {
                            GatewayError::Upstream(format!("parse crag raw body json: {e}"))
                        })?
                    } else if let Some(val) = &self.fallback_body_json {
                        val.clone()
                    } else {
                        serde_json::json!({})
                    };
                if let Some(obj) = body_val.as_object_mut() {
                    if !spec.passthrough {
                        if spec.caller_system.policy == CragCallerSystemPolicy::Replace {
                            obj.remove("system");
                        } else if matches!(
                            spec.mode,
                            CragPromptSpecMode::Zero | CragPromptSpecMode::Custom
                        ) {
                            strip_official_boilerplate_from_body_system(obj);
                        }
                    }
                    for key in CRAG_ROLLING_COMPAT_BODY_KEYS {
                        obj.remove(key);
                    }
                    if plan.persona_preset {
                        obj.insert(
                            "crag_persona_preset".to_owned(),
                            serde_json::Value::String(spec.mode.as_str().to_owned()),
                        );
                    }
                    if plan.prompt_spec {
                        obj.insert(
                            "crag_prompt_spec".to_owned(),
                            serde_json::to_value(spec).map_err(|e| {
                                GatewayError::Upstream(format!("serialize crag_prompt_spec: {e}"))
                            })?,
                        );
                    }
                    if let Some(crag_env) = spec.derive_crag_env().filter(|_| plan.env) {
                        obj.insert(
                            "crag_env".to_owned(),
                            serde_json::to_value(crag_env).map_err(|e| {
                                GatewayError::Upstream(format!("serialize crag_env: {e}"))
                            })?,
                        );
                    }
                }
                serde_json::to_writer(&mut buf, &body_val)
                    .map_err(|e| GatewayError::Upstream(format!("serialize crag body: {e}")))?;
                buf.push(b'}');
                return Ok(Bytes::from(buf));
            }
        }

        // Fast zero-double-serialization raw splice when no body-level `crag_prompt_spec` is attached.
        let raw_trimmed = trim_ascii_whitespace(&self.raw_body_bytes);
        if raw_trimmed.first() == Some(&b'{') && raw_trimmed.last() == Some(&b'}') {
            buf.extend_from_slice(raw_trimmed);
        } else if let Some(val) = &self.fallback_body_json {
            serde_json::to_writer(&mut buf, val)
                .map_err(|e| GatewayError::Upstream(format!("serialize crag body: {e}")))?;
        } else {
            buf.extend_from_slice(b"{}");
        }
        buf.push(b'}');
        Ok(Bytes::from(buf))
    }
}

fn carry_system_cache_control_backward(kept: &mut [serde_json::Value], cc: serde_json::Value) {
    for prev in kept.iter_mut().rev() {
        if let Some(prev_obj) = prev.as_object_mut() {
            if prev_obj
                .get("cache_control")
                .is_some_and(serde_json::Value::is_object)
            {
                return;
            }
            prev_obj.insert("cache_control".to_owned(), cc);
            return;
        }
        if let Some(s) = prev.as_str() {
            let text = s.to_owned();
            *prev = serde_json::json!({
                "type": "text",
                "text": text,
                "cache_control": cc,
            });
            return;
        }
    }
}

fn strip_official_boilerplate_from_body_system(
    obj: &mut serde_json::Map<String, serde_json::Value>,
) {
    use gateway_proto::wire::anthropic::strip_official_boilerplate_from_text;
    let Some(sys_val) = obj.get_mut("system") else {
        return;
    };
    match sys_val {
        serde_json::Value::String(s) => {
            if let Some(cleaned) = strip_official_boilerplate_from_text(s) {
                if cleaned.is_empty() {
                    obj.remove("system");
                } else {
                    *s = cleaned;
                }
            }
        }
        serde_json::Value::Array(arr) => {
            let mut kept = Vec::with_capacity(arr.len());
            for mut blk in std::mem::take(arr) {
                if let Some(s) = blk.as_str() {
                    match strip_official_boilerplate_from_text(s) {
                        Some(cleaned) if cleaned.is_empty() => {}
                        Some(cleaned) => kept.push(serde_json::Value::String(cleaned)),
                        None => kept.push(blk),
                    }
                    continue;
                }
                if let Some(bobj) = blk.as_object_mut() {
                    if bobj.get("type").and_then(serde_json::Value::as_str) == Some("text") {
                        let txt = bobj
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        match strip_official_boilerplate_from_text(&txt) {
                            Some(cleaned) if cleaned.is_empty() => {
                                if let Some(mut cc) = bobj.remove("cache_control") {
                                    if let Some(cc_obj) = cc.as_object_mut() {
                                        cc_obj.remove("scope");
                                        if cc_obj.get("type").and_then(serde_json::Value::as_str)
                                            == Some("ephemeral")
                                        {
                                            carry_system_cache_control_backward(&mut kept, cc);
                                        }
                                    }
                                }
                                continue;
                            }
                            Some(cleaned) => {
                                bobj.insert("text".to_owned(), serde_json::Value::String(cleaned));
                            }
                            None => {}
                        }
                    }
                    if let Some(cc) = bobj
                        .get_mut("cache_control")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        cc.remove("scope");
                    }
                    kept.push(blk);
                }
            }
            if kept.is_empty() {
                obj.remove("system");
            } else {
                *arr = kept;
            }
        }
        _ => {}
    }
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map(|i| i + 1)
        .unwrap_or(start);
    &bytes[start..end]
}

struct PooledUdsConn {
    sender: http1::SendRequest<Full<Bytes>>,
    last_used: Instant,
}

type UdsPoolMap = DashMap<PathBuf, VecDeque<PooledUdsConn>>;

/// Streaming HTTP/1.1 body reader over a `kin-kernel` Unix Domain Socket.
///
/// Enforces `stream_idle_timeout` on every frame, returns the persistent connection to the pool
/// on clean EOF, and immediately closes the UDS connection on drop/cancellation.
pub struct CragBodyStream {
    incoming: Incoming,
    idle_timeout: Duration,
    sender: Option<http1::SendRequest<Full<Bytes>>>,
    pool: Arc<UdsPoolMap>,
    socket_path: PathBuf,
    max_idle_per_socket: usize,
    trailers: Option<HeaderMap>,
    finished: bool,
}

impl CragBodyStream {
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, UpstreamStreamError>> {
        if self.finished {
            return None;
        }
        loop {
            let frame_fut = self.incoming.frame();
            let frame_res = if self.idle_timeout.is_zero() {
                frame_fut.await
            } else {
                match tokio::time::timeout(self.idle_timeout, frame_fut).await {
                    Ok(res) => res,
                    Err(_) => {
                        self.finished = true;
                        self.sender = None; // Drop dirty connection on timeout
                        return Some(Err(UpstreamStreamError::new(
                            UpstreamTransportKind::IdleTimeout,
                            format!(
                                "crag uds stream idle timeout after {}ms",
                                self.idle_timeout.as_millis()
                            ),
                        )));
                    }
                }
            };

            match frame_res {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data() {
                        if !data.is_empty() {
                            return Some(Ok(data));
                        }
                        continue;
                    }
                    // Trailers frame (if any) is ignored or preserved.
                    continue;
                }
                Some(Err(err)) => {
                    self.finished = true;
                    self.sender = None;
                    return Some(Err(UpstreamStreamError::new(
                        UpstreamTransportKind::StreamReset,
                        format!("crag uds body read error: {err}"),
                    )));
                }
                None => {
                    self.finished = true;
                    self.return_to_pool();
                    return None;
                }
            }
        }
    }

    /// Drain up to `max_bytes` from this stream (used for non-streaming or error responses).
    pub async fn collect_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Bytes, UpstreamStreamError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            let bytes = chunk?;
            let remaining = max_bytes.saturating_sub(out.len());
            if remaining == 0 {
                break;
            }
            let take = bytes.len().min(remaining);
            out.extend_from_slice(&bytes[..take]);
            if out.len() >= max_bytes {
                break;
            }
        }
        Ok(Bytes::from(out))
    }

    pub fn trailers(&self) -> Option<&HeaderMap> {
        self.trailers.as_ref()
    }

    fn return_to_pool(&mut self) {
        let Some(sender) = self.sender.take() else {
            return;
        };
        if self.max_idle_per_socket == 0 || !sender.is_ready() {
            return;
        }
        let mut entry = self.pool.entry(self.socket_path.clone()).or_default();
        if entry.len() < self.max_idle_per_socket {
            entry.push_back(PooledUdsConn {
                sender,
                last_used: Instant::now(),
            });
        }
    }
}

pub struct CragStreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: CragBodyStream,
    pub socket_path: PathBuf,
}

/// Persistent UDS client for `vms/<id>/run/kernel.sock` (`crag-v2` / `kin-kernel`).
/// Enforces `CragLicenseVerifier::check_slot` before dispatch and reuses cached worker tokens.
pub struct CragUdsClient {
    project_root: PathBuf,
    fleet_store: Arc<dyn FleetSnapshotStore>,
    license_verifier: Arc<dyn CragLicenseVerifier>,
    config: CragUdsConfig,
    pool: Arc<UdsPoolMap>,
    direct_dialer: Option<Arc<ClusterDirectDialer>>,
    #[cfg(test)]
    dom_reparse_count: std::sync::atomic::AtomicUsize,
}

impl CragUdsClient {
    pub fn new(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        license_verifier: Arc<dyn CragLicenseVerifier>,
    ) -> Self {
        Self::with_config(
            project_root,
            fleet_store,
            license_verifier,
            CragUdsConfig::default(),
        )
    }

    pub fn with_config(
        project_root: PathBuf,
        fleet_store: Arc<dyn FleetSnapshotStore>,
        license_verifier: Arc<dyn CragLicenseVerifier>,
        config: CragUdsConfig,
    ) -> Self {
        Self {
            project_root,
            fleet_store,
            license_verifier,
            config,
            pool: Arc::new(DashMap::new()),
            direct_dialer: None,
            #[cfg(test)]
            dom_reparse_count: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[cfg(test)]
    pub fn dom_reparse_count(&self) -> usize {
        self.dom_reparse_count
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn with_direct_dialer(mut self, dialer: Arc<ClusterDirectDialer>) -> Self {
        self.direct_dialer = Some(dialer);
        self
    }

    pub fn direct_dialer(&self) -> Option<&Arc<ClusterDirectDialer>> {
        self.direct_dialer.as_ref()
    }

    pub fn project_root(&self) -> &PathBuf {
        &self.project_root
    }

    pub fn fleet_store(&self) -> &Arc<dyn FleetSnapshotStore> {
        &self.fleet_store
    }

    pub fn config(&self) -> &CragUdsConfig {
        &self.config
    }

    pub fn pooled_idle_connections(&self, socket_path: &Path) -> usize {
        self.pool.get(socket_path).map(|q| q.len()).unwrap_or(0)
    }

    pub fn resolve_socket_path(&self, vm: &VmRuntimeRecord) -> PathBuf {
        if let Some(sock) = &vm.kernel_socket {
            return sock.clone();
        }
        self.project_root
            .join("vms")
            .join(vm.vm_id.as_str())
            .join("run")
            .join("kernel.sock")
    }

    pub fn resolve_token_path(&self, vm: &VmRuntimeRecord, socket_path: &Path) -> PathBuf {
        if let Some(tok) = &vm.worker_token_file {
            return tok.clone();
        }
        socket_path
            .parent()
            .unwrap_or(self.project_root.as_path())
            .join("internal.token")
    }

    pub fn verify_license(&self, vm: &VmRuntimeRecord, now_sec: i64) -> Result<(), GatewayError> {
        match self
            .license_verifier
            .check_slot(&self.project_root, vm, now_sec)
        {
            CragLicenseVerdict::Allowed => Ok(()),
            CragLicenseVerdict::Denied {
                code,
                status,
                message,
            } => Err(GatewayError::Blocked {
                http_status: status,
                code,
                message,
            }),
        }
    }

    fn read_internal_token(
        &self,
        vm: &VmRuntimeRecord,
        socket_path: &Path,
    ) -> Result<Option<Arc<str>>, GatewayError> {
        let token_path = self.resolve_token_path(vm, socket_path);
        match self.fleet_store.read_token_cached(&token_path) {
            Ok(tok) => {
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    if self.config.require_internal_token {
                        return Err(GatewayError::Upstream(format!(
                            "slot kernel internal token is empty at {}",
                            token_path.display()
                        )));
                    }
                    return Ok(None);
                }
                if trimmed.len() == tok.len() {
                    Ok(Some(tok))
                } else {
                    Ok(Some(Arc::from(trimmed)))
                }
            }
            Err(err) => {
                if self.config.require_internal_token {
                    Err(GatewayError::Upstream(format!(
                        "slot kernel internal token missing at {}: {err}",
                        token_path.display()
                    )))
                } else {
                    Ok(None)
                }
            }
        }
    }

    async fn acquire_sender(
        &self,
        socket_path: &Path,
    ) -> Result<http1::SendRequest<Full<Bytes>>, UpstreamStreamError> {
        let now = Instant::now();
        while let Some(conn) = self.pop_pooled_conn(socket_path) {
            if now.duration_since(conn.last_used) <= self.config.idle_ttl && conn.sender.is_ready()
            {
                return Ok(conn.sender);
            }
        }

        let connect_fut = UnixStream::connect(socket_path);
        let stream = match tokio::time::timeout(self.config.connect_timeout, connect_fut).await {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                return Err(UpstreamStreamError::new(
                    UpstreamTransportKind::Connect,
                    format!("connect crag uds {}: {err}", socket_path.display()),
                ));
            }
            Err(_) => {
                return Err(UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    format!(
                        "connect crag uds {} timed out after {}ms",
                        socket_path.display(),
                        self.config.connect_timeout.as_millis()
                    ),
                ));
            }
        };

        let io = TokioIo::new(stream);
        let (sender, conn) = http1::handshake(io).await.map_err(|err| {
            UpstreamStreamError::new(
                UpstreamTransportKind::Protocol,
                format!("crag uds http1 handshake failed: {err}"),
            )
        })?;
        tokio::spawn(async move {
            if let Err(err) = conn.await {
                tracing::debug!(error = %err, "crag uds http1 connection closed");
            }
        });
        Ok(sender)
    }

    /// Acquire an HTTP/1.1 sender to `vm`'s `kernel.sock`, preferring a direct TLS 1.3
    /// `kin-slot-gate` connection for remote cluster slots and falling back to local UDS.
    /// Returns `(sender, via_direct_gate)`.
    pub async fn acquire_vm_http1_sender(
        &self,
        vm: &VmRuntimeRecord,
        socket_path: &Path,
    ) -> Result<(http1::SendRequest<Full<Bytes>>, bool), UpstreamStreamError> {
        if let Some(ref dialer) = self.direct_dialer {
            let gate_timeout = self
                .config
                .connect_timeout
                .min(Duration::from_millis(GATE_DIAL_TIMEOUT_MS))
                .max(Duration::from_millis(200));
            match dialer
                .try_dial_vm_slot(&self.project_root, vm, GateSocketKind::Kernel, gate_timeout)
                .await
            {
                DirectSlotDialOutcome::LocalOnly => {}
                DirectSlotDialOutcome::Connected { node_id, stream } => {
                    match http1::handshake(TokioIo::new(stream)).await {
                        Ok((sender, conn)) => {
                            tokio::spawn(async move {
                                if let Err(err) = conn.await {
                                    tracing::debug!(
                                        node_id = %node_id,
                                        error = %err,
                                        "crag direct gate http1 connection closed"
                                    );
                                }
                            });
                            return Ok((sender, true));
                        }
                        Err(err) => {
                            let hs_err = GateDialError::Unreachable(format!(
                                "gate http1 handshake failed: {err}"
                            ));
                            dialer.record_failure(
                                node_id.as_str(),
                                &hs_err,
                                crate::cluster_direct::current_unix_ms(),
                            );
                            return self
                                .acquire_sender(socket_path)
                                .await
                                .map(|s| (s, false))
                                .map_err(|uds_err| {
                                    UpstreamStreamError::new(
                                        uds_err.kind,
                                        format!(
                                            "direct gate '{}' failed ({}) and fallback {}: {}",
                                            node_id,
                                            hs_err.code(),
                                            socket_path.display(),
                                            uds_err.message
                                        ),
                                    )
                                });
                        }
                    }
                }
                DirectSlotDialOutcome::FallbackLocalUds { node_id, reason } => {
                    return self
                        .acquire_sender(socket_path)
                        .await
                        .map(|s| (s, false))
                        .map_err(|uds_err| match reason {
                            Some(gate_err) => UpstreamStreamError::new(
                                uds_err.kind,
                                format!(
                                    "direct gate '{}' failed ({}) and fallback {}: {}",
                                    node_id,
                                    gate_err.code(),
                                    socket_path.display(),
                                    uds_err.message
                                ),
                            ),
                            None => uds_err,
                        });
                }
            }
        }
        self.acquire_sender(socket_path).await.map(|s| (s, false))
    }

    fn pop_pooled_conn(&self, socket_path: &Path) -> Option<PooledUdsConn> {
        let mut entry = self.pool.get_mut(socket_path)?;
        entry.pop_front()
    }

    /// Dispatch a streaming or non-streaming Anthropic Messages request to `kin-kernel` over UDS.
    ///
    /// Strictly enforces `CragLicenseVerifier::check_slot` BEFORE touching the socket (fail-closed).
    pub async fn dispatch_messages(
        &self,
        vm: &VmRuntimeRecord,
        req: &CragDispatchRequest,
    ) -> Result<CragStreamResponse, GatewayError> {
        self.dispatch_messages_with_prompt_spec(vm, req, None, None)
            .await
    }

    /// Dispatch a streaming or non-streaming request to `kin-kernel` over UDS with optional
    /// CRAG 6.0.5 `prompt_spec` v1 (`#3053` / `#3057`) assembly. `body_caps` (when `Some`)
    /// rewrites `body` and attaches only the rolling-compat `crag_*` fields the target kernel
    /// accepts (see [`CragBodyCaps`]); `None` splices the raw body untouched.
    pub async fn dispatch_messages_with_prompt_spec(
        &self,
        vm: &VmRuntimeRecord,
        req: &CragDispatchRequest,
        prompt_spec: Option<&CragPromptSpec>,
        body_caps: Option<CragBodyCaps>,
    ) -> Result<CragStreamResponse, GatewayError> {
        let now_sec = req.now_sec.unwrap_or_else(current_unix_sec);
        // 1. Fail-closed CRAG license gate BEFORE any socket connect or token read.
        self.verify_license(vm, now_sec)?;

        let socket_path = self.resolve_socket_path(vm);
        let token = self.read_internal_token(vm, &socket_path)?;
        #[cfg(test)]
        if body_caps.is_some() && prompt_spec.is_some() {
            self.dom_reparse_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let payload = req.build_envelope_bytes_with_prompt_spec(prompt_spec, body_caps)?;

        let request_path = if req.request_path.is_empty() {
            DEFAULT_CRAG_MESSAGES_PATH
        } else {
            req.request_path.as_str()
        };

        let mut http_req_builder = Request::builder()
            .method(Method::POST)
            .uri(request_path)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload.len());

        if req.stream {
            http_req_builder = http_req_builder.header(TE, "trailers");
        }
        // The kernel needs the live limit before reading the JSON policy envelope.
        if let Some(limit) = self
            .fleet_store
            .routing()
            .kernel_request_limit(payload.len())
        {
            http_req_builder = http_req_builder.header(HEADER_MAX_REQUEST_BYTES, limit);
        }
        if let Some(gw_id) = req.gateway_request_id.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(val) = HeaderValue::from_str(gw_id) {
                http_req_builder = http_req_builder
                    .header(HeaderName::from_static(HEADER_GATEWAY_REQUEST_ID), val);
            }
        }
        if let Some(tid) = req.tenant_id.as_deref().filter(|s| !s.is_empty()) {
            if let Ok(val) = HeaderValue::from_str(tid) {
                http_req_builder =
                    http_req_builder.header(HeaderName::from_static(HEADER_TENANT_ID), val);
            }
        }
        if let Some(tok) = token.as_deref() {
            let val = HeaderValue::from_str(tok).map_err(|e| {
                GatewayError::Upstream(format!("invalid crag internal token header value: {e}"))
            })?;
            http_req_builder = http_req_builder
                .header(
                    HeaderName::from_static(HEADER_KIN_INTERNAL_TOKEN),
                    val.clone(),
                )
                .header(HeaderName::from_static(HEADER_INTERNAL_TOKEN), val);
            if self.config.send_bearer_auth {
                if let Ok(bearer) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    http_req_builder = http_req_builder.header(AUTHORIZATION, bearer);
                }
            }
        }

        let (mut sender, via_direct_gate) = self.acquire_vm_http1_sender(vm, &socket_path).await?;
        if via_direct_gate {
            http_req_builder = http_req_builder.header(CONNECTION, "close");
        }

        let http_req = http_req_builder
            .body(Full::new(payload))
            .map_err(|e| GatewayError::Upstream(format!("build crag uds request: {e}")))?;

        let first_byte_timeout = if req.first_byte_timeout_ms > 0 {
            Duration::from_millis(req.first_byte_timeout_ms)
        } else {
            self.config.first_byte_timeout
        };
        let idle_timeout = if req.stream_idle_timeout_ms > 0 {
            Duration::from_millis(req.stream_idle_timeout_ms)
        } else {
            self.config.stream_idle_timeout
        };

        let send_fut = sender.send_request(http_req);
        let resp = if first_byte_timeout.is_zero() {
            send_fut.await.map_err(|err| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::StreamReset,
                    format!("crag uds send_request failed: {err}"),
                )
            })?
        } else {
            match tokio::time::timeout(first_byte_timeout, send_fut).await {
                Ok(Ok(r)) => r,
                Ok(Err(err)) => {
                    return Err(UpstreamStreamError::new(
                        UpstreamTransportKind::StreamReset,
                        format!("crag uds send_request failed: {err}"),
                    )
                    .into());
                }
                Err(_) => {
                    return Err(UpstreamStreamError::new(
                        UpstreamTransportKind::Timeout,
                        format!(
                            "crag uds first-byte timeout after {}ms",
                            first_byte_timeout.as_millis()
                        ),
                    )
                    .into());
                }
            }
        };

        let (parts, incoming) = resp.into_parts();
        let body = CragBodyStream {
            incoming,
            idle_timeout,
            sender: (!via_direct_gate).then_some(sender),
            pool: Arc::clone(&self.pool),
            socket_path: socket_path.clone(),
            max_idle_per_socket: if via_direct_gate {
                0
            } else {
                self.config.max_idle_per_socket
            },
            trailers: None,
            finished: false,
        };

        Ok(CragStreamResponse {
            status: parts.status,
            headers: parts.headers,
            body,
            socket_path,
        })
    }

    /// Best-effort cancellation signal (`POST /internal/v1/cancel`) on downstream disconnect.
    pub async fn cancel_request(
        &self,
        vm: &VmRuntimeRecord,
        request_id: &str,
        session_id: Option<&str>,
    ) -> Result<StatusCode, GatewayError> {
        self.cancel_request_with_reason(vm, request_id, session_id, None)
            .await
    }

    /// Best-effort cancellation signal (`POST /internal/v1/cancel`) with an optional `reason`
    /// tag (e.g. `"output_limit"` when `ClientOutputLimiter` intentionally stops an upstream
    /// stream after satisfying `stop_sequences` or `max_tokens`).
    pub async fn cancel_request_with_reason(
        &self,
        vm: &VmRuntimeRecord,
        request_id: &str,
        session_id: Option<&str>,
        reason: Option<&str>,
    ) -> Result<StatusCode, GatewayError> {
        let socket_path = self.resolve_socket_path(vm);
        let token = self.read_internal_token(vm, &socket_path)?;
        let mut body_obj = serde_json::Map::new();
        body_obj.insert("request_id".to_owned(), serde_json::json!(request_id));
        body_obj.insert("session_id".to_owned(), serde_json::json!(session_id));
        if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
            body_obj.insert("reason".to_owned(), serde_json::json!(r));
        }
        let payload = serde_json::to_vec(&serde_json::Value::Object(body_obj))
            .map_err(|e| GatewayError::Upstream(format!("serialize cancel body: {e}")))?;

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(DEFAULT_CRAG_CANCEL_PATH)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload.len());
        if let Some(tok) = token.as_deref() {
            if let Ok(val) = HeaderValue::from_str(tok) {
                builder = builder
                    .header(
                        HeaderName::from_static(HEADER_KIN_INTERNAL_TOKEN),
                        val.clone(),
                    )
                    .header(HeaderName::from_static(HEADER_INTERNAL_TOKEN), val);
            }
        }

        let (mut sender, via_direct_gate) = self.acquire_vm_http1_sender(vm, &socket_path).await?;
        if via_direct_gate {
            builder = builder.header(CONNECTION, "close");
        }
        let http_req = builder
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| GatewayError::Upstream(format!("build crag cancel request: {e}")))?;
        let cancel_timeout = if reason == Some("output_limit") {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(3)
        };
        let resp = tokio::time::timeout(cancel_timeout, sender.send_request(http_req))
            .await
            .map_err(|_| {
                UpstreamStreamError::new(UpstreamTransportKind::Timeout, "crag cancel timeout")
            })?
            .map_err(|e| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::StreamReset,
                    format!("crag cancel send error: {e}"),
                )
            })?;
        let status = resp.status();
        let _ = resp.into_body().collect().await;
        if !via_direct_gate && self.config.max_idle_per_socket > 0 && sender.is_ready() {
            let mut entry = self.pool.entry(socket_path).or_default();
            if entry.len() < self.config.max_idle_per_socket {
                entry.push_back(PooledUdsConn {
                    sender,
                    last_used: Instant::now(),
                });
            }
        }
        Ok(status)
    }

    /// Hot-reload CRAG's active protocol spec over the slot's UDS socket
    /// (`POST /internal/v1/spec/reload` with `x-kin-internal-token` / `x-internal-token`).
    pub async fn reload_spec(
        &self,
        slot_id: &str,
        spec_path: Option<&Path>,
    ) -> Result<CragSpecReloadResponse, GatewayError> {
        let vm = self.fleet_store.get_vm(slot_id).ok_or_else(|| {
            GatewayError::Upstream(format!("crag slot '{slot_id}' not found in fleet snapshot"))
        })?;
        self.reload_spec_for_vm(&vm, spec_path).await
    }

    /// Hot-reload CRAG's active protocol spec for an already-resolved `VmRuntimeRecord`.
    pub async fn reload_spec_for_vm(
        &self,
        vm: &VmRuntimeRecord,
        spec_path: Option<&Path>,
    ) -> Result<CragSpecReloadResponse, GatewayError> {
        let payload = if let Some(path) = spec_path {
            let path_str = path.to_str().ok_or_else(|| {
                GatewayError::Upstream("crag spec reload path is not valid UTF-8".to_owned())
            })?;
            let trimmed = path_str.trim();
            if trimmed.is_empty()
                || trimmed.bytes().any(|b| b == 0 || b == b'\r' || b == b'\n')
                || path
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                return Err(GatewayError::Upstream(
                    "invalid crag spec reload path".to_owned(),
                ));
            }
            serde_json::to_vec(&serde_json::json!({ "path": trimmed }))
                .map_err(|e| GatewayError::Upstream(format!("serialize spec reload body: {e}")))?
        } else {
            b"{}".to_vec()
        };

        let socket_path = self.resolve_socket_path(vm);
        let token = self.read_internal_token(vm, &socket_path)?;

        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(DEFAULT_CRAG_SPEC_RELOAD_PATH)
            .header(HOST, "localhost")
            .header(CONTENT_TYPE, "application/json")
            .header(CONTENT_LENGTH, payload.len());
        if let Some(tok) = token.as_deref() {
            let val = HeaderValue::from_str(tok).map_err(|e| {
                GatewayError::Upstream(format!("invalid crag internal token header value: {e}"))
            })?;
            builder = builder
                .header(
                    HeaderName::from_static(HEADER_KIN_INTERNAL_TOKEN),
                    val.clone(),
                )
                .header(HeaderName::from_static(HEADER_INTERNAL_TOKEN), val);
            if self.config.send_bearer_auth {
                if let Ok(bearer) = HeaderValue::from_str(&format!("Bearer {tok}")) {
                    builder = builder.header(AUTHORIZATION, bearer);
                }
            }
        }

        let (mut sender, via_direct_gate) = self.acquire_vm_http1_sender(vm, &socket_path).await?;
        if via_direct_gate {
            builder = builder.header(CONNECTION, "close");
        }
        let http_req = builder
            .body(Full::new(Bytes::from(payload)))
            .map_err(|e| GatewayError::Upstream(format!("build crag spec reload request: {e}")))?;

        let resp = tokio::time::timeout(Duration::from_secs(5), sender.send_request(http_req))
            .await
            .map_err(|_| {
                UpstreamStreamError::new(UpstreamTransportKind::Timeout, "crag spec reload timeout")
            })?
            .map_err(|e| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::StreamReset,
                    format!("crag spec reload send error: {e}"),
                )
            })?;

        let status = resp.status();
        let body_bytes = tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
            .await
            .map_err(|_| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::Timeout,
                    "crag spec reload response body timeout",
                )
            })?
            .map_err(|e| {
                UpstreamStreamError::new(
                    UpstreamTransportKind::StreamReset,
                    format!("crag spec reload read error: {e}"),
                )
            })?
            .to_bytes();

        if !via_direct_gate && self.config.max_idle_per_socket > 0 && sender.is_ready() {
            let mut entry = self.pool.entry(socket_path).or_default();
            if entry.len() < self.config.max_idle_per_socket {
                entry.push_back(PooledUdsConn {
                    sender,
                    last_used: Instant::now(),
                });
            }
        }

        if !status.is_success() {
            return Err(GatewayError::Upstream(format!(
                "crag slot '{}' spec reload returned HTTP {}",
                vm.vm_id,
                status.as_u16()
            )));
        }

        serde_json::from_slice::<CragSpecReloadResponse>(&body_bytes).map_err(|e| {
            GatewayError::Upstream(format!(
                "crag slot '{}' spec reload returned invalid JSON: {e}",
                vm.vm_id
            ))
        })
    }
}

fn current_unix_sec() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req(body: &'static [u8]) -> CragDispatchRequest {
        CragDispatchRequest {
            request_id: CompactString::const_new("req-spec-1"),
            gateway_request_id: Some(CompactString::const_new("gw-spec-1")),
            tenant_id: None,
            request_path: DEFAULT_CRAG_MESSAGES_PATH.to_owned(),
            stream: true,
            delivery_mode: SseMode::Realtime,
            headers: BTreeMap::new(),
            raw_body_bytes: Bytes::from_static(body),
            fallback_body_json: None,
            queue_wait_ms: 0,
            first_byte_timeout_ms: 5_000,
            stream_idle_timeout_ms: 5_000,
            native_handoff_v1: false,
            provider_result_v2: true,
            cache_ttl: None,
            preserve_cache_breakpoints: None,
            virtual_cwd: None,
            caller_cwd: None,
            first_user_prefix: None,
            slot_switched: None,
            is_tool_continuation: None,
            builtin_task_kind: None,
            compaction_trigger: None,
            now_sec: Some(1_770_000_000),
        }
    }

    /// vm2api#4806: the client `# Memory` dir survives `sanitized()` whether or not the
    /// environment section is enabled (`# Memory` is not part of it), and an internal path is
    /// dropped like an internal `cwd`.
    #[test]
    fn crag_4806_environment_spec_keeps_valid_memory_dir_regardless_of_enabled() {
        let mem = concat!(
            "/",
            "Users",
            "/localuser/.claude/projects/-Users-localuser-demo/memory"
        );
        for enabled in [true, false] {
            let spec = CragEnvironmentSectionSpec {
                enabled,
                memory_dir: Some(mem.to_owned()),
                ..Default::default()
            };
            assert_eq!(
                spec.sanitized().memory_dir.as_deref(),
                Some(mem),
                "{enabled}"
            );
            let internal = CragEnvironmentSectionSpec {
                enabled,
                memory_dir: Some("/run/kin/work/.claude/projects/-x/memory".to_owned()),
                ..Default::default()
            };
            assert_eq!(internal.sanitized().memory_dir, None, "{enabled}");
        }
    }

    #[test]
    fn crag_605_environment_master_switch_stays_independent_of_sub_switches() {
        // Master `enabled: true` with ALL sub-switches `false` MUST stay `enabled: true` (no collapsing).
        let env_base_only = CragEnvironmentSectionSpec {
            slot_defaults: Vec::new(),
            enabled: true,
            instructions: false,
            timezone: false,
            locale: false,
            model_extra: false,
            timezone_value: Some("Asia/Shanghai".to_owned()),
            locale_value: Some("zh_CN.UTF-8".to_owned()),
            cwd: None,
            memory_dir: None,
        };
        let sanitized = env_base_only.sanitized();
        assert!(sanitized.enabled);
        assert!(!sanitized.instructions);
        assert!(!sanitized.timezone);
        assert!(!sanitized.locale);
        assert!(!sanitized.model_extra);
        assert!(sanitized.timezone_value.is_none());
        assert!(sanitized.locale_value.is_none());

        // Master `enabled: false` suppresses all wire sub-switches cleanly.
        let env_disabled = CragEnvironmentSectionSpec {
            slot_defaults: Vec::new(),
            enabled: false,
            instructions: true,
            timezone: true,
            locale: true,
            model_extra: true,
            timezone_value: Some("UTC".to_owned()),
            locale_value: Some("en_US.UTF-8".to_owned()),
            cwd: None,
            memory_dir: None,
        };
        let sanitized_off = env_disabled.sanitized();
        assert!(!sanitized_off.enabled);
        assert!(!sanitized_off.instructions);
        assert!(!sanitized_off.timezone);
        assert!(!sanitized_off.locale);
        assert!(!sanitized_off.model_extra);
        assert!(sanitized_off.timezone_value.is_none());
        assert!(sanitized_off.locale_value.is_none());
    }

    #[test]
    fn crag_605_envelope_prompt_spec_and_caller_system_assembly() {
        let req = sample_req(
            br#"{"model":"claude-sonnet-4-6","system":[{"type":"text","text":"stale"}],"messages":[{"role":"user","content":"hi"}]}"#,
        );

        // 1. Backwards-compatible envelope omits `prompt_spec` and keeps `body.system` verbatim.
        let legacy_bytes = req.build_envelope_bytes().unwrap();
        let legacy_json: serde_json::Value = serde_json::from_slice(&legacy_bytes).unwrap();
        assert!(legacy_json.get("prompt_spec").is_none());
        assert_eq!(legacy_json["body"]["system"][0]["text"], "stale");

        // 2. Fixed official `official_full` attaches `prompt_spec`, `crag_prompt_spec`, `crag_env`,
        //    `crag_persona_preset`, and deletes `body.system` under `caller_system.policy == "replace"`.
        let fixed_spec = CragPromptSpec::fixed_official(
            CragPromptSpecMode::OfficialFull,
            CragPromptSectionsSpec {
                core_prompt: true,
                behavior_guidance: true,
                environment: CragEnvironmentSectionSpec {
                    slot_defaults: Vec::new(),
                    enabled: true,
                    instructions: false,
                    timezone: true,
                    locale: false,
                    model_extra: true,
                    timezone_value: Some("America/New_York".to_owned()),
                    locale_value: Some("fr_FR.UTF-8".to_owned()),
                    cwd: None,
                    memory_dir: None,
                },
            },
        );
        let bytes = req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_spec), Some(CragBodyCaps::ALL))
            .unwrap();
        let env: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(env["prompt_spec"]["version"], 1);
        assert_eq!(env["prompt_spec"]["mode"], "official_full");
        assert_eq!(env["prompt_spec"]["caller_system"]["policy"], "replace");
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["enabled"],
            true
        );
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["instructions"],
            false
        );
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["timezone"],
            true
        );
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["locale"],
            false
        );
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["model_extra"],
            true
        );
        assert_eq!(
            env["prompt_spec"]["sections"]["environment"]["timezone_value"],
            "America/New_York"
        );
        assert!(env["prompt_spec"]["sections"]["environment"]["locale_value"].is_null());
        assert!(env["body"].get("system").is_none());
        assert_eq!(env["body"]["crag_persona_preset"], "official_full");
        assert_eq!(
            env["body"]["crag_prompt_spec"]["caller_system"]["policy"],
            "replace"
        );
        assert_eq!(env["body"]["crag_env"]["timezone"], "America/New_York");
        assert!(env["body"]["crag_env"].get("locale").is_none());
        assert_eq!(env["body"]["crag_env"]["inject_if_missing"], true);

        // 3. Passthrough preserves `body.system`, sets `passthrough: true`, and emits no `crag_env`.
        let pt_spec = CragPromptSpec::passthrough(CragPromptSpecMode::OfficialFull);
        let pt_bytes = req
            .build_envelope_bytes_with_prompt_spec(Some(&pt_spec), Some(CragBodyCaps::ALL))
            .unwrap();
        let pt_env: serde_json::Value = serde_json::from_slice(&pt_bytes).unwrap();
        assert_eq!(pt_env["body"]["system"][0]["text"], "stale");
        assert_eq!(pt_env["body"]["crag_prompt_spec"]["passthrough"], true);
        assert_eq!(
            pt_env["body"]["crag_prompt_spec"]["caller_system"]["policy"],
            "preserve"
        );
        assert!(pt_env["body"].get("crag_env").is_none());
        assert!(pt_env["body"].get("crag_persona_preset").is_none());

        // 4. Zero mode preserves `body.system` and sets `crag_persona_preset == "zero"`.
        let zero_spec = CragPromptSpec::zero(None);
        let zero_bytes = req
            .build_envelope_bytes_with_prompt_spec(Some(&zero_spec), Some(CragBodyCaps::ALL))
            .unwrap();
        let zero_env: serde_json::Value = serde_json::from_slice(&zero_bytes).unwrap();
        assert_eq!(zero_env["body"]["system"][0]["text"], "stale");
        assert_eq!(zero_env["body"]["crag_persona_preset"], "zero");
        assert_eq!(
            zero_env["body"]["crag_prompt_spec"]["identity"]["in_billing"],
            true
        );
        assert_eq!(
            zero_env["body"]["crag_prompt_spec"]["caller_system"]["policy"],
            "preserve"
        );
    }

    #[tokio::test]
    async fn crag_uds_direct_gate_tls13_and_backoff_fallback_to_local_uds() {
        use crate::cluster_direct::ClusterDirectLinkConfig;
        use crate::cluster_direct::tests::{build_mock_gate_acceptor, make_mock_gate_tls_identity};
        use gateway_store::{ApiEndpointRecord, RoutingSnapshot, StoreError};
        use http::Response;
        use hyper::server::conn::http1 as srv_http1;
        use hyper::service::service_fn;
        use std::convert::Infallible;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, UnixListener};

        struct DummyFleet(Arc<str>);
        impl FleetSnapshotStore for DummyFleet {
            fn routing(&self) -> Arc<RoutingSnapshot> {
                Arc::new(RoutingSnapshot {
                    raw: serde_json::json!({"failover":{"max_request_mib":128}}),
                    ..Default::default()
                })
            }
            fn get_vm(&self, _vm_id: &str) -> Option<Arc<VmRuntimeRecord>> {
                None
            }
            fn list_vms(&self) -> Vec<Arc<VmRuntimeRecord>> {
                vec![]
            }
            fn get_api_endpoint(&self, _id: &str) -> Option<Arc<ApiEndpointRecord>> {
                None
            }
            fn read_token_cached(&self, _path: &Path) -> Result<Arc<str>, StoreError> {
                Ok(Arc::clone(&self.0))
            }
        }

        struct AllowLicense;
        impl CragLicenseVerifier for AllowLicense {
            fn check_slot(
                &self,
                _root: &Path,
                _vm: &VmRuntimeRecord,
                _now_sec: i64,
            ) -> CragLicenseVerdict {
                CragLicenseVerdict::Allowed
            }
        }

        let (cert, key, pin) = make_mock_gate_tls_identity(7001);
        let acceptor = build_mock_gate_acceptor(cert, key);
        let tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gate_addr = tcp_listener.local_addr().unwrap();
        let gate_hits = Arc::new(AtomicUsize::new(0));
        let uds_hits = Arc::new(AtomicUsize::new(0));

        let srv_gate_hits = Arc::clone(&gate_hits);
        let gate_tok = "g".repeat(64);
        let srv_gate_tok = gate_tok.clone();
        let gate_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = tcp_listener.accept().await {
                let acc = acceptor.clone();
                let hits = Arc::clone(&srv_gate_hits);
                let expected = srv_gate_tok.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut line = Vec::new();
                    let mut b = [0u8; 1];
                    while tls.read(&mut b).await.unwrap_or(0) == 1 {
                        line.push(b[0]);
                        if b[0] == b'\n' {
                            break;
                        }
                    }
                    let parts: Vec<&str> = std::str::from_utf8(&line)
                        .unwrap_or("")
                        .split_whitespace()
                        .collect();
                    if parts.len() != 4 || parts[0] != "KSG1" || parts[1] != expected {
                        let _ = tls.write_all(b"ERR auth\n").await;
                        return;
                    }
                    hits.fetch_add(1, Ordering::SeqCst);
                    let _ = tls.write_all(b"OK\n").await;
                    let _ = tls.flush().await;
                    let svc = service_fn(|req: Request<Incoming>| async move {
                        assert_eq!(req.headers()[HEADER_MAX_REQUEST_BYTES], "134217728");
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-via-transport", "direct-gate-tls13")
                                .body(Full::new(Bytes::from_static(
                                    b"data: {\"ok\":\"gate\"}\n\n",
                                )))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(tls), svc)
                        .await;
                });
            }
        });

        let uds_path =
            std::env::temp_dir().join(format!("crag-fallback-{}.sock", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&uds_path);
        let uds_listener = UnixListener::bind(&uds_path).unwrap();
        let srv_uds_hits = Arc::clone(&uds_hits);
        let uds_task = tokio::spawn(async move {
            while let Ok((stream, _)) = uds_listener.accept().await {
                let hits = Arc::clone(&srv_uds_hits);
                tokio::spawn(async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    let svc = service_fn(|_req: Request<Incoming>| async move {
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header("x-via-transport", "fallback-local-uds")
                                .body(Full::new(Bytes::from_static(b"data: {\"ok\":\"uds\"}\n\n")))
                                .unwrap(),
                        )
                    });
                    let _ = srv_http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });

        let project_root = std::env::temp_dir().join(format!("crag-proj-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(project_root.join("vms")).unwrap();
        std::fs::write(
            project_root.join("vms").join("vm-remote-1.json"),
            r#"{"id":"vm-remote-1","node_id":"node-west"}"#,
        )
        .unwrap();

        let dialer = Arc::new(ClusterDirectDialer::new());
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-west"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: gate_tok,
            cert_sha256: pin.clone(),
        });

        let client = CragUdsClient::new(
            project_root.clone(),
            Arc::new(DummyFleet(Arc::from("internal-slot-tok"))),
            Arc::new(AllowLicense),
        )
        .with_direct_dialer(Arc::clone(&dialer));

        let remote_vm = VmRuntimeRecord {
            vm_id: CompactString::const_new("vm-remote-1"),
            node_key: CompactString::const_new("claude_vm:vm-remote-1"),
            kernel_socket: Some(uds_path.clone()),
            worker_token_file: Some(PathBuf::from("/virtual/tok")),
            ..Default::default()
        };

        // 1. Remote slot with healthy direct link goes straight over TLS 1.3 gate (0 local UDS hits).
        let mut resp = client
            .dispatch_messages(&remote_vm, &sample_req(br#"{"model":"claude-sonnet-4-6"}"#))
            .await
            .expect("direct gate dispatch should succeed");
        assert_eq!(
            resp.headers.get("x-via-transport").unwrap(),
            "direct-gate-tls13"
        );
        let body = resp.body.collect_bounded(4096).await.unwrap();
        assert!(std::str::from_utf8(&body).unwrap().contains("\"gate\""));
        assert_eq!(gate_hits.load(Ordering::SeqCst), 1);
        assert_eq!(uds_hits.load(Ordering::SeqCst), 0);
        // One-shot TLS gate stream must NOT enter the local UDS pool.
        assert_eq!(client.pooled_idle_connections(&uds_path), 0);

        // 2. Rotate link config to a bad token -> gate returns `ERR auth`, enters 30s backoff,
        //    and seamlessly falls back to local UDS (`SocketRelay`).
        dialer.upsert_link(ClusterDirectLinkConfig {
            node_id: CompactString::const_new("node-west"),
            address: gate_addr.ip().to_string(),
            port: gate_addr.port(),
            token: "z".repeat(64),
            cert_sha256: pin,
        });
        let mut resp_fb = client
            .dispatch_messages(&remote_vm, &sample_req(br#"{"model":"claude-sonnet-4-6"}"#))
            .await
            .expect("fallback UDS dispatch should succeed");
        assert_eq!(
            resp_fb.headers.get("x-via-transport").unwrap(),
            "fallback-local-uds"
        );
        let _ = resp_fb.body.collect_bounded(4096).await.unwrap();
        assert!(dialer.is_in_backoff("node-west", crate::cluster_direct::current_unix_ms()));
        assert_eq!(uds_hits.load(Ordering::SeqCst), 1);

        gate_task.abort();
        uds_task.abort();
        let _ = std::fs::remove_file(&uds_path);
        let _ = std::fs::remove_dir_all(&project_root);
    }

    #[test]
    fn crag_prompt_spec_zero_uses_valid_angle_or_bare_never_kv_and_count_tokens_delegates_system() {
        let zero = CragPromptSpec::zero(None);
        assert_eq!(zero.mode, CragPromptSpecMode::Zero);
        assert_eq!(zero.identity.billing_key.as_deref(), Some("prompt"));
        assert_eq!(zero.identity.billing_format.as_deref(), Some("angle"));

        // `sanitized()` MUST coerce stray `"kv"` to valid `"angle"`, while keeping `"bare"`.
        let mut bad_zero = zero.clone();
        bad_zero.identity.billing_format = Some("kv".to_owned());
        assert_eq!(
            bad_zero.sanitized().identity.billing_format.as_deref(),
            Some("angle")
        );
        let mut bare_zero = zero.clone();
        bare_zero.identity.billing_format = Some("bare".to_owned());
        assert_eq!(
            bare_zero.sanitized().identity.billing_format.as_deref(),
            Some("bare")
        );

        // `build_crag_request_envelope`:
        // 1. Stage 3 CRAG count_tokens delegation: `count_tokens` under `Replace` removes
        //    `body.system` so CRAG owns locked-version system assembly via `prompt_spec` +
        //    `builtin_task_kind` instead of vm2api emitting hardcoded CC version blocks.
        let fixed_c1 = CragPromptSpec::fixed_official(
            CragPromptSpecMode::Official,
            CragPromptSectionsSpec::default(),
        );
        let raw_body = br#"{"model":"claude-sonnet-5-5","system":[{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."},{"type":"text","text":"Custom rule"}],"messages":[{"role":"user","content":"hi"}]}"#;
        let mut ct_req = sample_req(raw_body);
        ct_req.request_path = DEFAULT_CRAG_COUNT_TOKENS_PATH.to_owned();
        let ct_env = ct_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_c1), Some(CragBodyCaps::ALL))
            .unwrap();
        let ct_json: serde_json::Value = serde_json::from_slice(&ct_env).unwrap();
        assert!(
            ct_json["body"].get("system").is_none(),
            "count_tokens under Replace MUST delegate system assembly to CRAG (body.system omitted)"
        );
        assert_eq!(ct_json["prompt_spec"]["caller_system"]["policy"], "replace");

        // 2. Normal `/v1/messages` with `Replace` removes `body.system` (delegated to CRAG).
        let msg_req = sample_req(raw_body);
        let msg_env = msg_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_c1), Some(CragBodyCaps::ALL))
            .unwrap();
        let msg_json: serde_json::Value = serde_json::from_slice(&msg_env).unwrap();
        assert!(msg_json["body"].get("system").is_none());

        // 3. `Zero` with `Preserve` strips official boilerplate from `body.system` while keeping custom text.
        let zero_env = msg_req
            .build_envelope_bytes_with_prompt_spec(Some(&zero), Some(CragBodyCaps::ALL))
            .unwrap();
        let zero_json: serde_json::Value = serde_json::from_slice(&zero_env).unwrap();
        let zero_sys = zero_json["body"]["system"].as_array().unwrap();
        assert_eq!(zero_sys.len(), 1);
        assert_eq!(zero_sys[0]["text"], "Custom rule");
    }

    #[test]
    fn crag_400k_raw_splice_fast_path_eliminates_dom_reparse_and_matches_legacy_semantics() {
        #[derive(Serialize)]
        struct TypedStubPayload<'a> {
            model: &'a str,
            messages: Vec<serde_json::Value>,
            #[serde(skip_serializing_if = "Option::is_none")]
            system: Option<Vec<serde_json::Value>>,
            max_tokens: u32,
            stream: bool,
        }

        // 1. Raw byte-identity proof: `\u0041` inside `raw_body_bytes` would be rewritten to `A`
        //    if `serde_json::from_slice::<Value>` + `to_writer` ever ran on `raw_body_bytes`.
        reset_thread_dom_reparse_count();
        let raw_with_escape =
            br#"{"model":"claude-sonnet-5-5","messages":[{"role":"user","content":"probe-\u0041"}],"max_tokens":1024,"stream":true}"#;
        let escape_req = sample_req(raw_with_escape);
        let fixed_spec = CragPromptSpec::fixed_official(
            CragPromptSpecMode::OfficialFull,
            CragPromptSectionsSpec {
                core_prompt: true,
                behavior_guidance: true,
                environment: CragEnvironmentSectionSpec {
                    slot_defaults: Vec::new(),
                    enabled: true,
                    instructions: false,
                    timezone: true,
                    locale: false,
                    model_extra: true,
                    timezone_value: Some("America/New_York".to_owned()),
                    locale_value: None,
                    cwd: None,
                    memory_dir: None,
                },
            },
        )
        .sanitized();
        let fast_escape_bytes = escape_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_spec), None)
            .unwrap();
        assert_eq!(thread_dom_reparse_count(), 0);
        assert!(
            std::str::from_utf8(&fast_escape_bytes)
                .unwrap()
                .contains(r#"probe-\u0041"#),
            "fast raw-splice path MUST NOT parse/unescape raw_body_bytes via serde_json::Value"
        );

        // 2. 400K (~1.6 MiB) single-pass `serialize_crag_body_once_with_rolling_compat` +
        //    `attach_to_body_as_crag_prompt_spec = false` matches legacy `true` semantics 100%
        //    with ZERO secondary JSON DOM deserializations.
        let big_chunk = "x".repeat(32_768);
        let messages_400k: Vec<serde_json::Value> = (0..52)
            .map(|i| {
                serde_json::json!({
                    "role": if i % 2 == 0 { "user" } else { "assistant" },
                    "content": [{"type": "text", "text": format!("turn-{i}:{big_chunk}")}],
                })
            })
            .collect();

        // 2a. `OfficialFull` (`Replace`): `system` already `None` in typed struct.
        reset_thread_dom_reparse_count();
        let slim_payload = TypedStubPayload {
            model: "claude-sonnet-5-5",
            messages: messages_400k.clone(),
            system: None,
            max_tokens: 64_000,
            stream: true,
        };
        let slim_body_bytes = serialize_crag_body_once_with_rolling_compat(
            &slim_payload,
            Some(&fixed_spec),
            CragBodyCaps::ALL,
        )
        .unwrap();
        assert!(
            slim_body_bytes.len() > 1_600_000,
            "expected >1.6 MiB (~400K tokens) payload, got {}",
            slim_body_bytes.len()
        );
        let mut fast_req = sample_req(b"{}");
        fast_req.raw_body_bytes = slim_body_bytes;
        let fast_env_bytes = fast_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_spec), None)
            .unwrap();
        assert_eq!(
            thread_dom_reparse_count(),
            0,
            "400K fast path must perform 0 secondary DOM deserializations"
        );

        let legacy_payload = TypedStubPayload {
            model: "claude-sonnet-5-5",
            messages: messages_400k,
            system: Some(vec![
                serde_json::json!({"type": "text", "text": "wasted-boilerplate"}),
            ]),
            max_tokens: 64_000,
            stream: true,
        };
        let mut legacy_req = sample_req(b"{}");
        legacy_req.raw_body_bytes = Bytes::from(serde_json::to_vec(&legacy_payload).unwrap());
        let legacy_env_bytes = legacy_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_spec), Some(CragBodyCaps::ALL))
            .unwrap();
        assert_eq!(thread_dom_reparse_count(), 1);

        let fast_val: serde_json::Value = serde_json::from_slice(&fast_env_bytes).unwrap();
        let legacy_val: serde_json::Value = serde_json::from_slice(&legacy_env_bytes).unwrap();
        assert_eq!(fast_val, legacy_val);

        // 3. Top-level V6 control overrides (`cache_ttl`, `preserve_cache_breakpoints`,
        //    `virtual_cwd` / `caller_cwd`, `first_user_prefix`, `slot_switched`,
        //    `is_tool_continuation`) serialize cleanly with 0 DOM reparses.
        let mut ctrl_req = sample_req(raw_with_escape);
        ctrl_req.cache_ttl = Some("1h".to_owned());
        ctrl_req.preserve_cache_breakpoints = Some(true);
        ctrl_req.virtual_cwd = Some("/home/slot/proj".to_owned());
        ctrl_req.first_user_prefix = Some("Inspect repo layout".to_owned());
        ctrl_req.slot_switched = Some(true);
        ctrl_req.is_tool_continuation = Some(true);
        reset_thread_dom_reparse_count();
        let ctrl_bytes = ctrl_req
            .build_envelope_bytes_with_prompt_spec(Some(&fixed_spec), None)
            .unwrap();
        assert_eq!(thread_dom_reparse_count(), 0);
        let ctrl_val: serde_json::Value = serde_json::from_slice(&ctrl_bytes).unwrap();
        assert_eq!(ctrl_val["cache_ttl"], "1h");
        assert_eq!(ctrl_val["preserve_cache_breakpoints"], true);
        assert_eq!(ctrl_val["virtual_cwd"], "/home/slot/proj");
        assert_eq!(ctrl_val["caller_cwd"], "/home/slot/proj");
        assert_eq!(ctrl_val["first_user_prefix"], "Inspect repo layout");
        assert_eq!(ctrl_val["slot_switched"], true);
        assert_eq!(ctrl_val["is_tool_continuation"], true);
    }

    #[test]
    fn rolling_compat_crag_body_fields_are_gated_by_kernel_caps_on_both_serialization_paths() {
        let env_sections = CragPromptSectionsSpec {
            core_prompt: true,
            behavior_guidance: true,
            environment: CragEnvironmentSectionSpec {
                enabled: true,
                timezone: true,
                timezone_value: Some("Asia/Shanghai".to_owned()),
                ..Default::default()
            },
        };
        let official =
            CragPromptSpec::fixed_official(CragPromptSpecMode::Official, env_sections.clone());
        let official_full =
            CragPromptSpec::fixed_official(CragPromptSpecMode::OfficialFull, env_sections);
        let zero = CragPromptSpec::zero(None);
        let none = CragBodyCaps::default();
        let headless_only = CragBodyCaps {
            headless_bridge: true,
            prompt_spec_v1: false,
        };
        let crag_keys = |body: &serde_json::Value| -> Vec<&'static str> {
            CRAG_ROLLING_COMPAT_BODY_KEYS
                .into_iter()
                .filter(|k| body.get(*k).is_some())
                .collect()
        };
        // Caller-forged `crag_*` keys in the raw body (failover DOM path) must never survive.
        let forged: &'static [u8] = br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}],"crag_persona_preset":"zero","crag_prompt_spec":{"version":1},"crag_prompt_version":"x","crag_env":{"timezone":"UTC"}}"#;

        // (spec, caps) -> expected body keys, identical for the single-pass and DOM paths.
        let cases: [(&CragPromptSpec, CragBodyCaps, &[&str]); 9] = [
            // wrap / shm / cc / unknown kernels: nothing.
            (&official_full, none, &[]),
            (&zero, none, &[]),
            // legacy CRAG with `headless_claude_bridge_v1` only: zero / official_full preset +
            // env, never `crag_prompt_spec`, never an `official` / `custom` preset.
            (
                &official_full,
                headless_only,
                &["crag_persona_preset", "crag_env"],
            ),
            (&zero, headless_only, &["crag_persona_preset"]),
            (&official, headless_only, &["crag_env"]),
            // CRAG 6.0.x (`headless_claude_bridge_v1` + `prompt_spec_v1`): everything.
            (
                &official_full,
                CragBodyCaps::ALL,
                &["crag_persona_preset", "crag_prompt_spec", "crag_env"],
            ),
            (
                &official,
                CragBodyCaps::ALL,
                &["crag_persona_preset", "crag_prompt_spec", "crag_env"],
            ),
            (
                &zero,
                CragBodyCaps::ALL,
                &["crag_persona_preset", "crag_prompt_spec"],
            ),
            // `prompt_spec_v1` without the headless bridge: spec only.
            (
                &official_full,
                CragBodyCaps {
                    headless_bridge: false,
                    prompt_spec_v1: true,
                },
                &["crag_prompt_spec"],
            ),
        ];
        #[derive(Serialize)]
        struct Stub<'a> {
            model: &'a str,
            stream: bool,
        }
        for (spec, caps, expected) in cases {
            let single = serialize_crag_body_once_with_rolling_compat(
                &Stub {
                    model: "claude-sonnet-4-6",
                    stream: true,
                },
                Some(spec),
                caps,
            )
            .unwrap();
            let single: serde_json::Value = serde_json::from_slice(&single).unwrap();
            assert_eq!(
                crag_keys(&single),
                expected,
                "single-pass {caps:?} {:?}",
                spec.mode
            );
            assert_eq!(single["model"], "claude-sonnet-4-6");

            let env: serde_json::Value = serde_json::from_slice(
                &sample_req(forged)
                    .build_envelope_bytes_with_prompt_spec(Some(spec), Some(caps))
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                crag_keys(&env["body"]),
                expected,
                "dom {caps:?} {:?}",
                spec.mode
            );
            // The top-level envelope `prompt_spec` (read by `bin/kin-kernel`) is always kept.
            assert_eq!(env["prompt_spec"]["mode"], spec.mode.as_str());
            if expected.contains(&"crag_persona_preset") {
                assert_eq!(env["body"]["crag_persona_preset"], spec.mode.as_str());
            }
            if expected.contains(&"crag_prompt_spec") {
                assert_eq!(env["body"]["crag_prompt_spec"], env["prompt_spec"]);
            }
        }
    }

    #[test]
    fn strip_official_boilerplate_from_body_system_carries_cache_control_backward() {
        // 1. Dropped boilerplate block with `cache_control` carries it backward onto the last
        //    kept system block (stripping `scope: "global"`).
        let mut body = serde_json::json!({
            "system": [
                { "type": "text", "text": "Custom project rules." },
                {
                    "type": "text",
                    "text": "<total_tokens>14649768 tokens left</total_tokens>",
                    "cache_control": { "type": "ephemeral", "ttl": "1h", "scope": "global" }
                }
            ]
        });
        strip_official_boilerplate_from_body_system(body.as_object_mut().unwrap());
        let sys = body["system"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], "Custom project rules.");
        assert_eq!(
            sys[0]["cache_control"],
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );

        // 2. Existing `cache_control` on the previous kept block is preserved (never overwritten).
        let mut body_existing = serde_json::json!({
            "system": [
                {
                    "type": "text",
                    "text": "Custom project rules.",
                    "cache_control": { "type": "ephemeral", "ttl": "5m" }
                },
                {
                    "type": "text",
                    "text": "<total_tokens>100 tokens left</total_tokens>",
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }
            ]
        });
        strip_official_boilerplate_from_body_system(body_existing.as_object_mut().unwrap());
        let sys2 = body_existing["system"].as_array().unwrap();
        assert_eq!(sys2.len(), 1);
        assert_eq!(
            sys2[0]["cache_control"],
            serde_json::json!({ "type": "ephemeral", "ttl": "5m" })
        );
    }

    #[test]
    fn crag_dispatch_envelope_forwards_validated_compaction_trigger_only_on_compact_tasks() {
        let mut req = sample_req(br#"{"model":"claude-opus-5-5","messages":[]}"#);
        req.builtin_task_kind = Some("compact".to_owned());
        req.compaction_trigger = Some(" manual ".to_owned());
        let env_manual: serde_json::Value =
            serde_json::from_slice(&req.build_envelope_bytes().unwrap()).unwrap();
        assert_eq!(env_manual["builtin_task_kind"], "compact");
        assert_eq!(env_manual["compaction_trigger"], "manual");

        // Invalid trigger values are dropped even on compact tasks.
        req.compaction_trigger = Some("bogus".to_owned());
        let env_invalid: serde_json::Value =
            serde_json::from_slice(&req.build_envelope_bytes().unwrap()).unwrap();
        assert_eq!(env_invalid["builtin_task_kind"], "compact");
        assert!(env_invalid.get("compaction_trigger").is_none());

        // Non-compact tasks must never emit `compaction_trigger`.
        req.builtin_task_kind = Some("title".to_owned());
        req.compaction_trigger = Some("auto".to_owned());
        let env_title: serde_json::Value =
            serde_json::from_slice(&req.build_envelope_bytes().unwrap()).unwrap();
        assert_eq!(env_title["builtin_task_kind"], "title");
        assert!(env_title.get("compaction_trigger").is_none());

        req.builtin_task_kind = None;
        req.compaction_trigger = Some("true".to_owned());
        let env_main: serde_json::Value =
            serde_json::from_slice(&req.build_envelope_bytes().unwrap()).unwrap();
        assert!(env_main.get("builtin_task_kind").is_none());
        assert!(env_main.get("compaction_trigger").is_none());
    }
}
