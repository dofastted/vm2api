//! Official Google AI Plan (`pi` protocol / Google Interactions `:createPerUserQuota`)
//! configuration, 4-model catalog, thinking-level clamping, stateless Interactions API
//! [`PlatformBuilder`] (`GoogleInteractionsBuilder`), symmetric SSE decoder
//! (`GoogleInteractionsUpstreamEventDecoder`), native Interactions payload rewriter, and
//! official error classifier (`classify_google_interactions_error`).
//!
//! Aligned 1:1 with `earendil-works/pi#12614` (`google-interactions.ts`,
//! `google-interactions-errors.ts`, `catalog/providers/google-ai-plan.ts`).

use crate::{BuildError, DecodeError, OutboundRequest, PlatformBuilder, UpstreamEventDecoder};
use compact_str::CompactString;
use gateway_ir::{
    AttemptDraft, CanonicalStreamError, DirectivePos, FlatBlock, FlatRole, FlatStopReason,
    FlatStreamEvent, FlatUsage, MediaKind, MediaSource, ReminderWrapper, SlotContext, ThinkingMode,
    ToolChoice, VendorProto, VendorSignature,
};
use http::HeaderMap;
use http::header::{ACCEPT, CONTENT_TYPE, HeaderName, HeaderValue, USER_AGENT};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;
use url::Url;

/// Default Interactions API base URL (official Google AI Ultra plan partner endpoint).
pub const DEFAULT_GOOGLE_AI_PLAN_BASE_URL: &str =
    "https://generativelanguage.googleapis.com/v1beta";
/// Interactions API endpoint suffix appended to `base_url`.
pub const INTERACTIONS_CREATE_PATH: &str = "/interactions:createPerUserQuota";
/// Google OAuth 2.0 authorization endpoint.
pub const GOOGLE_OAUTH_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
/// Google OAuth 2.0 token endpoint (used for both authorization_code exchange and DPoP refresh).
pub const GOOGLE_OAUTH_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
/// Required OAuth scope for Google AI Ultra plan per-user quota access.
pub const GOOGLE_AI_PLAN_PER_USER_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";
/// Full space-delimited OAuth scopes requested during Google AI Plan login.
pub const GOOGLE_AI_PLAN_OAUTH_SCOPES: &str =
    "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota";
/// Environment variable for injecting a default Google AI Plan OAuth client ID at runtime.
pub const ENV_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID: &str = "VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID";
/// Environment variable for injecting a default Google AI Plan OAuth client secret at runtime.
pub const ENV_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET: &str =
    "VM2API_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET";
/// Default client identity User-Agent (`<app>/<version>`).
pub const DEFAULT_GOOGLE_AI_PLAN_USER_AGENT: &str = "pi/0.68.0";
/// Mask sentinel for `oauth_client_secret` in public API responses and patch preservation.
pub const GOOGLE_AI_PLAN_SECRET_MASK: &str = "********";
/// Google Interactions API max serialized request body size (100 MiB).
pub const MAX_INTERACTIONS_BODY_BYTES: usize = 100 * 1024 * 1024;
/// Google Interactions API max inline images per request.
pub const MAX_INTERACTIONS_IMAGES: usize = 3_600;
/// Google-documented sentinel thought signature for replaying unsigned tool calls (e.g. cross-model switch).
pub const SKIP_THOUGHT_SIGNATURE_VALIDATOR: &str = "skip_thought_signature_validator";

/// Same as `routing.gemini.pool.first_byte_timeout_ms` (180s): both bound the wait for the
/// first upstream byte of one Gemini turn.
pub const DEFAULT_HEADER_TIMEOUT_MS: u64 = 180_000;
/// Pre-180s default kept only for docs/history; no longer treated as unset.
pub const MIN_HEADER_TIMEOUT_MS: u64 = 5_000;
pub const MAX_HEADER_TIMEOUT_MS: u64 = 600_000;

pub const DEFAULT_STREAM_IDLE_TIMEOUT_MS: u64 = 180_000;
pub const MIN_STREAM_IDLE_TIMEOUT_MS: u64 = 10_000;
pub const MAX_STREAM_IDLE_TIMEOUT_MS: u64 = 3_600_000;

pub const DEFAULT_OAUTH_TIMEOUT_MS: u64 = 600_000;
pub const MIN_OAUTH_TIMEOUT_MS: u64 = 30_000;
pub const MAX_OAUTH_TIMEOUT_MS: u64 = 900_000;

const PLANS_URL: &str = "https://one.google.com/ai";
const SIGN_IN_AGAIN_HINT: &str = "Run /login to sign in again.";

/// Forbidden custom header names that could corrupt OAuth/DPoP/HTTP framing.
const FORBIDDEN_CUSTOM_HEADERS: &[&str] = &[
    "authorization",
    "dpop",
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "upgrade",
    "accept-encoding",
];

static DAILY_MESSAGE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)reached today's .*? limit").unwrap());
static PER_DAY_MESSAGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)rate limit exceeded(?: for model \S+)? \(limit: (\d+) (?:tokens|requests) per day\)",
    )
    .unwrap()
});
static NOT_SUPPORTED_PER_USER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)not supported for per-user quota").unwrap());
static INSUFFICIENT_SCOPES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)insufficient authentication scopes").unwrap());
static OAUTH_CLIENT_NOT_AUTH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)oauth client is not authorized").unwrap());

// ============================================================================
// Fixed 4-Model Catalog (`catalog/providers/google-ai-plan.ts`)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct GoogleAiPlanModelSpec {
    pub id: &'static str,
    pub display_name: &'static str,
    pub context_window: u32,
    pub max_tokens: u32,
    pub thinking_levels: &'static [&'static str],
    pub input_modalities: &'static [&'static str],
}

pub const GOOGLE_AI_PLAN_MODELS: &[GoogleAiPlanModelSpec] = &[
    GoogleAiPlanModelSpec {
        id: "gemini-helium",
        display_name: "Gemini Helium",
        context_window: 1_048_576,
        max_tokens: 65_536,
        thinking_levels: &["minimal", "low", "medium", "high", "xhigh"],
        input_modalities: &["text", "image"],
    },
    GoogleAiPlanModelSpec {
        id: "gemini-4-hydrogen",
        display_name: "Gemini 4 Hydrogen",
        context_window: 1_048_576,
        max_tokens: 65_536,
        thinking_levels: &["low", "medium", "high", "xhigh"],
        input_modalities: &["text", "image"],
    },
    GoogleAiPlanModelSpec {
        id: "gemini-4-neon",
        display_name: "Gemini 4 Neon",
        context_window: 1_048_576,
        max_tokens: 65_536,
        thinking_levels: &["low", "medium", "high", "xhigh"],
        input_modalities: &["text", "image"],
    },
    GoogleAiPlanModelSpec {
        id: "gemini-4-carbon",
        display_name: "Gemini 4 Carbon",
        context_window: 1_048_576,
        max_tokens: 65_536,
        thinking_levels: &["low", "medium", "high"],
        input_modalities: &["text", "image"],
    },
    GoogleAiPlanModelSpec {
        id: "gemini-3.5-flash-lite",
        display_name: "Gemini 3.5 Flash-Lite",
        context_window: 1_048_576,
        max_tokens: 65_536,
        thinking_levels: &["minimal", "low", "medium", "high"],
        input_modalities: &["text", "image"],
    },
];

/// Normalizes an inbound Gemini model identifier (stripping optional `models/` prefix and
/// optional `-thinking-<level>` / `-<level>` effort suffix) and resolves it against the
/// fixed 4-model Google AI Plan catalog.
pub fn resolve_google_ai_plan_model(
    raw_model: &str,
) -> Option<(&'static GoogleAiPlanModelSpec, Option<&'static str>)> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_prefix = trimmed
        .strip_prefix("models/")
        .or_else(|| trimmed.strip_prefix("google-ai-plan/"))
        .unwrap_or(trimmed);
    let lower = without_prefix.to_ascii_lowercase();
    let lower = lower
        .strip_prefix("gemini-4-helium")
        .filter(|rest| rest.is_empty() || rest.starts_with('-'))
        .map(|rest| format!("gemini-helium{rest}"))
        .unwrap_or(lower);

    // Direct match first.
    if let Some(spec) = GOOGLE_AI_PLAN_MODELS.iter().find(|m| m.id == lower) {
        return Some((spec, None));
    }

    // Optional effort suffix aliases (e.g. `gemini-4-hydrogen-high`, `gemini-4-neon-thinking-xhigh`).
    const SUFFIXES: &[(&str, &str)] = &[
        ("-thinking-xhigh", "xhigh"),
        ("-thinking-high", "high"),
        ("-thinking-medium", "medium"),
        ("-thinking-low", "low"),
        ("-thinking-minimal", "minimal"),
        ("-thinking-max", "max"),
        ("-thinking-off", "off"),
        ("-xhigh", "xhigh"),
        ("-high", "high"),
        ("-medium", "medium"),
        ("-low", "low"),
        ("-minimal", "minimal"),
        ("-max", "max"),
    ];
    for &(suffix, level) in SUFFIXES {
        if let Some(base) = lower.strip_suffix(suffix) {
            if let Some(spec) = GOOGLE_AI_PLAN_MODELS.iter().find(|m| m.id == base) {
                return Some((spec, Some(level)));
            }
        }
    }

    None
}

/// True when `raw_model` belongs to the fixed 4-model Google AI Plan catalog.
pub fn is_google_ai_plan_model(raw_model: &str) -> bool {
    resolve_google_ai_plan_model(raw_model).is_some()
}

/// Clamps any requested thinking level (`off | minimal | low | medium | high | xhigh | max`)
/// to the nearest supported level in `spec.thinking_levels`.
///
/// Mirrors `clampThinkingLevel` in `pi#12614`:
/// - `gemini-4-hydrogen` / `gemini-4-neon`: `off`/`minimal` -> `low`, `max` -> `xhigh`
/// - `gemini-4-carbon`: `off`/`minimal` -> `low`, `xhigh`/`max` -> `high`
/// - `gemini-3.5-flash-lite`: `off` -> `minimal`, `xhigh`/`max` -> `high`
pub fn clamp_google_ai_plan_thinking_level(
    spec: &GoogleAiPlanModelSpec,
    requested: Option<&str>,
) -> &'static str {
    let raw = requested.unwrap_or("off").trim().to_ascii_lowercase();
    let ordered: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    let req_idx = ordered.iter().position(|&v| v == raw).unwrap_or(0);

    // Exact supported level match.
    if let Some(&exact) = spec
        .thinking_levels
        .iter()
        .find(|&&lvl| lvl.eq_ignore_ascii_case(&raw))
    {
        return exact;
    }

    // Clamp up if requested is below minimum supported level; otherwise clamp down to highest supported <= req.
    let min_level = spec.thinking_levels.first().copied().unwrap_or("low");
    let min_idx = ordered.iter().position(|&v| v == min_level).unwrap_or(2);
    if req_idx <= min_idx {
        return min_level;
    }

    // Walk downward from req_idx to find highest supported level <= requested.
    for &candidate in ordered[..=req_idx].iter().rev() {
        if let Some(&found) = spec.thinking_levels.iter().find(|&&lvl| lvl == candidate) {
            return found;
        }
    }
    min_level
}

/// Maps `ThinkingMode` + optional `effort` + optional model-suffix effort to a requested thinking level string.
fn resolve_requested_thinking_level(
    thinking: &ThinkingMode,
    effort: Option<&str>,
    model_implied_effort: Option<&str>,
) -> Option<String> {
    if let Some(e) = model_implied_effort {
        return Some(e.to_owned());
    }
    match thinking {
        ThinkingMode::Level { level } if !level.trim().is_empty() => {
            return Some(level.trim().to_ascii_lowercase());
        }
        ThinkingMode::Disabled => return Some("off".to_owned()),
        ThinkingMode::Enabled { budget_tokens, .. }
        | ThinkingMode::BetweenTools { budget_tokens, .. } => {
            if let Some(e) = effort.map(str::trim).filter(|s| !s.is_empty()) {
                return Some(e.to_ascii_lowercase());
            }
            if let Some(budget) = *budget_tokens {
                return Some(
                    if budget == 0 {
                        "off"
                    } else if budget <= 2048 {
                        "minimal"
                    } else if budget <= 8192 {
                        "low"
                    } else if budget <= 16_384 {
                        "medium"
                    } else if budget <= 32_768 {
                        "high"
                    } else {
                        "xhigh"
                    }
                    .to_owned(),
                );
            }
            return Some("medium".to_owned());
        }
        ThinkingMode::Adaptive { .. } => {
            if let Some(e) = effort.map(str::trim).filter(|s| !s.is_empty()) {
                return Some(e.to_ascii_lowercase());
            }
            return Some("medium".to_owned());
        }
        ThinkingMode::Level { .. } | ThinkingMode::Unspecified => {}
    }
    effort
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

// ============================================================================
// Configuration & Per-Account Transport Modes
// ============================================================================

/// Global default transport mode for Gemini accounts whose per-account setting is `inherit`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoogleAiPlanDefaultTransport {
    #[default]
    #[serde(rename = "craggemini")]
    CragGemini,
    #[serde(rename = "google_ai_plan")]
    GoogleAiPlan,
    #[serde(rename = "auto_fallback")]
    AutoFallback,
}

impl GoogleAiPlanDefaultTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CragGemini => "craggemini",
            Self::GoogleAiPlan => "google_ai_plan",
            Self::AutoFallback => "auto_fallback",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "craggemini" | "crag" | "native" => Some(Self::CragGemini),
            "google_ai_plan" | "google-ai-plan" | "official" | "official_forward" => {
                Some(Self::GoogleAiPlan)
            }
            "auto_fallback" | "auto-fallback" | "fallback" => Some(Self::AutoFallback),
            _ => None,
        }
    }
}

/// Per-account transport mode stored on each Gemini account (`envId`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoogleAiPlanTransportMode {
    #[default]
    Inherit,
    #[serde(rename = "craggemini")]
    CragGemini,
    #[serde(rename = "google_ai_plan")]
    GoogleAiPlan,
    #[serde(rename = "auto_fallback")]
    AutoFallback,
}

impl GoogleAiPlanTransportMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Inherit => "inherit",
            Self::CragGemini => "craggemini",
            Self::GoogleAiPlan => "google_ai_plan",
            Self::AutoFallback => "auto_fallback",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "inherit" | "" => Some(Self::Inherit),
            "craggemini" | "crag" | "native" => Some(Self::CragGemini),
            "google_ai_plan" | "google-ai-plan" | "official" | "official_forward" => {
                Some(Self::GoogleAiPlan)
            }
            "auto_fallback" | "auto-fallback" | "fallback" => Some(Self::AutoFallback),
            _ => None,
        }
    }

    /// Resolves `Inherit` against the global `default_transport`.
    pub fn resolve(
        self,
        default_transport: GoogleAiPlanDefaultTransport,
    ) -> GoogleAiPlanDefaultTransport {
        match self {
            Self::Inherit => default_transport,
            Self::CragGemini => GoogleAiPlanDefaultTransport::CragGemini,
            Self::GoogleAiPlan => GoogleAiPlanDefaultTransport::GoogleAiPlan,
            Self::AutoFallback => GoogleAiPlanDefaultTransport::AutoFallback,
        }
    }
}

/// System prompt rewrite mode applied before forwarding to Google Interactions API.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoogleAiPlanSystemPromptMode {
    #[default]
    Passthrough,
    Prepend,
    Append,
    Override,
}

impl GoogleAiPlanSystemPromptMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Passthrough => "passthrough",
            Self::Prepend => "prepend",
            Self::Append => "append",
            Self::Override => "override",
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "passthrough" => Some(Self::Passthrough),
            "prepend" => Some(Self::Prepend),
            "append" => Some(Self::Append),
            "override" => Some(Self::Override),
            _ => None,
        }
    }
}

/// Complete official Google AI Plan forwarding configuration (`routing.gemini.official_forward`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GoogleAiPlanConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub default_transport: GoogleAiPlanDefaultTransport,
    #[serde(default = "default_base_url")]
    pub base_url: String,
    #[serde(default = "default_client_id")]
    pub oauth_client_id: String,
    #[serde(default = "default_client_secret")]
    pub oauth_client_secret: String,
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default)]
    pub custom_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub system_prompt_mode: GoogleAiPlanSystemPromptMode,
    #[serde(default)]
    pub system_prompt_text: String,
    #[serde(default)]
    pub header_timeout_ms: Option<u64>,
    #[serde(default)]
    pub stream_idle_timeout_ms: Option<u64>,
    #[serde(default = "default_oauth_timeout_ms")]
    pub oauth_timeout_ms: u64,
}

fn default_base_url() -> String {
    DEFAULT_GOOGLE_AI_PLAN_BASE_URL.to_owned()
}

fn default_client_id() -> String {
    std::env::var(ENV_GOOGLE_AI_PLAN_OAUTH_CLIENT_ID)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

fn default_client_secret() -> String {
    std::env::var(ENV_GOOGLE_AI_PLAN_OAUTH_CLIENT_SECRET)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

fn default_user_agent() -> String {
    DEFAULT_GOOGLE_AI_PLAN_USER_AGENT.to_owned()
}

fn default_oauth_timeout_ms() -> u64 {
    DEFAULT_OAUTH_TIMEOUT_MS
}

impl Default for GoogleAiPlanConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_transport: GoogleAiPlanDefaultTransport::CragGemini,
            base_url: default_base_url(),
            oauth_client_id: default_client_id(),
            oauth_client_secret: default_client_secret(),
            user_agent: default_user_agent(),
            custom_headers: BTreeMap::new(),
            system_prompt_mode: GoogleAiPlanSystemPromptMode::Passthrough,
            system_prompt_text: String::new(),
            header_timeout_ms: None,
            stream_idle_timeout_ms: None,
            oauth_timeout_ms: DEFAULT_OAUTH_TIMEOUT_MS,
        }
    }
}

impl GoogleAiPlanConfig {
    /// Effective first-byte header timeout: explicit override when set, otherwise inherits
    /// `gemini.pool.first_byte_timeout_ms` / `vendors.google.scheduler.first_byte_timeout_ms`,
    /// falling back to `DEFAULT_HEADER_TIMEOUT_MS` (180s).
    pub fn effective_header_timeout_ms(&self, routing_raw: &Value) -> u64 {
        if let Some(v) = self.header_timeout_ms {
            return v.clamp(MIN_HEADER_TIMEOUT_MS, MAX_HEADER_TIMEOUT_MS);
        }
        routing_raw
            .pointer("/gemini/pool/first_byte_timeout_ms")
            .or_else(|| routing_raw.pointer("/vendors/google/scheduler/first_byte_timeout_ms"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v.round() as u64).clamp(MIN_HEADER_TIMEOUT_MS, MAX_HEADER_TIMEOUT_MS))
            .unwrap_or(DEFAULT_HEADER_TIMEOUT_MS)
    }

    /// Effective stream idle timeout: explicit override when set, otherwise inherits
    /// `gemini.pool.idle_timeout_ms` / `vendors.google.scheduler.stream_idle_timeout_ms`,
    /// falling back to `DEFAULT_STREAM_IDLE_TIMEOUT_MS` (180s).
    pub fn effective_stream_idle_timeout_ms(&self, routing_raw: &Value) -> u64 {
        if let Some(v) = self.stream_idle_timeout_ms {
            return v.clamp(MIN_STREAM_IDLE_TIMEOUT_MS, MAX_STREAM_IDLE_TIMEOUT_MS);
        }
        routing_raw
            .pointer("/gemini/pool/idle_timeout_ms")
            .or_else(|| routing_raw.pointer("/vendors/google/scheduler/stream_idle_timeout_ms"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| {
                (v.round() as u64).clamp(MIN_STREAM_IDLE_TIMEOUT_MS, MAX_STREAM_IDLE_TIMEOUT_MS)
            })
            .unwrap_or(DEFAULT_STREAM_IDLE_TIMEOUT_MS)
    }

    /// Extracts and normalizes `routing.gemini.official_forward` from a raw `routing.json` Value.
    /// Falls back safely to defaults on any missing/malformed fields.
    pub fn from_routing_json(routing_raw: &Value) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = routing_raw
            .get("gemini")
            .and_then(|g| g.get("official_forward"))
            .and_then(Value::as_object)
        else {
            return cfg;
        };
        if let Some(enabled) = obj.get("enabled").and_then(Value::as_bool) {
            cfg.enabled = enabled;
        }
        if let Some(dt) = obj
            .get("default_transport")
            .and_then(Value::as_str)
            .and_then(GoogleAiPlanDefaultTransport::parse_str)
        {
            cfg.default_transport = dt;
        }
        if let Some(raw_url) = obj.get("base_url").and_then(Value::as_str) {
            if let Ok(normalized) = validate_base_url(raw_url) {
                cfg.base_url = normalized;
            }
        }
        if let Some(cid) = obj.get("oauth_client_id").and_then(Value::as_str) {
            let trimmed = cid.trim();
            if !trimmed.is_empty() {
                cfg.oauth_client_id = trimmed.to_owned();
            }
        }
        if let Some(csec) = obj.get("oauth_client_secret").and_then(Value::as_str) {
            let trimmed = csec.trim();
            if !trimmed.is_empty() && trimmed != GOOGLE_AI_PLAN_SECRET_MASK {
                cfg.oauth_client_secret = trimmed.to_owned();
            }
        }
        if let Some(ua) = obj.get("user_agent").and_then(Value::as_str) {
            if let Ok(clean_ua) = validate_user_agent(ua) {
                cfg.user_agent = clean_ua;
            }
        }
        if let Some(hdrs) = obj.get("custom_headers").and_then(Value::as_object) {
            if let Ok(clean_hdrs) = validate_custom_headers_map(hdrs) {
                cfg.custom_headers = clean_hdrs;
            }
        }
        if let Some(spm) = obj
            .get("system_prompt_mode")
            .and_then(Value::as_str)
            .and_then(GoogleAiPlanSystemPromptMode::parse_str)
        {
            cfg.system_prompt_mode = spm;
        }
        if let Some(spt) = obj.get("system_prompt_text").and_then(Value::as_str) {
            cfg.system_prompt_text = spt.to_owned();
        }
        if let Some(v) = obj.get("header_timeout_ms").and_then(Value::as_u64) {
            cfg.header_timeout_ms = Some(v.clamp(MIN_HEADER_TIMEOUT_MS, MAX_HEADER_TIMEOUT_MS));
        }
        if let Some(v) = obj.get("stream_idle_timeout_ms").and_then(Value::as_u64) {
            cfg.stream_idle_timeout_ms =
                Some(v.clamp(MIN_STREAM_IDLE_TIMEOUT_MS, MAX_STREAM_IDLE_TIMEOUT_MS));
        }
        if let Some(v) = obj.get("oauth_timeout_ms").and_then(Value::as_u64) {
            cfg.oauth_timeout_ms = v.clamp(MIN_OAUTH_TIMEOUT_MS, MAX_OAUTH_TIMEOUT_MS);
        }
        cfg
    }

    /// Strictly validates and merges a partial JSON config patch onto `self`.
    /// Preserves existing `oauth_client_secret` when `"********"` is submitted.
    pub fn apply_validated_patch(&self, patch: &Value) -> Result<Self, String> {
        let obj = patch
            .as_object()
            .ok_or_else(|| "official_forward config must be a JSON object".to_owned())?;
        let mut next = self.clone();

        if let Some(v) = obj.get("enabled") {
            next.enabled = v
                .as_bool()
                .ok_or_else(|| "enabled must be a boolean".to_owned())?;
        }
        if let Some(v) = obj.get("default_transport") {
            let s = v
                .as_str()
                .ok_or_else(|| "default_transport must be a string".to_owned())?;
            next.default_transport = GoogleAiPlanDefaultTransport::parse_str(s).ok_or_else(|| {
                format!(
                    "invalid default_transport '{s}': expected craggemini, google_ai_plan, or auto_fallback"
                )
            })?;
        }
        if let Some(v) = obj.get("base_url") {
            let s = v
                .as_str()
                .ok_or_else(|| "base_url must be a string".to_owned())?;
            next.base_url = if s.trim().is_empty() {
                default_base_url()
            } else {
                validate_base_url(s)?
            };
        }
        if let Some(v) = obj.get("oauth_client_id") {
            if v.is_null() {
                next.oauth_client_id.clear();
            } else {
                let s = v
                    .as_str()
                    .ok_or_else(|| "oauth_client_id must be a string or null".to_owned())?;
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    next.oauth_client_id.clear();
                } else {
                    if trimmed.bytes().any(|b| b.is_ascii_control()) {
                        return Err(
                            "oauth_client_id must not contain control characters".to_owned()
                        );
                    }
                    next.oauth_client_id = trimmed.to_owned();
                }
            }
        }
        if let Some(v) = obj.get("oauth_client_secret") {
            if v.is_null() {
                next.oauth_client_secret.clear();
            } else {
                let s = v
                    .as_str()
                    .ok_or_else(|| "oauth_client_secret must be a string or null".to_owned())?;
                let trimmed = s.trim();
                if trimmed == GOOGLE_AI_PLAN_SECRET_MASK {
                    // Keep existing secret untouched.
                } else if trimmed.is_empty() {
                    next.oauth_client_secret.clear();
                } else {
                    if trimmed.bytes().any(|b| b.is_ascii_control()) {
                        return Err(
                            "oauth_client_secret must not contain control characters".to_owned()
                        );
                    }
                    next.oauth_client_secret = trimmed.to_owned();
                }
            }
        }
        if let Some(v) = obj.get("user_agent") {
            let s = v
                .as_str()
                .ok_or_else(|| "user_agent must be a string".to_owned())?;
            next.user_agent = if s.trim().is_empty() {
                default_user_agent()
            } else {
                validate_user_agent(s)?
            };
        }
        if let Some(v) = obj.get("custom_headers") {
            if v.is_null() {
                next.custom_headers.clear();
            } else {
                let map = v
                    .as_object()
                    .ok_or_else(|| "custom_headers must be a JSON object".to_owned())?;
                next.custom_headers = validate_custom_headers_map(map)?;
            }
        }
        if let Some(v) = obj.get("system_prompt_mode") {
            let s = v
                .as_str()
                .ok_or_else(|| "system_prompt_mode must be a string".to_owned())?;
            next.system_prompt_mode =
                GoogleAiPlanSystemPromptMode::parse_str(s).ok_or_else(|| {
                    format!(
                        "invalid system_prompt_mode '{s}': expected passthrough, prepend, append, or override"
                    )
                })?;
        }
        if let Some(v) = obj.get("system_prompt_text") {
            next.system_prompt_text = v
                .as_str()
                .ok_or_else(|| "system_prompt_text must be a string".to_owned())?
                .to_owned();
        }
        if let Some(v) = obj.get("header_timeout_ms") {
            if v.is_null() {
                next.header_timeout_ms = None;
            } else {
                let n = v.as_u64().ok_or_else(|| {
                    "header_timeout_ms must be a positive integer or null".to_owned()
                })?;
                if !(MIN_HEADER_TIMEOUT_MS..=MAX_HEADER_TIMEOUT_MS).contains(&n) {
                    return Err(format!(
                        "header_timeout_ms must be between {MIN_HEADER_TIMEOUT_MS} and {MAX_HEADER_TIMEOUT_MS}"
                    ));
                }
                next.header_timeout_ms = Some(n);
            }
        }
        if let Some(v) = obj.get("stream_idle_timeout_ms") {
            if v.is_null() {
                next.stream_idle_timeout_ms = None;
            } else {
                let n = v.as_u64().ok_or_else(|| {
                    "stream_idle_timeout_ms must be a positive integer or null".to_owned()
                })?;
                if !(MIN_STREAM_IDLE_TIMEOUT_MS..=MAX_STREAM_IDLE_TIMEOUT_MS).contains(&n) {
                    return Err(format!(
                        "stream_idle_timeout_ms must be between {MIN_STREAM_IDLE_TIMEOUT_MS} and {MAX_STREAM_IDLE_TIMEOUT_MS}"
                    ));
                }
                next.stream_idle_timeout_ms = Some(n);
            }
        }
        if let Some(v) = obj.get("oauth_timeout_ms") {
            let n = v
                .as_u64()
                .ok_or_else(|| "oauth_timeout_ms must be a positive integer".to_owned())?;
            if !(MIN_OAUTH_TIMEOUT_MS..=MAX_OAUTH_TIMEOUT_MS).contains(&n) {
                return Err(format!(
                    "oauth_timeout_ms must be between {MIN_OAUTH_TIMEOUT_MS} and {MAX_OAUTH_TIMEOUT_MS}"
                ));
            }
            next.oauth_timeout_ms = n;
        }
        Ok(next)
    }

    /// Returns true when both OAuth client ID and secret are configured (via routing.json or env).
    pub fn oauth_client_configured(&self) -> bool {
        !self.oauth_client_id.trim().is_empty() && !self.oauth_client_secret.trim().is_empty()
    }

    /// Serializes a public-safe view with `oauth_client_secret` masked.
    pub fn to_public_json(&self) -> Value {
        let env_id = default_client_id();
        let env_secret = default_client_secret();
        let using_default_oauth_client = !env_id.is_empty()
            && !env_secret.is_empty()
            && self.oauth_client_id == env_id
            && self.oauth_client_secret == env_secret;
        json!({
            "enabled": self.enabled,
            "default_transport": self.default_transport.as_str(),
            "base_url": self.base_url,
            "oauth_client_id": self.oauth_client_id,
            "oauth_client_secret": if self.oauth_client_secret.is_empty() { "" } else { GOOGLE_AI_PLAN_SECRET_MASK },
            "oauth_client_configured": self.oauth_client_configured(),
            "using_default_oauth_client": using_default_oauth_client,
            "has_custom_oauth_secret": !self.oauth_client_secret.trim().is_empty() && !using_default_oauth_client,
            "user_agent": self.user_agent,
            "custom_headers": self.custom_headers,
            "system_prompt_mode": self.system_prompt_mode.as_str(),
            "system_prompt_text": self.system_prompt_text,
            "header_timeout_ms": self.header_timeout_ms,
            "stream_idle_timeout_ms": self.stream_idle_timeout_ms,
            "oauth_timeout_ms": self.oauth_timeout_ms,
        })
    }

    /// Builds the full upstream Interactions endpoint URL (`<base_url>/interactions:createPerUserQuota`).
    pub fn interactions_endpoint_url(&self) -> String {
        format!(
            "{}{}",
            self.base_url.trim_end_matches('/'),
            INTERACTIONS_CREATE_PATH
        )
    }

    /// Builds outbound HTTP headers for Interactions API requests (UA + custom headers + SSE/JSON).
    /// Note: `Authorization: Bearer <token>` is injected by the HTTP client at dispatch time.
    pub fn build_request_headers(&self) -> Result<HeaderMap, BuildError> {
        let mut headers = HeaderMap::new();
        let ua = HeaderValue::from_str(&self.user_agent).map_err(|e| {
            BuildError::InvalidDraft(format!("invalid Google AI Plan user_agent: {e}"))
        })?;
        headers.insert(USER_AGENT, ua);
        headers.insert(ACCEPT, HeaderValue::from_static("text/event-stream"));
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        for (k, v) in &self.custom_headers {
            let lower = k.trim().to_ascii_lowercase();
            if FORBIDDEN_CUSTOM_HEADERS.contains(&lower.as_str()) {
                continue;
            }
            let name = HeaderName::from_bytes(lower.as_bytes()).map_err(|e| {
                BuildError::InvalidDraft(format!("invalid custom header name '{k}': {e}"))
            })?;
            let val = HeaderValue::from_str(v).map_err(|e| {
                BuildError::InvalidDraft(format!("invalid custom header value for '{k}': {e}"))
            })?;
            headers.insert(name, val);
        }
        Ok(headers)
    }

    /// Rewrites a system instruction string according to `system_prompt_mode` & `system_prompt_text`.
    pub fn apply_system_prompt_rewrite(&self, incoming: Option<&str>) -> Option<String> {
        let clean_in = incoming.map(str::trim).filter(|s| !s.is_empty());
        let clean_cfg = self.system_prompt_text.trim();
        let combined = match self.system_prompt_mode {
            GoogleAiPlanSystemPromptMode::Passthrough => clean_in.map(str::to_owned),
            GoogleAiPlanSystemPromptMode::Prepend => match (clean_cfg.is_empty(), clean_in) {
                (true, Some(i)) => Some(i.to_owned()),
                (true, None) => None,
                (false, Some(i)) => Some(format!("{clean_cfg}\n\n{i}")),
                (false, None) => Some(clean_cfg.to_owned()),
            },
            GoogleAiPlanSystemPromptMode::Append => match (clean_cfg.is_empty(), clean_in) {
                (true, Some(i)) => Some(i.to_owned()),
                (true, None) => None,
                (false, Some(i)) => Some(format!("{i}\n\n{clean_cfg}")),
                (false, None) => Some(clean_cfg.to_owned()),
            },
            GoogleAiPlanSystemPromptMode::Override => {
                if clean_cfg.is_empty() {
                    None
                } else {
                    Some(clean_cfg.to_owned())
                }
            }
        };
        combined.filter(|s| !s.trim().is_empty())
    }
}

pub fn validate_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid base_url '{raw}': {e}"))?;
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err("base_url must not contain query parameters or fragments".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base_url must not contain embedded credentials".to_owned());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "base_url must include a host".to_owned())?;
    let is_loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    match parsed.scheme() {
        "https" => Ok(trimmed.to_owned()),
        "http" if is_loopback => Ok(trimmed.to_owned()),
        other => Err(format!(
            "base_url scheme '{other}' is not allowed (use https://, or http:// for loopback only)"
        )),
    }
}

pub fn validate_user_agent(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("user_agent must not be empty".to_owned());
    }
    if trimmed.len() > 256 {
        return Err("user_agent must be at most 256 bytes".to_owned());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("user_agent must not contain control characters".to_owned());
    }
    HeaderValue::from_str(trimmed).map_err(|e| format!("invalid user_agent header value: {e}"))?;
    Ok(trimmed.to_owned())
}

pub fn validate_custom_headers_map(
    map: &Map<String, Value>,
) -> Result<BTreeMap<String, String>, String> {
    if map.len() > 32 {
        return Err("custom_headers supports at most 32 entries".to_owned());
    }
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let name_trimmed = k.trim();
        let lower = name_trimmed.to_ascii_lowercase();
        if lower.is_empty() {
            return Err("custom_headers keys must not be empty".to_owned());
        }
        if FORBIDDEN_CUSTOM_HEADERS.contains(&lower.as_str()) {
            return Err(format!("custom header '{name_trimmed}' is forbidden"));
        }
        HeaderName::from_bytes(lower.as_bytes())
            .map_err(|e| format!("invalid custom header name '{name_trimmed}': {e}"))?;
        let val_str = v
            .as_str()
            .ok_or_else(|| format!("custom header '{name_trimmed}' value must be a string"))?
            .trim();
        if val_str.len() > 2048 {
            return Err(format!(
                "custom header '{name_trimmed}' value exceeds 2048 bytes"
            ));
        }
        if val_str.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err(format!(
                "custom header '{name_trimmed}' contains control characters"
            ));
        }
        HeaderValue::from_str(val_str)
            .map_err(|e| format!("invalid custom header value for '{name_trimmed}': {e}"))?;
        out.insert(name_trimmed.to_owned(), val_str.to_owned());
    }
    Ok(out)
}

// ============================================================================
// Stateless Google Interactions API Request Builder (`PlatformBuilder`)
// ============================================================================

/// Outbound JSON body sent to `POST <baseUrl>/interactions:createPerUserQuota`.
///
/// Never includes sampling parameters (`temperature`, `top_p`, `top_k`) per `pi#12614`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoogleInteractionsPayload {
    pub model: String,
    pub store: bool,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation_config: Option<Value>,
    pub input: Vec<Value>,
}

/// Native `PlatformBuilder` translating canonical [`AttemptDraft`] into Google Interactions API.
#[derive(Clone, Debug, Default)]
pub struct GoogleInteractionsBuilder {
    config: GoogleAiPlanConfig,
}

impl GoogleInteractionsBuilder {
    pub fn new(config: GoogleAiPlanConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &GoogleAiPlanConfig {
        &self.config
    }
}

impl PlatformBuilder for GoogleInteractionsBuilder {
    type NativePayload = GoogleInteractionsPayload;

    fn builder_name(&self) -> &'static str {
        "google_ai_plan_interactions"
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
            .unwrap_or_else(|| draft.effective_model());
        let (spec, implied_effort) = resolve_google_ai_plan_model(raw_model).ok_or_else(|| {
            BuildError::InvalidDraft(format!(
                "{raw_model} is not available on the Google AI Ultra plan. Supported models: gemini-helium, gemini-4-hydrogen, gemini-4-neon, gemini-4-carbon, gemini-3.5-flash-lite"
            ))
        })?;

        // 1. Leading directives -> `system_instruction`; mid-turn `AfterItem(idx)` -> inline reminder.
        let mut leading_sys: Vec<String> = Vec::new();
        let mut mid_turn_reminders: HashMap<usize, Vec<String>> = HashMap::new();
        for dir in draft.directives() {
            let trimmed = dir.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (_, unwrapped_inner) = ReminderWrapper::detect_and_unwrap(trimmed);
            if unwrapped_inner.trim().is_empty() {
                continue;
            }
            match dir.position {
                DirectivePos::Leading => {
                    let rendered = if dir.wrapper == ReminderWrapper::Plain {
                        dir.text.clone()
                    } else {
                        dir.wrapper.wrap_idempotent(&dir.text, false)
                    };
                    leading_sys.push(rendered);
                }
                DirectivePos::AfterItem(idx) => {
                    let wrapped = ReminderWrapper::wrap_bare_idempotent(&dir.text, false);
                    if !wrapped.trim().is_empty() {
                        mid_turn_reminders.entry(idx).or_default().push(wrapped);
                    }
                }
            }
        }
        let raw_system = (!leading_sys.is_empty()).then(|| leading_sys.join("\n\n"));
        let system_instruction = self
            .config
            .apply_system_prompt_rewrite(raw_system.as_deref());

        // 2. Tools: function declarations only (`{ type: "function", name, description, parameters }`).
        //    Keep declarations even under `tool_choice: "none"` (matching `pi#12614` & preserving tool
        //    history context), and narrow to the single forced tool when `ToolChoice::Tool { name }`
        //    matches an available declaration.
        let forced_tool_wire_name: Option<String> = match draft.tool_choice() {
            ToolChoice::Tool { name } => {
                let wire = draft.id_map.to_upstream_tool_name(name.trim());
                (!wire.is_empty()).then(|| wire.to_owned())
            }
            _ => None,
        };
        let mut all_tools_out: Vec<Value> = Vec::new();
        for tool in draft.tools() {
            if tool.server_tool_type.is_some() {
                continue;
            }
            let wire_name = draft.id_map.to_upstream_tool_name(tool.name.trim());
            if wire_name.is_empty() {
                continue;
            }
            let mut t = Map::new();
            t.insert("type".to_owned(), Value::String("function".to_owned()));
            t.insert("name".to_owned(), Value::String(wire_name.to_owned()));
            if let Some(desc) = tool.description.as_deref().filter(|s| !s.is_empty()) {
                t.insert("description".to_owned(), Value::String(desc.to_owned()));
            }
            t.insert(
                "parameters".to_owned(),
                normalize_interactions_tool_schema(&tool.input_schema),
            );
            all_tools_out.push(Value::Object(t));
        }
        let tools_out: Vec<Value> = if let Some(ref forced_name) = forced_tool_wire_name {
            let narrowed: Vec<Value> = all_tools_out
                .iter()
                .filter(|t| t.get("name").and_then(Value::as_str) == Some(forced_name.as_str()))
                .cloned()
                .collect();
            if narrowed.is_empty() {
                all_tools_out
            } else {
                narrowed
            }
        } else {
            all_tools_out
        };

        // 3. Generation config: thinking_level (clamped) + thinking_summaries: "auto", max_output_tokens, tool_choice.
        //    Sampling params (`temperature`, `top_p`, `top_k`) are intentionally omitted per pi#12614.
        let mut gen_cfg = Map::new();
        let requested_level = resolve_requested_thinking_level(
            &draft.params().thinking,
            draft.params().effort.as_deref(),
            implied_effort,
        );
        let clamped_level = clamp_google_ai_plan_thinking_level(spec, requested_level.as_deref());
        gen_cfg.insert(
            "thinking_level".to_owned(),
            Value::String(clamped_level.to_owned()),
        );
        gen_cfg.insert(
            "thinking_summaries".to_owned(),
            Value::String("auto".to_owned()),
        );
        if let Some(max_tokens) = draft.params().max_tokens {
            let capped = max_tokens.min(spec.max_tokens);
            if capped > 0 {
                gen_cfg.insert("max_output_tokens".to_owned(), json!(capped));
            }
        }
        if !tools_out.is_empty() {
            let mapped_choice = match draft.tool_choice() {
                ToolChoice::Auto => None,
                ToolChoice::Any => Some("any"),
                ToolChoice::None => Some("none"),
                ToolChoice::Tool { .. } => Some("any"),
                ToolChoice::Allowed { submode, .. } => {
                    match submode.to_ascii_lowercase().as_str() {
                        "none" => Some("none"),
                        "any" | "required" => Some("any"),
                        _ => None,
                    }
                }
            };
            if let Some(tc) = mapped_choice {
                gen_cfg.insert("tool_choice".to_owned(), Value::String(tc.to_owned()));
            }
        }

        // 4. Pre-index `call_id -> wire_name` so `function_result` always carries a valid `name`.
        let mut call_id_to_name: HashMap<String, String> = HashMap::new();
        for item in draft.items() {
            if let FlatBlock::ToolCall { call_id, name, .. } = &item.block {
                let wire_name = draft.id_map.to_upstream_tool_name(name.trim());
                if !call_id.trim().is_empty() && !wire_name.is_empty() {
                    call_id_to_name.insert(call_id.clone(), wire_name.to_owned());
                }
            }
        }

        // 5. Convert flat conversation items to typed Interactions steps.
        let mut steps: Vec<Value> = Vec::new();
        let mut image_count: usize = 0;

        // Track whether the current contiguous assistant turn has emitted a signed thought step.
        let mut in_assistant_turn = false;
        let mut assistant_turn_signed = false;
        let mut pending_user_content: Vec<Value> = Vec::new();

        let flush_user_content = |pending: &mut Vec<Value>, steps: &mut Vec<Value>| {
            if !pending.is_empty() {
                let content = std::mem::take(pending);
                steps.push(json!({
                    "type": "user_input",
                    "content": content,
                }));
            }
        };

        for (idx, item) in draft.items().iter().enumerate() {
            match (item.role, &item.block) {
                (FlatRole::User, FlatBlock::Text { text, .. }) => {
                    in_assistant_turn = false;
                    assistant_turn_signed = false;
                    if !text.is_empty() {
                        pending_user_content.push(json!({ "type": "text", "text": text }));
                    }
                }
                (FlatRole::User, FlatBlock::Media(media)) => {
                    in_assistant_turn = false;
                    assistant_turn_signed = false;
                    if media.kind == MediaKind::Image {
                        match &media.source {
                            MediaSource::Base64 { data } => {
                                image_count += 1;
                                if image_count > MAX_INTERACTIONS_IMAGES {
                                    return Err(BuildError::InvalidDraft(format!(
                                        "request exceeds Google AI Plan limit of {MAX_INTERACTIONS_IMAGES} images"
                                    )));
                                }
                                let mime = if media.media_type.trim().is_empty() {
                                    "image/png"
                                } else {
                                    media.media_type.as_str()
                                };
                                pending_user_content.push(json!({
                                    "type": "image",
                                    "mime_type": mime,
                                    "data": data,
                                }));
                            }
                            MediaSource::Text { data } if !data.is_empty() => {
                                pending_user_content.push(json!({ "type": "text", "text": data }));
                            }
                            _ => {
                                return Err(BuildError::InvalidDraft(
                                    "Google Interactions API requires inline base64 image data"
                                        .to_owned(),
                                ));
                            }
                        }
                    } else if let MediaSource::Text { data } = &media.source {
                        if !data.is_empty() {
                            pending_user_content.push(json!({ "type": "text", "text": data }));
                        }
                    }
                }
                (
                    FlatRole::User,
                    FlatBlock::ToolResult {
                        call_id,
                        tool_name,
                        output_text,
                        attachments,
                        is_error,
                        ..
                    },
                ) => {
                    in_assistant_turn = false;
                    assistant_turn_signed = false;
                    flush_user_content(&mut pending_user_content, &mut steps);

                    let wire_call_id = draft.id_map.to_upstream_tool_id(call_id);
                    let resolved_name = tool_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|n| draft.id_map.to_upstream_tool_name(n).to_owned())
                        .or_else(|| call_id_to_name.get(call_id).cloned())
                        .unwrap_or_else(|| "tool".to_owned());

                    let mut result_images: Vec<Value> = Vec::new();
                    for att in attachments {
                        if att.kind == MediaKind::Image {
                            if let MediaSource::Base64 { data } = &att.source {
                                image_count += 1;
                                if image_count > MAX_INTERACTIONS_IMAGES {
                                    return Err(BuildError::InvalidDraft(format!(
                                        "request exceeds Google AI Plan limit of {MAX_INTERACTIONS_IMAGES} images"
                                    )));
                                }
                                let mime = if att.media_type.trim().is_empty() {
                                    "image/png"
                                } else {
                                    att.media_type.as_str()
                                };
                                result_images.push(json!({
                                    "type": "image",
                                    "mime_type": mime,
                                    "data": data,
                                }));
                            }
                        }
                    }

                    let result_val = if !result_images.is_empty() {
                        let mut parts = Vec::with_capacity(result_images.len() + 1);
                        if !output_text.is_empty() {
                            parts.push(json!({ "type": "text", "text": output_text }));
                        }
                        parts.extend(result_images);
                        Value::Array(parts)
                    } else {
                        Value::String(output_text.clone())
                    };

                    let mut step = Map::new();
                    step.insert(
                        "type".to_owned(),
                        Value::String("function_result".to_owned()),
                    );
                    step.insert("call_id".to_owned(), Value::String(wire_call_id.to_owned()));
                    step.insert("name".to_owned(), Value::String(resolved_name));
                    step.insert("result".to_owned(), result_val);
                    if *is_error {
                        step.insert("is_error".to_owned(), Value::Bool(true));
                    }
                    steps.push(Value::Object(step));
                }
                (
                    FlatRole::Assistant,
                    FlatBlock::Thinking {
                        text, signature, ..
                    },
                ) => {
                    flush_user_content(&mut pending_user_content, &mut steps);
                    if !in_assistant_turn {
                        in_assistant_turn = true;
                        assistant_turn_signed = false;
                    }
                    // Keep valid Gemini thought signatures — including signatures echoed back over
                    // Anthropic/OpenAI wire protocols that were originally issued by Google Interactions
                    // (tracked in the shared Gemini signature owner table), while dropping foreign
                    // Claude/OpenAI signatures so the sentinel is injected before any function_call.
                    let valid_sig = signature
                        .as_ref()
                        .filter(|s| {
                            let raw = s.raw_signature.trim();
                            !raw.is_empty()
                                && raw != SKIP_THOUGHT_SIGNATURE_VALIDATOR
                                && !gateway_proto::wire::gemini::is_mock_thought_signature(raw)
                                && !gateway_proto::wire::gemini::is_forged_gemini_thought_signature(
                                    raw,
                                )
                                && (s.proto == VendorProto::Gemini
                                    || gateway_proto::wire::gemini::lookup_gemini_signature_owner(
                                        raw,
                                    )
                                    .is_some())
                        })
                        .map(|s| s.raw_signature.as_str());
                    let is_foreign_signature = signature
                        .as_ref()
                        .is_some_and(|s| !s.raw_signature.trim().is_empty())
                        && valid_sig.is_none();
                    if is_foreign_signature {
                        // Drop foreign-vendor thinking blocks (e.g. Claude/OpenAI signatures) matching
                        // `pi`'s `transformMessages`; any subsequent `ToolCall` will inject the Google
                        // sentinel `skip_thought_signature_validator`.
                        continue;
                    }
                    let summary_text = text.as_deref().map(str::trim).filter(|s| !s.is_empty());

                    if valid_sig.is_some() || summary_text.is_some() {
                        let mut step = Map::new();
                        step.insert("type".to_owned(), Value::String("thought".to_owned()));
                        if let Some(sig) = valid_sig {
                            assistant_turn_signed = true;
                            step.insert("signature".to_owned(), Value::String(sig.to_owned()));
                        }
                        if let Some(sum) = summary_text {
                            step.insert(
                                "summary".to_owned(),
                                json!([{ "type": "text", "text": sum }]),
                            );
                        }
                        steps.push(Value::Object(step));
                    }
                }
                (FlatRole::Assistant, FlatBlock::Text { text, .. }) => {
                    flush_user_content(&mut pending_user_content, &mut steps);
                    if !in_assistant_turn {
                        in_assistant_turn = true;
                        assistant_turn_signed = false;
                    }
                    if text.is_empty() {
                        continue;
                    }
                    let text_part = json!({ "type": "text", "text": text });
                    let coalesced = steps.last_mut().is_some_and(|prev| {
                        let is_model_output =
                            prev.get("type").and_then(Value::as_str) == Some("model_output");
                        if is_model_output {
                            if let Some(arr) = prev.get_mut("content").and_then(Value::as_array_mut)
                            {
                                arr.push(text_part.clone());
                                return true;
                            }
                        }
                        false
                    });
                    if !coalesced {
                        steps.push(json!({
                            "type": "model_output",
                            "content": [text_part],
                        }));
                    }
                }
                (
                    FlatRole::Assistant,
                    FlatBlock::ToolCall {
                        call_id,
                        name,
                        args_json,
                        signature,
                    },
                ) => {
                    flush_user_content(&mut pending_user_content, &mut steps);
                    if !in_assistant_turn {
                        in_assistant_turn = true;
                        assistant_turn_signed = false;
                    }
                    // If the tool call itself carries a Gemini thoughtSignature (from generateContent),
                    // emit it as a preceding signed thought step if none emitted yet in this turn.
                    if !assistant_turn_signed {
                        let carried_sig = signature
                            .as_ref()
                            .filter(|s| {
                                let raw = s.raw_signature.trim();
                                !raw.is_empty()
                                    && !gateway_proto::wire::gemini::is_mock_thought_signature(raw)
                                    && !gateway_proto::wire::gemini::is_forged_gemini_thought_signature(
                                        raw,
                                    )
                                    && (s.proto == VendorProto::Gemini
                                        || gateway_proto::wire::gemini::lookup_gemini_signature_owner(
                                            raw,
                                        )
                                        .is_some())
                            })
                            .map(|s| s.raw_signature.as_str())
                            .unwrap_or(SKIP_THOUGHT_SIGNATURE_VALIDATOR);
                        steps.push(json!({
                            "type": "thought",
                            "signature": carried_sig,
                        }));
                        assistant_turn_signed = true;
                    }

                    let wire_id = draft.id_map.to_upstream_tool_id(call_id);
                    let wire_name = draft.id_map.to_upstream_tool_name(name.trim());
                    let arguments = parse_tool_arguments_object(args_json);
                    steps.push(json!({
                        "type": "function_call",
                        "id": wire_id,
                        "name": wire_name,
                        "arguments": arguments,
                    }));
                }
                _ => {}
            }

            if let Some(reminders) = mid_turn_reminders.remove(&idx) {
                for r in reminders {
                    pending_user_content.push(json!({ "type": "text", "text": r }));
                }
            }
        }
        flush_user_content(&mut pending_user_content, &mut steps);

        if steps.is_empty() {
            return Err(BuildError::InvalidDraft(
                "Google Interactions API request must contain at least one input step".to_owned(),
            ));
        }

        let payload = GoogleInteractionsPayload {
            model: spec.id.to_owned(),
            store: false,
            stream: true,
            system_instruction,
            tools: (!tools_out.is_empty()).then_some(tools_out),
            generation_config: (!gen_cfg.is_empty()).then_some(Value::Object(gen_cfg)),
            input: steps,
        };

        // Enforce 100 MiB serialized payload limit per official partner docs.
        let serialized_len = serde_json::to_vec(&payload)?.len();
        if serialized_len > MAX_INTERACTIONS_BODY_BYTES {
            return Err(BuildError::InvalidDraft(format!(
                "Google Interactions API payload ({serialized_len} bytes) exceeds 100 MiB limit"
            )));
        }

        let headers = self.config.build_request_headers()?;
        Ok(OutboundRequest {
            payload,
            headers,
            endpoint_path: CompactString::const_new(INTERACTIONS_CREATE_PATH),
            transport_envelope: None,
        })
    }
}

fn parse_tool_arguments_object(args_json: &str) -> Value {
    let trimmed = args_json.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) => json!({ "value": other }),
        Err(_) => json!({}),
    }
}

fn normalize_interactions_tool_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut out = map.clone();
            out.entry("type".to_owned())
                .or_insert_with(|| Value::String("object".to_owned()));
            out.remove("$schema");
            Value::Object(out)
        }
        _ => json!({ "type": "object", "properties": {} }),
    }
}

// ============================================================================
// Direct `pi` / Native Google Interactions Pass-through + Rewrite Helper
// ============================================================================

pub struct NativeInteractionsRequest {
    pub body: Vec<u8>,
    pub spec: &'static GoogleAiPlanModelSpec,
    pub stream: bool,
    pub caller_system: Option<String>,
}

/// Validates and rewrites a native `pi` / Google Interactions API JSON payload for
/// `POST /v1/google-ai-plan/v1beta/interactions:createPerUserQuota` (and aliases):
/// - Validates model against the 4-model catalog (normalizing aliases).
/// - Enforces `store: false`, strips forbidden sampling params (`temperature`, `top_p`, `top_k`).
/// - Applies `config.system_prompt_mode` / `system_prompt_text` rewrite.
/// - Clamps `generation_config.thinking_level` to the model's supported range.
/// - Enforces 100 MiB body limit and 3,600 inline image limit.
pub fn prepare_native_interactions_request(
    raw_body: &[u8],
    config: &GoogleAiPlanConfig,
) -> Result<NativeInteractionsRequest, String> {
    if raw_body.len() > MAX_INTERACTIONS_BODY_BYTES {
        return Err("request body exceeds Google AI Plan 100 MiB limit".to_owned());
    }
    let mut val: Value =
        serde_json::from_slice(raw_body).map_err(|e| format!("invalid JSON body: {e}"))?;
    let obj = val
        .as_object_mut()
        .ok_or_else(|| "Interactions request body must be a JSON object".to_owned())?;

    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing required 'model' field".to_owned())?;
    let (spec, implied_effort) = resolve_google_ai_plan_model(raw_model).ok_or_else(|| {
        format!("{raw_model} is not available on the Google AI Ultra plan. Choose another model.")
    })?;
    obj.insert("model".to_owned(), Value::String(spec.id.to_owned()));

    // Interactions per-user quota is stateless only (`store: false`).
    obj.insert("store".to_owned(), Value::Bool(false));
    let client_stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(true);
    obj.insert("stream".to_owned(), Value::Bool(true));

    // Apply system_instruction rewrite.
    let incoming_sys = obj
        .get("system_instruction")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match config.apply_system_prompt_rewrite(incoming_sys.as_deref()) {
        Some(rewritten) => {
            obj.insert("system_instruction".to_owned(), Value::String(rewritten));
        }
        None => {
            obj.remove("system_instruction");
        }
    }

    // Clamp thinking_level and strip sampling params from generation_config.
    if let Some(gen_cfg) = obj
        .get_mut("generation_config")
        .and_then(Value::as_object_mut)
    {
        gen_cfg.remove("temperature");
        gen_cfg.remove("top_p");
        gen_cfg.remove("top_k");
        let requested_level = gen_cfg
            .get("thinking_level")
            .and_then(Value::as_str)
            .or(implied_effort);
        if requested_level.is_some() {
            let clamped = clamp_google_ai_plan_thinking_level(spec, requested_level);
            gen_cfg.insert(
                "thinking_level".to_owned(),
                Value::String(clamped.to_owned()),
            );
            gen_cfg
                .entry("thinking_summaries".to_owned())
                .or_insert_with(|| Value::String("auto".to_owned()));
        }
    } else if let Some(eff) = implied_effort {
        let clamped = clamp_google_ai_plan_thinking_level(spec, Some(eff));
        obj.insert(
            "generation_config".to_owned(),
            json!({
                "thinking_level": clamped,
                "thinking_summaries": "auto",
            }),
        );
    }

    // Count inline images across `input` steps.
    let img_count = count_interactions_images(obj.get("input"));
    if img_count > MAX_INTERACTIONS_IMAGES {
        return Err(format!(
            "request contains {img_count} images, exceeding Google AI Plan limit of {MAX_INTERACTIONS_IMAGES}"
        ));
    }

    let encoded = serde_json::to_vec(&val).map_err(|e| format!("serialize body failed: {e}"))?;
    if encoded.len() > MAX_INTERACTIONS_BODY_BYTES {
        return Err("rewritten request body exceeds Google AI Plan 100 MiB limit".to_owned());
    }
    Ok(NativeInteractionsRequest {
        body: encoded,
        spec,
        stream: client_stream,
        caller_system: incoming_sys,
    })
}

fn count_interactions_images(input: Option<&Value>) -> usize {
    let Some(steps) = input.and_then(Value::as_array) else {
        return 0;
    };
    let mut count = 0usize;
    for step in steps {
        let count_parts = |arr: &[Value]| -> usize {
            arr.iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("image"))
                .count()
        };
        if let Some(content) = step.get("content").and_then(Value::as_array) {
            count += count_parts(content);
        }
        if let Some(result) = step.get("result").and_then(Value::as_array) {
            count += count_parts(result);
        }
    }
    count
}

// ============================================================================
// Upstream SSE Decoder (`GoogleInteractionsUpstreamEventDecoder`)
// ============================================================================

#[derive(Debug)]
enum OpenStepState {
    Thought {
        block_index: u32,
        signature: String,
    },
    ModelOutput {
        block_index: u32,
    },
    FunctionCall {
        block_index: u32,
        call_id: String,
        emitted_args: bool,
    },
}

/// Decodes Google Interactions API SSE events (`step.start`, `step.delta`, `step.stop`,
/// `interaction.completed`, `error`, `[DONE]`) into canonical [`FlatStreamEvent`]s.
///
/// Fails closed in `finish()` if the stream closes before receiving `interaction.completed`.
#[derive(Debug)]
pub struct GoogleInteractionsUpstreamEventDecoder {
    ids: gateway_proto::wire::ResponseIds,
    model: String,
    account_id: Option<CompactString>,
    message_started: bool,
    next_block_index: u32,
    open_steps: HashMap<u64, OpenStepState>,
    completed_status: Option<String>,
    terminal_error: bool,
}

impl GoogleInteractionsUpstreamEventDecoder {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            ids: Default::default(),
            model: model.into(),
            account_id: None,
            message_started: false,
            next_block_index: 0,
            open_steps: HashMap::new(),
            completed_status: None,
            terminal_error: false,
        }
    }

    pub fn with_account_id(mut self, account_id: impl Into<CompactString>) -> Self {
        let acc = account_id.into();
        if !acc.is_empty() {
            self.account_id = Some(acc);
        }
        self
    }

    fn ensure_message_start(
        &mut self,
        interaction_id: Option<&str>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        if self.message_started {
            return;
        }
        self.message_started = true;
        let msg_id = self
            .ids
            .resolve(interaction_id.unwrap_or_default(), "msg_gap_", 0);
        out.push(FlatStreamEvent::MessageStart {
            message_id: msg_id,
            model: self.model.clone(),
            role: FlatRole::Assistant,
        });
    }

    fn close_step(&mut self, step_index: u64, out: &mut Vec<FlatStreamEvent>) {
        let Some(state) = self.open_steps.remove(&step_index) else {
            return;
        };
        match state {
            OpenStepState::Thought {
                block_index,
                signature,
            } => {
                let sig_trimmed = signature.trim();
                if !sig_trimmed.is_empty()
                    && !gateway_proto::wire::gemini::is_mock_thought_signature(sig_trimmed)
                    && !gateway_proto::wire::gemini::is_forged_gemini_thought_signature(sig_trimmed)
                {
                    let owner = self
                        .account_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("google-ai-plan");
                    gateway_proto::wire::gemini::record_gemini_signature_owner(sig_trimmed, owner);
                    out.push(FlatStreamEvent::ThinkingSignature {
                        index: block_index,
                        signature: VendorSignature::new(
                            VendorProto::Gemini,
                            self.account_id.clone(),
                            sig_trimmed.to_owned(),
                        ),
                    });
                }
            }
            OpenStepState::ModelOutput { .. } => {}
            OpenStepState::FunctionCall {
                block_index,
                call_id,
                emitted_args,
            } => {
                if !emitted_args {
                    out.push(FlatStreamEvent::ToolCallArgsDelta {
                        index: block_index,
                        call_id: Some(call_id.clone()),
                        partial_json: "{}".to_owned(),
                    });
                }
                out.push(FlatStreamEvent::ToolCallEnd {
                    index: block_index,
                    call_id: Some(call_id),
                });
            }
        }
    }
}

impl UpstreamEventDecoder for GoogleInteractionsUpstreamEventDecoder {
    fn decoder_name(&self) -> &'static str {
        "google_ai_plan_interactions_sse"
    }

    fn decode_chunk(
        &mut self,
        _event: Option<&str>,
        data: &str,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(());
        }
        if self.completed_status.is_some() || self.terminal_error {
            return Ok(());
        }

        let val: Value = serde_json::from_str(trimmed)?;
        self.decode_event_value(&val, out)
    }

    fn finish(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        self.finish_impl(out)
    }

    fn decode_json_events(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        if self.completed_status.is_none() && !self.terminal_error {
            self.decode_event_value(val, out)?;
        }
        self.finish_impl(out)
    }
}

impl GoogleInteractionsUpstreamEventDecoder {
    fn decode_event_value(
        &mut self,
        val: &Value,
        out: &mut Vec<FlatStreamEvent>,
    ) -> Result<(), DecodeError> {
        let event_type = val.get("event_type").and_then(Value::as_str).unwrap_or("");

        match event_type {
            "step.start" => {
                self.ensure_message_start(None, out);
                let step_index = val.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(step) = val.get("step").and_then(Value::as_object) else {
                    return Ok(());
                };
                let step_type = step.get("type").and_then(Value::as_str).unwrap_or("");
                match step_type {
                    "thought" => {
                        let block_index = self.next_block_index;
                        self.next_block_index += 1;
                        let init_sig = step
                            .get("signature")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        out.push(FlatStreamEvent::ThinkingStart {
                            index: block_index,
                            item_id: None,
                        });
                        if let Some(summary) = step.get("summary").and_then(Value::as_array) {
                            for part in summary {
                                if part.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            out.push(FlatStreamEvent::ThinkingDelta {
                                                index: block_index,
                                                text: t.to_owned(),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        self.open_steps.insert(
                            step_index,
                            OpenStepState::Thought {
                                block_index,
                                signature: init_sig,
                            },
                        );
                    }
                    "model_output" => {
                        let block_index = self.next_block_index;
                        self.next_block_index += 1;
                        if let Some(content) = step.get("content").and_then(Value::as_array) {
                            for part in content {
                                if part.get("type").and_then(Value::as_str) == Some("text") {
                                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                                        if !t.is_empty() {
                                            out.push(FlatStreamEvent::TextDelta {
                                                index: block_index,
                                                text: t.to_owned(),
                                                phase: None,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        self.open_steps
                            .insert(step_index, OpenStepState::ModelOutput { block_index });
                    }
                    "function_call" => {
                        let block_index = self.next_block_index;
                        self.next_block_index += 1;
                        let raw_id = step.get("id").and_then(Value::as_str).unwrap_or_default();
                        let call_id = self.ids.resolve(raw_id, "call_", block_index as usize);
                        let name = step
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        out.push(FlatStreamEvent::ToolCallStart {
                            index: block_index,
                            call_id: call_id.clone(),
                            name,
                            signature: None,
                            is_custom: false,
                            namespace: None,
                        });
                        let mut emitted_args = false;
                        if let Some(args_val) = step.get("arguments") {
                            if let Some(obj) = args_val.as_object() {
                                if !obj.is_empty() {
                                    if let Ok(json_str) = serde_json::to_string(args_val) {
                                        out.push(FlatStreamEvent::ToolCallArgsDelta {
                                            index: block_index,
                                            call_id: Some(call_id.clone()),
                                            partial_json: json_str,
                                        });
                                        emitted_args = true;
                                    }
                                }
                            } else if let Some(s) = args_val.as_str() {
                                if !s.is_empty() {
                                    out.push(FlatStreamEvent::ToolCallArgsDelta {
                                        index: block_index,
                                        call_id: Some(call_id.clone()),
                                        partial_json: s.to_owned(),
                                    });
                                    emitted_args = true;
                                }
                            }
                        }
                        self.open_steps.insert(
                            step_index,
                            OpenStepState::FunctionCall {
                                block_index,
                                call_id,
                                emitted_args,
                            },
                        );
                    }
                    _ => {}
                }
            }
            "step.delta" => {
                let step_index = val.get("index").and_then(Value::as_u64).unwrap_or(0);
                let Some(delta) = val.get("delta").and_then(Value::as_object) else {
                    return Ok(());
                };
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                let Some(state) = self.open_steps.get_mut(&step_index) else {
                    return Ok(());
                };
                match (delta_type, state) {
                    ("text", OpenStepState::ModelOutput { block_index }) => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                out.push(FlatStreamEvent::TextDelta {
                                    index: *block_index,
                                    text: text.to_owned(),
                                    phase: None,
                                });
                            }
                        }
                    }
                    ("thought_summary", OpenStepState::Thought { block_index, .. }) => {
                        if let Some(content) = delta.get("content").and_then(Value::as_object) {
                            if content.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(text) = content.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        out.push(FlatStreamEvent::ThinkingDelta {
                                            index: *block_index,
                                            text: text.to_owned(),
                                        });
                                    }
                                }
                            }
                        }
                    }
                    ("thought_signature", OpenStepState::Thought { signature, .. }) => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                            signature.push_str(sig);
                        }
                    }
                    (
                        "arguments_delta",
                        OpenStepState::FunctionCall {
                            block_index,
                            call_id,
                            emitted_args,
                        },
                    ) => {
                        if let Some(args) = delta.get("arguments").and_then(Value::as_str) {
                            if !args.is_empty() {
                                *emitted_args = true;
                                out.push(FlatStreamEvent::ToolCallArgsDelta {
                                    index: *block_index,
                                    call_id: Some(call_id.clone()),
                                    partial_json: args.to_owned(),
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            "step.stop" => {
                let step_index = val.get("index").and_then(Value::as_u64).unwrap_or(0);
                self.close_step(step_index, out);
            }
            "interaction.completed" => {
                // Close any lingering open steps deterministically before emitting Stop.
                let open_keys: Vec<u64> = {
                    let mut keys: Vec<u64> = self.open_steps.keys().copied().collect();
                    keys.sort_unstable();
                    keys
                };
                for k in open_keys {
                    self.close_step(k, out);
                }

                let interaction = val.get("interaction").and_then(Value::as_object);
                let interaction_id = interaction
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str);
                self.ensure_message_start(interaction_id, out);

                if let Some(usage) = interaction
                    .and_then(|i| i.get("usage"))
                    .and_then(Value::as_object)
                {
                    let total_in = usage
                        .get("total_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cached = usage
                        .get("total_cached_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total_out = usage
                        .get("total_output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let thought = usage
                        .get("total_thought_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    out.push(FlatStreamEvent::Usage(FlatUsage {
                        input_tokens: Some(total_in.saturating_sub(cached)),
                        output_tokens: Some(total_out.saturating_add(thought)),
                        cache_read_input_tokens: Some(cached),
                        cache_creation_input_tokens: Some(0),
                        cache_creation_5m_tokens: None,
                        cache_creation_1h_tokens: None,
                        reasoning_tokens: Some(thought),
                        ..FlatUsage::default()
                    }));
                }

                let status = interaction
                    .and_then(|i| i.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("failed")
                    .to_owned();
                self.completed_status = Some(status.clone());
                match status.as_str() {
                    "completed" => out.push(FlatStreamEvent::Stop {
                        reason: FlatStopReason::EndTurn,
                        stop_sequence: None,
                        safeguard_results: None,
                    }),
                    "requires_action" => out.push(FlatStreamEvent::Stop {
                        reason: FlatStopReason::ToolUse,
                        stop_sequence: None,
                        safeguard_results: None,
                    }),
                    "incomplete" => out.push(FlatStreamEvent::Stop {
                        reason: FlatStopReason::MaxTokens,
                        stop_sequence: None,
                        safeguard_results: None,
                    }),
                    other => {
                        self.terminal_error = true;
                        out.push(FlatStreamEvent::Error(CanonicalStreamError {
                            code: CompactString::const_new("upstream_interaction_failed"),
                            message: format!("Interaction ended with status {other}"),
                            status: 502,
                            retryable: false,
                            is_context_length_exceeded: false,
                        }));
                    }
                }
            }
            "error" => {
                self.terminal_error = true;
                let err_msg = val
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Google stream error")
                    .to_owned();
                let err_code = val
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("google_stream_error");
                let err_code_lower = err_code.to_ascii_lowercase();
                let err_msg_lower = err_msg.to_ascii_lowercase();
                let status = if err_code == "invalid_request" {
                    400
                } else if err_code == "too_many_requests" {
                    429
                } else if matches!(
                    err_code_lower.as_str(),
                    "unavailable"
                        | "service_unavailable"
                        | "overloaded"
                        | "overloaded_error"
                        | "model_capacity_exhausted"
                ) || err_msg_lower.contains("high demand")
                    || err_msg_lower.contains("currently unavailable")
                    || err_msg_lower.contains("temporarily unavailable")
                    || err_msg_lower.contains("service unavailable")
                    || err_msg_lower.contains("overloaded")
                {
                    503
                } else {
                    502
                };
                out.push(FlatStreamEvent::Error(CanonicalStreamError {
                    code: CompactString::from(err_code),
                    message: err_msg,
                    status,
                    retryable: status == 429 || status >= 500,
                    is_context_length_exceeded: false,
                }));
            }
            _ => {}
        }

        Ok(())
    }

    fn finish_impl(&mut self, out: &mut Vec<FlatStreamEvent>) -> Result<(), DecodeError> {
        if self.terminal_error || self.completed_status.is_some() {
            return Ok(());
        }
        // Fail closed: stream closed before `interaction.completed`.
        out.push(FlatStreamEvent::Error(CanonicalStreamError {
            code: CompactString::const_new("truncated_stream"),
            message: "Google stream ended before interaction.completed".to_owned(),
            status: 502,
            retryable: true,
            is_context_length_exceeded: false,
        }));
        Ok(())
    }
}

// ============================================================================
// Official Error Classifier (`google-interactions-errors.ts`)
// ============================================================================

/// Semantic category of an error returned by `:createPerUserQuota`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoogleInteractionsErrorKind {
    /// Per-minute rate limit (retryable / switchable).
    RateLimitPerMinute,
    /// Daily quota exhausted on this model for this account (do not retry same account on same model).
    DailyLimitReached,
    /// Model not included on Google AI Ultra plan (429 limit=0 or 400 not supported for per-user quota).
    ModelNotOnPlan,
    /// 401 or 403 ACCESS_TOKEN_SCOPE_INSUFFICIENT (account needs OAuth re-sign-in).
    ReauthRequired,
    /// 403 SERVICE_DISABLED / oauth client is not authorized (client kill-switch).
    ServiceDisabled,
    /// 402 or generic 403 (account does not have an eligible Google AI Ultra plan).
    PlanIneligible,
    /// Any other upstream error.
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ClassifiedGoogleInteractionsError {
    pub message: String,
    pub is_final: bool,
    pub kind: GoogleInteractionsErrorKind,
    pub retry_after_secs: Option<u64>,
}

#[derive(Debug, Default)]
struct ParsedErrorBody {
    message: String,
    reason: Option<String>,
    per_day_quota: Option<Option<u64>>,
}

/// Classifies a non-2xx HTTP error response from Google Interactions API `:createPerUserQuota`.
///
/// Handles all 3 wire shapes:
/// 1. JSON object (`{ "error": { ... } }`)
/// 2. JSON array (`[ { "error": { ... } } ]`)
/// 3. SSE `event: error\ndata: {...}` frame
pub fn classify_google_interactions_error(
    status: u16,
    headers: &HeaderMap,
    body: &str,
    model_id: &str,
) -> ClassifiedGoogleInteractionsError {
    let parsed = parse_error_body(body);
    let retry_after_secs = parse_retry_after_secs(headers);
    let compose = |hint: Option<&str>| -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(3);
        let status_str = status.to_string();
        parts.push(status_str.as_str());
        if !parsed.message.is_empty() {
            parts.push(parsed.message.as_str());
        }
        if let Some(h) = hint {
            if !h.is_empty() {
                parts.push(h);
            }
        }
        parts.join(" ")
    };

    if status == 429 {
        let daily_message = DAILY_MESSAGE_RE.is_match(&parsed.message);
        let per_day_caps = PER_DAY_MESSAGE_RE.captures(&parsed.message);
        if !daily_message && per_day_caps.is_none() && parsed.per_day_quota.is_none() {
            return ClassifiedGoogleInteractionsError {
                message: compose(None),
                is_final: false,
                kind: GoogleInteractionsErrorKind::RateLimitPerMinute,
                retry_after_secs,
            };
        }
        let zero_from_quota = matches!(parsed.per_day_quota, Some(Some(0)));
        let zero_from_msg = per_day_caps
            .as_ref()
            .and_then(|c| c.get(1))
            .is_some_and(|m| m.as_str() == "0");
        if zero_from_quota || zero_from_msg {
            let hint = not_on_plan_hint(model_id);
            return ClassifiedGoogleInteractionsError {
                message: compose(Some(&hint)),
                is_final: true,
                kind: GoogleInteractionsErrorKind::ModelNotOnPlan,
                retry_after_secs,
            };
        }
        let reset = if daily_message {
            String::new()
        } else {
            format_reset_suffix(retry_after_secs)
        };
        let hint = format!(
            "Daily limit reached for {model_id}{reset}: switch to another model, or use a Gemini API key."
        );
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(&hint)),
            is_final: true,
            kind: GoogleInteractionsErrorKind::DailyLimitReached,
            retry_after_secs,
        };
    }

    if status == 400 && NOT_SUPPORTED_PER_USER_RE.is_match(&parsed.message) {
        let hint = not_on_plan_hint(model_id);
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(&hint)),
            is_final: false,
            kind: GoogleInteractionsErrorKind::ModelNotOnPlan,
            retry_after_secs,
        };
    }

    if status == 401 {
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(SIGN_IN_AGAIN_HINT)),
            is_final: false,
            kind: GoogleInteractionsErrorKind::ReauthRequired,
            retry_after_secs,
        };
    }

    if status == 403
        && (parsed.reason.as_deref() == Some("ACCESS_TOKEN_SCOPE_INSUFFICIENT")
            || INSUFFICIENT_SCOPES_RE.is_match(&parsed.message))
    {
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(SIGN_IN_AGAIN_HINT)),
            is_final: false,
            kind: GoogleInteractionsErrorKind::ReauthRequired,
            retry_after_secs,
        };
    }

    if status == 403
        && (parsed.reason.as_deref() == Some("SERVICE_DISABLED")
            || OAUTH_CLIENT_NOT_AUTH_RE.is_match(&parsed.message))
    {
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(
                "The Google AI Ultra plan is currently unavailable in pi.",
            )),
            is_final: false,
            kind: GoogleInteractionsErrorKind::ServiceDisabled,
            retry_after_secs,
        };
    }

    if status == 402 || status == 403 {
        let hint = format!(
            "Your Google account does not have an eligible Google AI Ultra plan. Upgrade at {PLANS_URL}, or use a Gemini API key."
        );
        return ClassifiedGoogleInteractionsError {
            message: compose(Some(&hint)),
            is_final: false,
            kind: GoogleInteractionsErrorKind::PlanIneligible,
            retry_after_secs,
        };
    }

    ClassifiedGoogleInteractionsError {
        message: compose(None),
        is_final: false,
        kind: GoogleInteractionsErrorKind::Other,
        retry_after_secs,
    }
}

fn not_on_plan_hint(model_id: &str) -> String {
    format!("{model_id} is not available on the Google AI Ultra plan. Choose another model.")
}

fn parse_retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    let val: f64 = raw.parse().ok()?;
    if val.is_finite() && val > 0.0 {
        Some(val.ceil() as u64)
    } else {
        None
    }
}

fn format_reset_suffix(retry_after_secs: Option<u64>) -> String {
    let Some(secs) = retry_after_secs.filter(|&s| s > 0) else {
        return String::new();
    };
    let total_minutes = secs.div_ceil(60);
    let hours = total_minutes / 60;
    let minutes = total_minutes % 60;
    if hours > 0 {
        format!(" (resets in {hours}h {minutes}m)")
    } else {
        format!(" (resets in {minutes}m)")
    }
}

fn parse_error_body(body: &str) -> ParsedErrorBody {
    let trimmed = body.trim();
    let json_candidate = if trimmed.starts_with('{') || trimmed.starts_with('[') {
        Some(trimmed)
    } else {
        trimmed
            .lines()
            .find(|line| line.starts_with("data:"))
            .map(|line| line[5..].trim())
    };
    let Some(candidate) = json_candidate else {
        return ParsedErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let Ok(parsed) = serde_json::from_str::<Value>(candidate) else {
        return ParsedErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let first = match &parsed {
        Value::Array(arr) => arr.first(),
        other => Some(other),
    };
    let Some(err_obj) = first
        .and_then(|v| v.get("error"))
        .and_then(Value::as_object)
    else {
        return ParsedErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };
    let Some(msg) = err_obj.get("message").and_then(Value::as_str) else {
        return ParsedErrorBody {
            message: trimmed.to_owned(),
            ..Default::default()
        };
    };

    let mut reason: Option<String> = None;
    let mut per_day_quota: Option<Option<u64>> = None;

    if let Some(details) = err_obj.get("details").and_then(Value::as_array) {
        for detail in details {
            let Some(d_obj) = detail.as_object() else {
                continue;
            };
            let dtype = d_obj.get("@type").and_then(Value::as_str).unwrap_or("");
            if reason.is_none() && dtype.ends_with("google.rpc.ErrorInfo") {
                if let Some(r) = d_obj.get("reason").and_then(Value::as_str) {
                    reason = Some(r.to_owned());
                }
            }
            if per_day_quota.is_none() && dtype.ends_with("google.rpc.QuotaFailure") {
                if let Some(violations) = d_obj.get("violations").and_then(Value::as_array) {
                    for v in violations {
                        let qid = v.get("quotaId").and_then(Value::as_str).unwrap_or("");
                        if qid.contains("PerDay") {
                            let parsed_limit = match v.get("quotaValue") {
                                Some(Value::Number(n)) => n.as_u64(),
                                Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
                                _ => None,
                            };
                            per_day_quota = Some(parsed_limit);
                            break;
                        }
                    }
                }
            }
        }
    }

    ParsedErrorBody {
        message: msg.to_owned(),
        reason,
        per_day_quota,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        FlatItem, FlatMedia, FlatToolDef, NormalizedFlatRequest, RoutingFacts, SystemDirective,
        TargetChannel, WireProtocol,
    };
    use std::sync::Arc;

    fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for &(k, v) in pairs {
            h.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    #[test]
    fn header_and_idle_timeouts_default_none_and_follow_gemini_scheduler_unless_explicit() {
        assert_eq!(DEFAULT_HEADER_TIMEOUT_MS, 180_000);
        assert_eq!(DEFAULT_STREAM_IDLE_TIMEOUT_MS, 180_000);
        let empty = GoogleAiPlanConfig::from_routing_json(&json!({}));
        assert_eq!(empty.header_timeout_ms, None);
        assert_eq!(empty.stream_idle_timeout_ms, None);
        assert_eq!(empty.effective_header_timeout_ms(&json!({})), 180_000);
        assert_eq!(empty.effective_stream_idle_timeout_ms(&json!({})), 180_000);

        // Inherits `gemini.pool.{first_byte_timeout_ms,idle_timeout_ms}` (or vendor scheduler).
        let pool_only = json!({
            "gemini": {
                "pool": {
                    "first_byte_timeout_ms": 240_000,
                    "idle_timeout_ms": 260_000
                }
            }
        });
        let cfg_pool = GoogleAiPlanConfig::from_routing_json(&pool_only);
        assert_eq!(cfg_pool.header_timeout_ms, None);
        assert_eq!(cfg_pool.stream_idle_timeout_ms, None);
        assert_eq!(cfg_pool.effective_header_timeout_ms(&pool_only), 240_000);
        assert_eq!(
            cfg_pool.effective_stream_idle_timeout_ms(&pool_only),
            260_000
        );

        let vendor_only = json!({
            "vendors": {
                "google": {
                    "scheduler": {
                        "first_byte_timeout_ms": 210_000,
                        "stream_idle_timeout_ms": 220_000
                    }
                }
            }
        });
        let cfg_vendor = GoogleAiPlanConfig::from_routing_json(&vendor_only);
        assert_eq!(
            cfg_vendor.effective_header_timeout_ms(&vendor_only),
            210_000
        );
        assert_eq!(
            cfg_vendor.effective_stream_idle_timeout_ms(&vendor_only),
            220_000
        );

        // An explicit header/idle timeout wins, including 120_000 (no longer a magic legacy sentinel).
        let explicit = json!({"gemini": {
            "pool": {"first_byte_timeout_ms": 300_000, "idle_timeout_ms": 300_000},
            "official_forward": {"header_timeout_ms": 60_000, "stream_idle_timeout_ms": 45_000}
        }});
        let cfg_exp = GoogleAiPlanConfig::from_routing_json(&explicit);
        assert_eq!(cfg_exp.header_timeout_ms, Some(60_000));
        assert_eq!(cfg_exp.stream_idle_timeout_ms, Some(45_000));
        assert_eq!(cfg_exp.effective_header_timeout_ms(&explicit), 60_000);
        assert_eq!(cfg_exp.effective_stream_idle_timeout_ms(&explicit), 45_000);

        let exact_120s = json!({"gemini": {
            "pool": {"first_byte_timeout_ms": 180_000},
            "official_forward": {"header_timeout_ms": 120_000}
        }});
        let cfg_120s = GoogleAiPlanConfig::from_routing_json(&exact_120s);
        assert_eq!(cfg_120s.header_timeout_ms, Some(120_000));
        assert_eq!(cfg_120s.effective_header_timeout_ms(&exact_120s), 120_000);

        // Clearing via null restores inheritance.
        let cleared = cfg_120s
            .apply_validated_patch(
                &json!({"header_timeout_ms": null, "stream_idle_timeout_ms": null}),
            )
            .unwrap();
        assert_eq!(cleared.header_timeout_ms, None);
        assert_eq!(cleared.stream_idle_timeout_ms, None);
        assert_eq!(cleared.effective_header_timeout_ms(&exact_120s), 180_000);

        let huge = json!({"gemini": {"pool": {"first_byte_timeout_ms": 3_600_000}}});
        assert_eq!(
            GoogleAiPlanConfig::from_routing_json(&huge).effective_header_timeout_ms(&huge),
            MAX_HEADER_TIMEOUT_MS
        );
    }

    #[test]
    fn catalog_and_thinking_level_clamping_match_pi_12614() {
        let (hydrogen, eff) = resolve_google_ai_plan_model("gemini-4-hydrogen").unwrap();
        assert_eq!(hydrogen.id, "gemini-4-hydrogen");
        assert_eq!(eff, None);
        assert_eq!(
            clamp_google_ai_plan_thinking_level(hydrogen, Some("off")),
            "low"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(hydrogen, Some("minimal")),
            "low"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(hydrogen, Some("xhigh")),
            "xhigh"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(hydrogen, Some("max")),
            "xhigh"
        );

        let (carbon, _) = resolve_google_ai_plan_model("models/gemini-4-carbon").unwrap();
        assert_eq!(
            clamp_google_ai_plan_thinking_level(carbon, Some("off")),
            "low"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(carbon, Some("xhigh")),
            "high"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(carbon, Some("max")),
            "high"
        );

        let (flash, implied) =
            resolve_google_ai_plan_model("gemini-3.5-flash-lite-thinking-high").unwrap();
        assert_eq!(flash.id, "gemini-3.5-flash-lite");
        assert_eq!(implied, Some("high"));
        assert_eq!(
            clamp_google_ai_plan_thinking_level(flash, Some("off")),
            "minimal"
        );
        assert_eq!(
            clamp_google_ai_plan_thinking_level(flash, Some("xhigh")),
            "high"
        );

        assert!(resolve_google_ai_plan_model("gemini-2.5-pro").is_none());

        for (raw, expected_eff) in [
            ("gemini-helium", None),
            ("gemini-Helium", None),
            ("gemini-4-helium", None),
            ("gemini-4-Helium", None),
            ("models/gemini-4-Helium", None),
            ("google-ai-plan/gemini-4-helium-high", Some("high")),
            ("gemini-4-Helium-thinking-xhigh", Some("xhigh")),
            ("gemini-helium-minimal", Some("minimal")),
        ] {
            let (helium, eff) = resolve_google_ai_plan_model(raw).expect(raw);
            assert_eq!(helium.id, "gemini-helium");
            assert_eq!(eff, expected_eff);
            assert_eq!(
                clamp_google_ai_plan_thinking_level(helium, Some("off")),
                "minimal"
            );
            assert_eq!(
                clamp_google_ai_plan_thinking_level(helium, Some("minimal")),
                "minimal"
            );
            assert_eq!(
                clamp_google_ai_plan_thinking_level(helium, Some("xhigh")),
                "xhigh"
            );
            assert_eq!(
                clamp_google_ai_plan_thinking_level(helium, Some("max")),
                "xhigh"
            );
        }
    }

    #[test]
    fn config_validation_masks_secret_and_rejects_bad_headers_or_urls() {
        let base = GoogleAiPlanConfig::default();
        let pub_json = base.to_public_json();
        assert_eq!(pub_json["oauth_client_id"], "");
        assert_eq!(pub_json["oauth_client_secret"], "");
        assert_eq!(pub_json["oauth_client_configured"], false);

        let updated = base
            .apply_validated_patch(&json!({
                "enabled": true,
                "default_transport": "auto_fallback",
                "oauth_client_id": "custom-client.apps.googleusercontent.com",
                "oauth_client_secret": "custom-secret-123",
                "user_agent": "vm2api-pi/1.0.0",
                "custom_headers": { "X-Custom-Tag": "ultra" },
                "system_prompt_mode": "prepend",
                "system_prompt_text": "Be concise."
            }))
            .unwrap();
        assert_eq!(updated.oauth_client_secret, "custom-secret-123");
        assert_eq!(
            updated.to_public_json()["oauth_client_secret"],
            GOOGLE_AI_PLAN_SECRET_MASK
        );
        assert_eq!(updated.to_public_json()["oauth_client_configured"], true);
        assert_eq!(updated.to_public_json()["has_custom_oauth_secret"], true);

        // Posting masked sentinel preserves the custom secret.
        let preserved = updated
            .apply_validated_patch(&json!({
                "oauth_client_secret": GOOGLE_AI_PLAN_SECRET_MASK,
                "user_agent": "vm2api-pi/1.0.1"
            }))
            .unwrap();
        assert_eq!(preserved.oauth_client_secret, "custom-secret-123");
        assert_eq!(preserved.user_agent, "vm2api-pi/1.0.1");

        // Reject forbidden headers & non-https remote URLs.
        assert!(
            base.apply_validated_patch(&json!({
                "custom_headers": { "Authorization": "Bearer hijack" }
            }))
            .is_err()
        );
        assert!(
            base.apply_validated_patch(&json!({
                "base_url": "http://example.com/v1beta"
            }))
            .is_err()
        );
        // Loopback http is allowed for local testing/mock.
        assert!(
            base.apply_validated_patch(&json!({
                "base_url": "http://127.0.0.1:18080/v1beta/"
            }))
            .is_ok()
        );
    }

    #[test]
    fn builder_builds_stateless_interactions_with_thought_sentinel_and_no_sampling_params() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-hydrogen",
            true,
        ));
        req.directives
            .push(SystemDirective::custom_leading("Base sys"));
        req.params.temperature = Some(0.9);
        req.params.top_p = Some(0.8);
        req.params.top_k = Some(40);
        req.params.max_tokens = Some(4096);
        req.params.thinking = ThinkingMode::Disabled; // Must clamp to "low" for Gemini 4!
        req.tools.push(FlatToolDef::function(
            "read_file",
            Some("Read a file".to_owned()),
            json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        ));
        req.items.push(FlatItem::user_text(0, "Check Cargo.toml"));
        // Assistant tool call WITHOUT prior signed thought -> builder MUST emit sentinel thought step!
        req.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "call_1".to_owned(),
                name: "read_file".to_owned(),
                args_json: r#"{"path":"Cargo.toml"}"#.to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req.items.push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "call_1".to_owned(),
                tool_name: None, // Must reverse-resolve from ToolCall
                output_text: "[package]\nname = \"demo\"".to_owned(),
                attachments: vec![FlatMedia {
                    kind: MediaKind::Image,
                    media_type: CompactString::const_new("image/png"),
                    source: MediaSource::Base64 {
                        data: "AAAA".to_owned(),
                    },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                }],
                is_error: false,
                loaded_tools: vec![],
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });

        let cfg = GoogleAiPlanConfig::default()
            .apply_validated_patch(&json!({
                "enabled": true,
                "user_agent": "pi/0.68.0",
                "custom_headers": { "X-Client-App": "vm2api" },
                "system_prompt_mode": "prepend",
                "system_prompt_text": "Official prefix"
            }))
            .unwrap();
        let builder = GoogleInteractionsBuilder::new(cfg);
        let draft = AttemptDraft::from_shared(Arc::new(req));
        let ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "env-1");

        let out = builder.fill(&draft, &ctx).unwrap();
        assert_eq!(out.endpoint_path.as_str(), INTERACTIONS_CREATE_PATH);
        assert_eq!(out.headers.get(USER_AGENT).unwrap(), "pi/0.68.0");
        assert_eq!(out.headers.get("x-client-app").unwrap(), "vm2api");

        let json_val = serde_json::to_value(&out.payload).unwrap();
        assert_eq!(json_val["model"], "gemini-4-hydrogen");
        assert_eq!(json_val["store"], false);
        assert_eq!(json_val["stream"], true);
        assert_eq!(
            json_val["system_instruction"],
            "Official prefix\n\nBase sys"
        );
        assert_eq!(json_val["generation_config"]["thinking_level"], "low");
        assert_eq!(json_val["generation_config"]["thinking_summaries"], "auto");
        assert_eq!(json_val["generation_config"]["max_output_tokens"], 4096);
        assert!(json_val["generation_config"].get("temperature").is_none());
        assert!(json_val["generation_config"].get("top_p").is_none());
        assert!(json_val["generation_config"].get("top_k").is_none());

        let steps = json_val["input"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0]["type"], "user_input");
        assert_eq!(steps[1]["type"], "thought");
        assert_eq!(steps[1]["signature"], SKIP_THOUGHT_SIGNATURE_VALIDATOR);
        assert_eq!(steps[2]["type"], "function_call");
        assert_eq!(steps[2]["name"], "read_file");
        assert_eq!(steps[3]["type"], "function_result");
        assert_eq!(steps[3]["name"], "read_file");
        assert!(steps[3]["result"].is_array());
        assert_eq!(steps[3]["result"][1]["type"], "image");
    }

    #[test]
    fn decoder_handles_thought_text_toolcall_usage_and_fails_closed_on_truncation() {
        let mut dec = GoogleInteractionsUpstreamEventDecoder::new("gemini-4-hydrogen")
            .with_account_id("env-1");
        let mut events = Vec::new();
        let frames = [
            r#"{"event_type":"step.start","index":0,"step":{"type":"thought"}}"#,
            r#"{"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"Thinking..."}}}"#,
            r#"{"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":"sig_part_1_"}}"#,
            r#"{"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":"sig_part_2"}}"#,
            r#"{"event_type":"step.stop","index":0}"#,
            r#"{"event_type":"step.start","index":1,"step":{"type":"model_output"}}"#,
            r#"{"event_type":"step.delta","index":1,"delta":{"type":"text","text":"Hello world"}}"#,
            r#"{"event_type":"step.stop","index":1}"#,
            r#"{"event_type":"step.start","index":2,"step":{"type":"function_call","id":"fc_1","name":"ls"}}"#,
            r#"{"event_type":"step.delta","index":2,"delta":{"type":"arguments_delta","arguments":"{\"dir\":\".\"}"}}"#,
            r#"{"event_type":"step.stop","index":2}"#,
            r#"{"event_type":"interaction.completed","interaction":{"id":"inter_99","status":"requires_action","usage":{"total_input_tokens":1000,"total_cached_tokens":200,"total_output_tokens":50,"total_thought_tokens":30,"total_tokens":1080}}}"#,
        ];
        for f in frames {
            dec.decode_chunk(None, f, &mut events).unwrap();
        }
        dec.finish(&mut events).unwrap();

        let mut collector = gateway_ir::FlatResultCollector::new();
        collector.extend_events(events);
        let collected = collector.finish().unwrap();
        assert_eq!(collected.stop_reason, FlatStopReason::ToolUse);
        assert_eq!(collected.usage.input_tokens, Some(800));
        assert_eq!(collected.usage.output_tokens, Some(80));
        assert_eq!(collected.usage.cache_read_input_tokens, Some(200));
        assert_eq!(collected.usage.reasoning_tokens, Some(30));
        assert_eq!(collected.blocks.len(), 3);
        match &collected.blocks[0] {
            FlatBlock::Thinking {
                text, signature, ..
            } => {
                assert_eq!(text.as_deref(), Some("Thinking..."));
                assert_eq!(
                    signature.as_ref().map(|s| s.raw_signature.as_str()),
                    Some("sig_part_1_sig_part_2")
                );
            }
            other => panic!("expected Thinking, got {other:?}"),
        }

        // Truncated stream (no interaction.completed) MUST fail closed!
        let mut trunc = GoogleInteractionsUpstreamEventDecoder::new("gemini-4-hydrogen");
        let mut trunc_events = Vec::new();
        trunc
            .decode_chunk(
                None,
                r#"{"event_type":"step.start","index":0,"step":{"type":"model_output"}}"#,
                &mut trunc_events,
            )
            .unwrap();
        trunc
            .decode_chunk(
                None,
                r#"{"event_type":"step.delta","index":0,"delta":{"type":"text","text":"partial"}}"#,
                &mut trunc_events,
            )
            .unwrap();
        trunc.finish(&mut trunc_events).unwrap();
        assert!(
            trunc_events.iter().any(
                |e| matches!(e, FlatStreamEvent::Error(err) if err.code == "truncated_stream" && err.status == 502)
            )
        );
    }

    #[test]
    fn google_interactions_sse_error_maps_unavailable_and_overload_to_503() {
        for (payload, expected_status, expected_retryable) in [
            (
                r#"{"event_type":"error","error":{"code":"unavailable","message":"Upstream busy"}}"#,
                503,
                true,
            ),
            (
                r#"{"event_type":"error","error":{"code":"internal_error","message":"This model is currently experiencing high demand."}}"#,
                503,
                true,
            ),
            (
                r#"{"event_type":"error","error":{"code":"invalid_request","message":"Bad input"}}"#,
                400,
                false,
            ),
            (
                r#"{"event_type":"error","error":{"code":"too_many_requests","message":"Rate limited"}}"#,
                429,
                true,
            ),
            (
                r#"{"event_type":"error","error":{"code":"internal_error","message":"Unexpected backend failure"}}"#,
                502,
                true,
            ),
        ] {
            let mut dec = GoogleInteractionsUpstreamEventDecoder::new("gemini-4-hydrogen");
            let mut events = Vec::new();
            dec.decode_chunk(Some("error"), payload, &mut events)
                .unwrap();
            let err = events
                .into_iter()
                .find_map(|e| match e {
                    FlatStreamEvent::Error(err) => Some(err),
                    _ => None,
                })
                .expect("expected decoded SSE error event");
            assert_eq!(err.status, expected_status, "payload={payload}");
            assert_eq!(err.retryable, expected_retryable, "payload={payload}");
        }
    }

    #[test]
    fn error_classifier_matches_all_pi_12614_cases() {
        // 1. Daily limit message (already includes reset time)
        let daily_body = r#"{"error":{"code":"too_many_requests","message":"You've reached today's AI Ultra limit for gemini-4-hydrogen in third-party apps. Your daily limit refreshes in 5 hours, 18 minutes. Until then, you can switch to other models."}}"#;
        let res = classify_google_interactions_error(
            429,
            &headers_with(&[("retry-after", "19104")]),
            daily_body,
            "gemini-4-hydrogen",
        );
        assert!(res.is_final);
        assert_eq!(res.kind, GoogleInteractionsErrorKind::DailyLimitReached);
        assert_eq!(
            res.message,
            "429 You've reached today's AI Ultra limit for gemini-4-hydrogen in third-party apps. Your daily limit refreshes in 5 hours, 18 minutes. Until then, you can switch to other models. Daily limit reached for gemini-4-hydrogen: switch to another model, or use a Gemini API key."
        );

        // 2. Per-day QuotaFailure + Retry-After reset formatting
        let per_day = r#"{"error":{"message":"Resource exhausted.","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"1000000"}]}]}}"#;
        let res = classify_google_interactions_error(
            429,
            &headers_with(&[("retry-after", "19104")]),
            per_day,
            "gemini-4-hydrogen",
        );
        assert!(res.is_final);
        assert_eq!(
            res.message,
            "429 Resource exhausted. Daily limit reached for gemini-4-hydrogen (resets in 5h 19m): switch to another model, or use a Gemini API key."
        );

        // 3. Daily limit of zero -> not on plan
        let zero_quota = r#"{"error":{"message":"Resource exhausted.","details":[{"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"quotaId":"GenerateRequestsPerDayPerUserPerModel","quotaValue":"0"}]}]}}"#;
        let res = classify_google_interactions_error(
            429,
            &HeaderMap::new(),
            zero_quota,
            "gemini-4-hydrogen",
        );
        assert!(res.is_final);
        assert_eq!(res.kind, GoogleInteractionsErrorKind::ModelNotOnPlan);
        assert!(
            res.message
                .contains("gemini-4-hydrogen is not available on the Google AI Ultra plan.")
        );

        // 4. Per-minute 429 -> non-final
        let res = classify_google_interactions_error(
            429,
            &HeaderMap::new(),
            r#"{"error":{"message":"Too many requests."}}"#,
            "gemini-4-hydrogen",
        );
        assert!(!res.is_final);
        assert_eq!(res.kind, GoogleInteractionsErrorKind::RateLimitPerMinute);

        // 5. 401 JSON array -> reauth
        let res = classify_google_interactions_error(
            401,
            &HeaderMap::new(),
            r#"[{"error":{"code":401,"message":"Request had invalid authentication credentials.","status":"UNAUTHENTICATED"}}]"#,
            "gemini-4-hydrogen",
        );
        assert_eq!(res.kind, GoogleInteractionsErrorKind::ReauthRequired);
        assert_eq!(
            res.message,
            "401 Request had invalid authentication credentials. Run /login to sign in again."
        );

        // 6. 403 ErrorInfo reasons: scope vs SERVICE_DISABLED vs ineligible
        let scope_body = r#"[{"error":{"code":403,"message":"Permission denied.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}]}}]"#;
        assert_eq!(
            classify_google_interactions_error(
                403,
                &HeaderMap::new(),
                scope_body,
                "gemini-4-hydrogen"
            )
            .kind,
            GoogleInteractionsErrorKind::ReauthRequired
        );
        let disabled_body = r#"[{"error":{"code":403,"message":"Permission denied.","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"SERVICE_DISABLED"}]}}]"#;
        assert_eq!(
            classify_google_interactions_error(
                403,
                &HeaderMap::new(),
                disabled_body,
                "gemini-4-hydrogen"
            )
            .kind,
            GoogleInteractionsErrorKind::ServiceDisabled
        );
        let ineligible_body = r#"{"error":{"message":"Permission denied."}}"#;
        assert_eq!(
            classify_google_interactions_error(
                403,
                &HeaderMap::new(),
                ineligible_body,
                "gemini-4-hydrogen"
            )
            .kind,
            GoogleInteractionsErrorKind::PlanIneligible
        );

        // 7. SSE error frame
        let sse_err = "event: error\ndata: {\"error\":{\"message\":\"Function call is missing a thought_signature.\",\"code\":\"invalid_request\"},\"event_type\":\"error\"}\n\n";
        let res = classify_google_interactions_error(
            400,
            &HeaderMap::new(),
            sse_err,
            "gemini-4-hydrogen",
        );
        assert_eq!(
            res.message,
            "400 Function call is missing a thought_signature."
        );
        assert!(!res.is_final);
    }

    #[test]
    fn native_interactions_rewriter_enforces_stateless_and_rewrites_system_and_thinking() {
        let cfg = GoogleAiPlanConfig::default()
            .apply_validated_patch(&json!({
                "enabled": true,
                "system_prompt_mode": "append",
                "system_prompt_text": "Appended policy"
            }))
            .unwrap();
        let input = json!({
            "model": "models/gemini-4-carbon",
            "store": true,
            "stream": false,
            "system_instruction": "User sys",
            "generation_config": {
                "temperature": 0.7,
                "top_p": 0.9,
                "thinking_level": "xhigh"
            },
            "input": [{ "type": "user_input", "content": [{ "type": "text", "text": "hi" }] }]
        });
        let request =
            prepare_native_interactions_request(&serde_json::to_vec(&input).unwrap(), &cfg)
                .unwrap();
        assert_eq!(request.spec.id, "gemini-4-carbon");
        assert!(!request.stream);
        let out: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(out["model"], "gemini-4-carbon");
        assert_eq!(out["store"], false);
        assert_eq!(out["stream"], true);
        assert_eq!(out["system_instruction"], "User sys\n\nAppended policy");
        assert_eq!(out["generation_config"]["thinking_level"], "high");
        assert!(out["generation_config"].get("temperature").is_none());
        assert!(out["generation_config"].get("top_p").is_none());
    }

    #[test]
    fn builder_preserves_tools_on_tool_choice_none_and_narrows_forced_tool() {
        let cfg = GoogleAiPlanConfig::default();
        let builder = GoogleInteractionsBuilder::new(cfg);
        let ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "env-1");

        // 1. ToolChoice::None keeps function declarations and emits tool_choice = "none"
        let mut req_none = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-hydrogen",
            true,
        ));
        req_none.tools.push(FlatToolDef::function(
            "read_file",
            Some("Read a file".to_owned()),
            json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        ));
        req_none.tools.push(FlatToolDef::function(
            "search",
            Some("Search".to_owned()),
            json!({ "type": "object", "properties": { "q": { "type": "string" } } }),
        ));
        req_none.tool_choice = ToolChoice::None;
        req_none.items.push(FlatItem::user_text(0, "Just answer"));

        let out_none = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_none)), &ctx)
            .unwrap();
        let val_none = serde_json::to_value(&out_none.payload).unwrap();
        assert_eq!(val_none["tools"].as_array().unwrap().len(), 2);
        assert_eq!(val_none["generation_config"]["tool_choice"], "none");

        // 2. ToolChoice::Tool narrows declarations to the forced tool and sets tool_choice = "any"
        let mut req_forced = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-hydrogen",
            true,
        ));
        req_forced.tools.push(FlatToolDef::function(
            "read_file",
            Some("Read a file".to_owned()),
            json!({ "type": "object", "properties": {} }),
        ));
        req_forced.tools.push(FlatToolDef::function(
            "search",
            Some("Search".to_owned()),
            json!({ "type": "object", "properties": {} }),
        ));
        req_forced.tool_choice = ToolChoice::Tool {
            name: "search".to_owned(),
        };
        req_forced.items.push(FlatItem::user_text(0, "Find docs"));

        let out_forced = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_forced)), &ctx)
            .unwrap();
        let val_forced = serde_json::to_value(&out_forced.payload).unwrap();
        let forced_tools = val_forced["tools"].as_array().unwrap();
        assert_eq!(forced_tools.len(), 1);
        assert_eq!(forced_tools[0]["name"], "search");
        assert_eq!(val_forced["generation_config"]["tool_choice"], "any");
    }

    #[test]
    fn anthropic_wire_google_thought_signature_roundtrip_and_foreign_rejection() {
        // 1. Decode an upstream Interactions response containing a Google thought signature.
        let google_sig = format!("sig_google_roundtrip_{}", std::process::id());
        let mut dec = GoogleInteractionsUpstreamEventDecoder::new("gemini-4-hydrogen")
            .with_account_id("env-rt");
        let mut events = Vec::new();
        dec.decode_chunk(
            None,
            r#"{"event_type":"step.start","index":0,"step":{"type":"thought"}}"#,
            &mut events,
        )
        .unwrap();
        dec.decode_chunk(
            None,
            &format!(
                r#"{{"event_type":"step.delta","index":0,"delta":{{"type":"thought_signature","signature":"{google_sig}"}}}}"#
            ),
            &mut events,
        )
        .unwrap();
        dec.decode_chunk(None, r#"{"event_type":"step.stop","index":0}"#, &mut events)
            .unwrap();
        dec.decode_chunk(
            None,
            r#"{"event_type":"interaction.completed","interaction":{"id":"i1","status":"completed"}}"#,
            &mut events,
        )
        .unwrap();
        dec.finish(&mut events).unwrap();

        let builder = GoogleInteractionsBuilder::new(GoogleAiPlanConfig::default());
        let ctx = SlotContext::new(TargetChannel::GoogleAiPlan, "env-rt");

        // 2. Anthropic client echoes the signature back in a thinking block (tagged VendorProto::Anthropic).
        //    Because the decoder registered it in the Gemini signature owner cache, builder MUST preserve it!
        let mut req_google = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-hydrogen",
            true,
        ));
        req_google.items.push(FlatItem::user_text(0, "Run tool"));
        req_google.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Let me check".to_owned()),
                signature: Some(VendorSignature {
                    proto: VendorProto::Anthropic,
                    raw_signature: google_sig.clone(),
                    origin_account_id: None,
                }),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_google.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "c1".to_owned(),
                name: "ls".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });

        let out_google = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_google)), &ctx)
            .unwrap();
        let steps_google = serde_json::to_value(&out_google.payload).unwrap()["input"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(steps_google.len(), 3);
        assert_eq!(steps_google[1]["type"], "thought");
        assert_eq!(steps_google[1]["signature"], google_sig);

        // 3. Unknown foreign Anthropic signature MUST be dropped and replaced by sentinel before ToolCall!
        let mut req_foreign = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-4-hydrogen",
            true,
        ));
        req_foreign.items.push(FlatItem::user_text(0, "Run tool"));
        req_foreign.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Claude thought".to_owned()),
                signature: Some(VendorSignature {
                    proto: VendorProto::Anthropic,
                    raw_signature: "sig_foreign_claude_unknown_999".to_owned(),
                    origin_account_id: None,
                }),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_foreign.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "c2".to_owned(),
                name: "ls".to_owned(),
                args_json: "{}".to_owned(),
                signature: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });

        let out_foreign = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_foreign)), &ctx)
            .unwrap();
        let steps_foreign = serde_json::to_value(&out_foreign.payload).unwrap()["input"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(steps_foreign[1]["type"], "thought");
        assert_eq!(
            steps_foreign[1]["signature"],
            SKIP_THOUGHT_SIGNATURE_VALIDATOR
        );

        // Mock (`bW9j...`) and forged (`context_engineering_is_the_way_to_go`) Gemini signatures
        // must never be replayed verbatim (aligned with #3787); tool call falls back to sentinel.
        let mut req_mock = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Gemini,
            "gemini-4-hydrogen",
            true,
        ));
        req_mock.items.push(FlatItem::user_text(0, "Run tool"));
        req_mock.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Fake thought".to_owned()),
                signature: Some(VendorSignature {
                    proto: VendorProto::Gemini,
                    raw_signature: "bW9jazpmb29iYXI=".to_owned(),
                    origin_account_id: None,
                }),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        req_mock.items.push(FlatItem {
            turn_index: 1,
            role: FlatRole::Assistant,
            block: FlatBlock::ToolCall {
                call_id: "c3".to_owned(),
                name: "ls".to_owned(),
                args_json: "{}".to_owned(),
                signature: Some(VendorSignature {
                    proto: VendorProto::Gemini,
                    raw_signature: "context_engineering_is_the_way_to_go".to_owned(),
                    origin_account_id: None,
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        let out_mock = builder
            .fill(&AttemptDraft::from_shared(Arc::new(req_mock)), &ctx)
            .unwrap();
        let steps_mock = serde_json::to_value(&out_mock.payload).unwrap()["input"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(steps_mock[1]["type"], "thought");
        assert_eq!(steps_mock[1]["signature"], SKIP_THOUGHT_SIGNATURE_VALIDATOR);
    }
}
