//! Inbound health & connectivity probe detection, adaptive default cache synthesis,
//! and pre-dispatch hard-blocking of disallowed probes.
//!
//! - Orthogonal config (`cache_default.enabled`, `realtime_probe`, per-platform `enabled`,
//!   and `block.*`).
//! - Cache-synthesis factory default ships OFF (`cache_default.enabled == false`, all platforms
//!   `enabled == false`), preserving 1:1 parity with `src/lib/admin/health-probe.mjs`.
//! - Probe hard-blocking (`block.enabled`) ships OFF by default. When on, it rejects trivial arithmetic
//!   probes (e.g. `1+1=`) and tiny `max_tokens` single-turn probes (`max_tokens <= 8`) with HTTP
//!   403 before slot acquisition, while exempting verified official Claude Code warmup pings,
//!   the Claude Desktop connection test,
//!   multi-turn/tool/multimodal requests, and long-system-prompt classifiers.
//! - Matches short probe words (including `pong`, `ok`, `check`, `alive`, `ready`, `status`,
//!   `health`, `你好`, `测试`, `在吗`) and bounded EN/ZH instructional probes (`Reply with pong`,
//!   `Reply with exactly one word, pong.`, `请回复 pong`) while rejecting real conversations
//!   containing system prompts, tools, multi-turn history, multimodal parts, excessive tokens, or
//!   verified official Claude Code traffic.
//! - Synthesizes valid protocol responses across Anthropic Messages, OpenAI Chat/Completions,
//!   OpenAI Responses (HTTP JSON, SSE, WebSocket bare JSON), and Google Gemini (JSON, SSE, JSON array).

use crate::inbound::{is_claude_desktop_connection_probe, verify_direct_claude_code_headers};
use crate::wire::anthropic::{
    AnthropicResponseRenderer, AnthropicStreamEncoder, detect_warmup_intercept,
    generate_warmup_message_id,
};
use crate::wire::gemini::{GeminiResponseRenderer, GeminiStreamEncoder};
use crate::wire::openai_chat::{OpenAiChatResponseRenderer, OpenAiChatStreamEncoder};
use crate::wire::openai_responses::{
    OpenAiResponsesResponseRenderer, OpenAiResponsesStreamEncoder,
};
use crate::wire::{
    ClientResponseRenderer, ClientStreamEncoder, RenderedClientResponse, ResponseIds, WireError,
};
use bytes::{Bytes, BytesMut};
use gateway_ir::{
    CollectedFlatResponse, FlatBlock, FlatRole, FlatStopReason, FlatStreamEvent, FlatUsage,
};
use http::{HeaderMap, HeaderValue, StatusCode};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const HEALTH_REAL_HEADER: &str = "x-kin-health-real";
pub const HEALTH_VIA_CACHE: &str = "health-cache";
pub const PROBE_BLOCK_VIA: &str = "probe-block";
pub const DEFAULT_PROBE_BLOCK_MESSAGE: &str = "Probe requests are not allowed on this endpoint.";
pub const DEFAULT_TINY_MAX_TOKENS_THRESHOLD: u64 = 8;
pub const DEFAULT_TINY_MAX_PROMPT_CHARS: usize = 64;
pub const DEFAULT_PROBE_BLOCK_STATUS: u16 = 403;

const CC_BANNER: &str = "You are Claude Code, Anthropic's official CLI for Claude.";

pub const DEFAULT_PROBE_PROMPTS: &[&str] = &[
    "hi", "hello", "hellow", "ping", "pong", "test", "ok", "check", "alive", "ready", "status",
    "health", "健康", "你好", "测试", "在吗",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HealthProbeProtocol {
    AnthropicMessages,
    OpenAiChat,
    OpenAiCompletions,
    OpenAiResponses,
    GoogleGemini,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelFallbackConfig {
    pub anthropic: String,
    pub openai: String,
    pub google: String,
}

impl Default for ModelFallbackConfig {
    fn default() -> Self {
        Self {
            anthropic: "claude-haiku-4-5-20251001".to_owned(),
            openai: "gpt-5.4".to_owned(),
            google: "gemini-2.5-flash".to_owned(),
        }
    }
}

impl ModelFallbackConfig {
    pub fn for_platform(&self, platform: &str) -> &str {
        match platform {
            "openai" => &self.openai,
            "google" => &self.google,
            _ => &self.anthropic,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheDefaultConfig {
    pub enabled: bool,
    pub text: String,
    pub pong_text: String,
    pub prefer_live_snapshot: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_fallback: ModelFallbackConfig,
}

impl Default for CacheDefaultConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            text: "ok".to_owned(),
            pong_text: "pong".to_owned(),
            prefer_live_snapshot: true,
            input_tokens: 8,
            output_tokens: 2,
            model_fallback: ModelFallbackConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthMatchConfig {
    pub max_tokens: u64,
    pub max_prompt_chars: usize,
    pub prompts: Vec<String>,
    pub instructional_probes: bool,
    pub require_no_system: bool,
    pub require_no_tools: bool,
    pub require_single_user: bool,
    pub skip_official: bool,
    pub ua_regex: String,
    pub allow_missing_max_tokens: bool,
    pub sub2api_account_test: bool,
}

impl Default for HealthMatchConfig {
    fn default() -> Self {
        Self {
            max_tokens: 1024,
            max_prompt_chars: 80,
            prompts: DEFAULT_PROBE_PROMPTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            instructional_probes: true,
            require_no_system: true,
            require_no_tools: true,
            require_single_user: true,
            skip_official: true,
            ua_regex: String::new(),
            allow_missing_max_tokens: true,
            sub2api_account_test: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbeBlockReason {
    ArithmeticProbe,
    TinyMaxTokensProbe,
    StandardProbe,
}

impl ProbeBlockReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ArithmeticProbe => "probe_arithmetic",
            Self::TinyMaxTokensProbe => "probe_tiny_max_tokens",
            Self::StandardProbe => "probe_standard",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeBlockConfig {
    pub enabled: bool,
    pub block_arithmetic: bool,
    pub block_tiny_max_tokens: bool,
    pub tiny_max_tokens_threshold: u64,
    pub tiny_max_prompt_chars: usize,
    pub block_standard_probes: bool,
    pub skip_official: bool,
    pub status_code: u16,
    pub message: String,
}

impl Default for ProbeBlockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            block_arithmetic: true,
            block_tiny_max_tokens: true,
            tiny_max_tokens_threshold: DEFAULT_TINY_MAX_TOKENS_THRESHOLD,
            tiny_max_prompt_chars: DEFAULT_TINY_MAX_PROMPT_CHARS,
            block_standard_probes: false,
            skip_official: false,
            status_code: DEFAULT_PROBE_BLOCK_STATUS,
            message: DEFAULT_PROBE_BLOCK_MESSAGE.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeBlockDecision {
    pub reason: ProbeBlockReason,
    pub status_code: u16,
    pub message: String,
    pub max_tokens: u64,
    pub text_preview: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthProbeConfig {
    pub enabled: bool,
    pub realtime_probe: bool,
    pub intercept_unofficial: bool,
    pub cache_models: Vec<String>,
    pub cache_model: String,
    pub anthropic_enabled: bool,
    pub openai_enabled: bool,
    pub google_enabled: bool,
    pub cache_default: CacheDefaultConfig,
    pub match_cfg: HealthMatchConfig,
    pub block: ProbeBlockConfig,
}

impl Default for HealthProbeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            realtime_probe: true,
            intercept_unofficial: true,
            cache_models: Vec::new(),
            cache_model: String::new(),
            anthropic_enabled: false,
            openai_enabled: false,
            google_enabled: false,
            cache_default: CacheDefaultConfig::default(),
            match_cfg: HealthMatchConfig::default(),
            block: ProbeBlockConfig::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProbePromptKind {
    Short,
    PongInstruction,
    Instruction,
    Phrase,
    Sub2apiAccountTest,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbePromptAnalysis {
    pub matched: bool,
    pub kind: Option<ProbePromptKind>,
    pub want_pong: bool,
    pub explicit_pong_instruction: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthProbeDecision {
    pub platform: &'static str,
    pub model: String,
    pub reply_text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

fn json_bool(val: Option<&Value>, fallback: bool) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|x| x != 0),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
        _ => fallback,
    }
}

fn json_u64_clamped(val: Option<&Value>, min: u64, max: u64, fallback: u64) -> u64 {
    let raw = match val {
        Some(Value::Number(n)) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        }),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    match raw {
        Some(n) => n.clamp(min, max),
        None => fallback,
    }
}

fn clean_str(val: Option<&Value>, max_len: usize, fallback: &str) -> String {
    let s = val
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(max_len)
        .collect::<String>();
    if s.is_empty() { fallback.to_owned() } else { s }
}

impl HealthProbeConfig {
    pub fn from_routing_json(routing: &Value) -> Self {
        let Some(src) = routing.get("health_probe").and_then(Value::as_object) else {
            return Self::default();
        };

        let explicit_blocks = src.get("anthropic").is_some_and(Value::is_object)
            || src.get("openai").is_some_and(Value::is_object)
            || src.get("google").is_some_and(Value::is_object)
            || src.get("cache_default").is_some_and(Value::is_object)
            || src.contains_key("realtime_probe");

        let legacy_enabled = json_bool(src.get("enabled"), false);
        let openai_legacy_model = src
            .get("real")
            .and_then(|r| r.get("openai_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let gemini_src = src.get("gemini").and_then(Value::as_object);

        let anthropic_enabled = match src.get("anthropic").and_then(Value::as_object) {
            Some(a) => json_bool(a.get("enabled"), false),
            None => !explicit_blocks && legacy_enabled,
        };
        let openai_enabled = match src.get("openai").and_then(Value::as_object) {
            Some(o) => json_bool(o.get("enabled"), false),
            None => !explicit_blocks && legacy_enabled && !openai_legacy_model.is_empty(),
        };
        let google_enabled = match src.get("google").and_then(Value::as_object) {
            Some(g) => json_bool(g.get("enabled"), false),
            None => {
                !explicit_blocks
                    && legacy_enabled
                    && gemini_src.is_none_or(|g| json_bool(g.get("enabled"), true))
            }
        };

        let mut cache_default = CacheDefaultConfig::default();
        if let Some(cd) = src.get("cache_default").and_then(Value::as_object) {
            cache_default.enabled = json_bool(cd.get("enabled"), false);
            cache_default.text = clean_str(cd.get("text"), 200, "ok");
            cache_default.pong_text = clean_str(cd.get("pong_text"), 200, "pong");
            cache_default.prefer_live_snapshot = json_bool(cd.get("prefer_live_snapshot"), true);
            if let Some(usage) = cd.get("usage").and_then(Value::as_object) {
                cache_default.input_tokens =
                    json_u64_clamped(usage.get("input_tokens"), 0, 100_000, 8);
                cache_default.output_tokens =
                    json_u64_clamped(usage.get("output_tokens"), 0, 100_000, 2);
            }
            if let Some(fb) = cd.get("model_fallback").and_then(Value::as_object) {
                cache_default.model_fallback.anthropic =
                    clean_str(fb.get("anthropic"), 120, "claude-haiku-4-5-20251001");
                cache_default.model_fallback.openai = clean_str(fb.get("openai"), 120, "gpt-5.4");
                cache_default.model_fallback.google =
                    clean_str(fb.get("google"), 120, "gemini-2.5-flash");
            }
        }

        let mut match_cfg = HealthMatchConfig::default();
        if let Some(m) = src.get("match").and_then(Value::as_object) {
            match_cfg.max_tokens = json_u64_clamped(m.get("max_tokens"), 1, 4096, 1024);
            match_cfg.max_prompt_chars =
                json_u64_clamped(m.get("max_prompt_chars"), 1, 512, 80) as usize;
            if let Some(Value::Array(arr)) = m.get("prompts") {
                let mut seen = std::collections::HashSet::new();
                let mut out = Vec::new();
                for item in arr {
                    if let Some(raw) = item.as_str() {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let lower = trimmed.to_ascii_lowercase();
                        if seen.insert(lower) {
                            out.push(trimmed.to_owned());
                        }
                    }
                }
                if !out.is_empty() {
                    match_cfg.prompts = out;
                }
            }
            match_cfg.instructional_probes = json_bool(m.get("instructional_probes"), true);
            match_cfg.require_no_system = json_bool(m.get("require_no_system"), true);
            match_cfg.require_no_tools = json_bool(m.get("require_no_tools"), true);
            match_cfg.require_single_user = json_bool(m.get("require_single_user"), true);
            match_cfg.skip_official = json_bool(m.get("skip_official"), true);
            match_cfg.allow_missing_max_tokens = json_bool(m.get("allow_missing_max_tokens"), true);
            match_cfg.sub2api_account_test = json_bool(m.get("sub2api_account_test"), true);
            match_cfg.ua_regex = clean_str(m.get("ua_regex"), 200, "");
        }

        let mut block = ProbeBlockConfig::default();
        if let Some(b) = src.get("block").and_then(Value::as_object) {
            block.enabled = json_bool(b.get("enabled"), false);
            block.block_arithmetic = json_bool(b.get("block_arithmetic"), true);
            block.block_tiny_max_tokens = json_bool(b.get("block_tiny_max_tokens"), true);
            block.tiny_max_tokens_threshold = json_u64_clamped(
                b.get("tiny_max_tokens_threshold"),
                1,
                64,
                DEFAULT_TINY_MAX_TOKENS_THRESHOLD,
            );
            block.tiny_max_prompt_chars = json_u64_clamped(
                b.get("tiny_max_prompt_chars"),
                1,
                512,
                DEFAULT_TINY_MAX_PROMPT_CHARS as u64,
            ) as usize;
            block.block_standard_probes = json_bool(b.get("block_standard_probes"), false);
            block.skip_official = json_bool(b.get("skip_official"), false);
            block.status_code = json_u64_clamped(
                b.get("status_code"),
                400,
                499,
                u64::from(DEFAULT_PROBE_BLOCK_STATUS),
            ) as u16;
            block.message = clean_str(b.get("message"), 300, DEFAULT_PROBE_BLOCK_MESSAGE);
        }

        let cache_models = src
            .get("cache_models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let realtime_probe = json_bool(src.get("realtime_probe"), true);
        let intercept_unofficial = json_bool(src.get("intercept_unofficial"), true);
        let cache_model = clean_str(src.get("cache_model"), 120, "");
        let any_enabled = anthropic_enabled || openai_enabled || google_enabled;

        Self {
            enabled: any_enabled || cache_default.enabled,
            realtime_probe,
            intercept_unofficial,
            cache_models,
            cache_model,
            anthropic_enabled,
            openai_enabled,
            google_enabled,
            cache_default,
            match_cfg,
            block,
        }
    }
}

pub fn is_health_real_bypass(headers: &HeaderMap) -> bool {
    let Some(val) = headers.get(HEALTH_REAL_HEADER) else {
        return false;
    };
    let Ok(s) = val.to_str() else {
        return false;
    };
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn header_ua(headers: &HeaderMap) -> &str {
    headers
        .get(http::header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn bare_model_id(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some(pos) = s.rfind("/models/") {
        return s[pos + "/models/".len()..].trim().to_owned();
    }
    if let Some(rest) = s.strip_prefix("models/") {
        return rest.trim().to_owned();
    }
    s.to_owned()
}

pub fn is_gemini_series_id(raw: &str) -> bool {
    let bare = bare_model_id(raw);
    if bare.is_empty() || bare.ends_with('-') || bare.ends_with('.') {
        return false;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^gemini-[a-z0-9][a-z0-9._-]{0,95}$").expect("valid GEMINI_MODEL_RE")
    })
    .is_match(&bare)
}

pub fn health_platform_of(
    body: &Value,
    model_hint: Option<&str>,
    protocol: HealthProbeProtocol,
) -> &'static str {
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| model_hint.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");

    if !raw_model.is_empty() {
        if is_gemini_series_id(raw_model) {
            return "google";
        }
        let lower = bare_model_id(raw_model).to_ascii_lowercase();
        let bare = lower.strip_suffix("[1m]").unwrap_or(&lower);
        if bare.starts_with("gpt-")
            || bare.starts_with("chatgpt-")
            || bare.starts_with("codex")
            || bare.starts_with("o1")
            || bare.starts_with("o3")
            || bare.starts_with("o4")
            || bare.starts_with("ag-gpt-")
            || bare.starts_with("text-davinci")
        {
            return "openai";
        }
        return "anthropic";
    }

    match protocol {
        HealthProbeProtocol::GoogleGemini => "google",
        HealthProbeProtocol::OpenAiChat
        | HealthProbeProtocol::OpenAiCompletions
        | HealthProbeProtocol::OpenAiResponses => "openai",
        HealthProbeProtocol::AnthropicMessages => "anthropic",
    }
}

fn block_text(val: &Value, out: &mut String) {
    match val {
        Value::String(s) => out.push_str(s),
        Value::Object(map) => {
            if let Some(Value::String(t)) = map.get("text") {
                out.push_str(t);
            } else if let Some(c) = map.get("content") {
                match c {
                    Value::String(s) => out.push_str(s),
                    Value::Array(arr) => {
                        for item in arr {
                            block_text(item, out);
                        }
                    }
                    _ => {}
                }
            } else if let Some(Value::Array(parts)) = map.get("parts") {
                for item in parts {
                    block_text(item, out);
                }
            }
        }
        _ => {}
    }
}

fn system_text(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    let mut buf = String::new();
    match v {
        Value::String(s) => buf.push_str(s),
        Value::Array(arr) => {
            for item in arr {
                block_text(item, &mut buf);
            }
        }
        other => block_text(other, &mut buf),
    }
    buf.trim().to_owned()
}

fn is_non_text_part_type(t: &str) -> bool {
    matches!(
        t.trim().to_ascii_lowercase().as_str(),
        "image"
            | "image_url"
            | "input_image"
            | "input_audio"
            | "audio"
            | "video"
            | "file"
            | "input_file"
            | "document"
            | "tool_use"
            | "tool_result"
            | "server_tool_use"
            | "web_search_tool_result"
            | "function_call"
            | "function_call_output"
    )
}

fn has_non_text_message_part(content: Option<&Value>) -> bool {
    let Some(Value::Array(arr)) = content else {
        return false;
    };
    arr.iter().any(|part| {
        let Some(obj) = part.as_object() else {
            return false;
        };
        let t = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !t.is_empty() && is_non_text_part_type(&t) {
            return true;
        }
        if obj.get("image_url").is_some_and(|v| !v.is_null())
            || obj.get("input_image").is_some_and(|v| !v.is_null())
            || obj.get("file").is_some_and(|v| !v.is_null())
            || (obj.get("source").is_some_and(|v| !v.is_null()) && t != "text")
        {
            return t != "text" && t != "input_text";
        }
        false
    })
}

fn has_non_text_gemini_part(parts: Option<&Value>) -> bool {
    let Some(Value::Array(arr)) = parts else {
        return false;
    };
    arr.iter().any(|part| {
        let Some(obj) = part.as_object() else {
            return false;
        };
        obj.get("inlineData").is_some_and(|v| !v.is_null())
            || obj.get("inline_data").is_some_and(|v| !v.is_null())
            || obj.get("fileData").is_some_and(|v| !v.is_null())
            || obj.get("file_data").is_some_and(|v| !v.is_null())
            || obj.get("functionCall").is_some_and(|v| !v.is_null())
            || obj.get("function_call").is_some_and(|v| !v.is_null())
            || obj.get("functionResponse").is_some_and(|v| !v.is_null())
            || obj.get("function_response").is_some_and(|v| !v.is_null())
    })
}

struct ExtractedProbeText {
    text: String,
    messages: usize,
    users: usize,
}

fn extract_probe_user_text(body: &Value) -> ExtractedProbeText {
    let Some(obj) = body.as_object() else {
        return ExtractedProbeText {
            text: String::new(),
            messages: 0,
            users: 0,
        };
    };

    if let Some(Value::String(prompt)) = obj.get("prompt") {
        if !obj.get("messages").is_some_and(Value::is_array)
            && obj.get("input").is_none_or(Value::is_null)
            && !obj.get("contents").is_some_and(Value::is_array)
        {
            return ExtractedProbeText {
                text: prompt.trim().to_owned(),
                messages: 1,
                users: 1,
            };
        }
    }

    if let Some(Value::Array(contents)) = obj.get("contents") {
        if !obj.get("messages").is_some_and(Value::is_array)
            && obj.get("input").is_none_or(Value::is_null)
        {
            if contents
                .iter()
                .any(|m| has_non_text_gemini_part(m.get("parts")))
            {
                return ExtractedProbeText {
                    text: String::new(),
                    messages: contents.len(),
                    users: 0,
                };
            }
            let mut text = String::new();
            let mut users = 0usize;
            for m in contents {
                let is_user = m
                    .get("role")
                    .and_then(Value::as_str)
                    .is_none_or(|r| r.eq_ignore_ascii_case("user"));
                if is_user {
                    users += 1;
                    block_text(m, &mut text);
                }
            }
            return ExtractedProbeText {
                text: text.trim().to_owned(),
                messages: contents.len(),
                users,
            };
        }
    }

    if let Some(input) = obj.get("input").filter(|v| !v.is_null()) {
        if !obj.get("messages").is_some_and(Value::is_array) {
            if let Value::String(s) = input {
                return ExtractedProbeText {
                    text: s.trim().to_owned(),
                    messages: 1,
                    users: 1,
                };
            }
            if let Value::Array(arr) = input {
                if arr.iter().any(|m| {
                    has_non_text_message_part(m.get("content"))
                        || m.get("type")
                            .and_then(Value::as_str)
                            .is_some_and(is_non_text_part_type)
                }) {
                    return ExtractedProbeText {
                        text: String::new(),
                        messages: arr.len(),
                        users: 0,
                    };
                }
                let mut text = String::new();
                let mut users = 0usize;
                for m in arr {
                    let is_user = m
                        .get("role")
                        .and_then(Value::as_str)
                        .is_none_or(|r| r == "user" || r == "input");
                    if is_user {
                        users += 1;
                        block_text(m, &mut text);
                    }
                }
                return ExtractedProbeText {
                    text: text.trim().to_owned(),
                    messages: arr.len(),
                    users,
                };
            }
        }
    }

    let messages = obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if messages
        .iter()
        .any(|m| has_non_text_message_part(m.get("content")))
    {
        return ExtractedProbeText {
            text: String::new(),
            messages: messages.len(),
            users: 0,
        };
    }
    let mut text = String::new();
    let mut users = 0usize;
    for m in messages {
        if m.get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("user"))
        {
            users += 1;
            let mut single = String::new();
            block_text(m, &mut single);
            text.push_str(single.trim());
        }
    }
    ExtractedProbeText {
        text: text.trim().to_owned(),
        messages: messages.len(),
        users,
    }
}

fn inbound_max_tokens(body: &Value) -> u64 {
    let raw = body
        .get("max_tokens")
        .or_else(|| body.get("max_completion_tokens"))
        .or_else(|| body.get("max_output_tokens"))
        .or_else(|| {
            body.get("generationConfig")
                .and_then(|g| g.get("maxOutputTokens"))
        })
        .or_else(|| {
            body.get("generation_config")
                .and_then(|g| g.get("max_output_tokens"))
        });
    json_u64_clamped(raw, 0, u64::MAX, 0)
}

/// Detects trivial arithmetic connectivity probes such as `1+1=`, `1 + 1 = ?`, `1+1+1=`, `2*3`,
/// `what is 1+1?`, `calculate 1+1`, `1+1等于几`, `请回答1+1=`.
pub fn is_arithmetic_probe(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 80 {
        return false;
    }
    let normalized = trimmed
        .to_ascii_lowercase()
        .replace(['＋', '﹢'], "+")
        .replace(['－', '﹣', '−'], "-")
        .replace(['×', '＊'], "*")
        .replace(['÷', '／'], "/")
        .replace(['＝'], "=")
        .replace(['？'], "?");
    let collapsed = normalized.split_whitespace().collect::<Vec<_>>().join(" ");

    static PURE_EXPR_RE: OnceLock<Regex> = OnceLock::new();
    static EN_ARITH_RE: OnceLock<Regex> = OnceLock::new();
    static ZH_ARITH_RE: OnceLock<Regex> = OnceLock::new();

    let pure_re = PURE_EXPR_RE.get_or_init(|| {
        Regex::new(r"^\d{1,3}(?:\s*[+\-*/]\s*\d{1,3}){1,3}\s*=?\s*\??$")
            .expect("valid pure arith regex")
    });
    if pure_re.is_match(&collapsed) {
        // Avoid false positives on unspaced dates (`12-25`, `25/12/26`), ranges (`100-200`),
        // fractions (`1/2`), scores (`1-1`), and hyphenated IDs/IPs (`192-168-1-1`):
        // expressions containing only `-` or `/` must carry `=` or explicit spaces around the operator.
        let has_plus_or_mul = collapsed.contains('+') || collapsed.contains('*');
        let has_equals = collapsed.contains('=');
        let has_spaced_sub_or_div = collapsed.contains(" - ") || collapsed.contains(" / ");
        if has_plus_or_mul || has_equals || has_spaced_sub_or_div {
            return true;
        }
    }

    let en_re = EN_ARITH_RE.get_or_init(|| {
        Regex::new(
            r#"^(?:please\s+)?(?:just\s+|only\s+)?(?:what\s+is|what's|calculate|compute|solve|eval(?:uate)?|answer|reply(?:\s+with)?|respond(?:\s+with)?|output)\s+\d{1,3}(?:\s*[+\-*/]\s*\d{1,3}){1,3}\s*=?\s*\??\.?$"#,
        )
        .expect("valid EN arith probe regex")
    });
    if en_re.is_match(&collapsed) {
        return true;
    }

    let zh_re = ZH_ARITH_RE.get_or_init(|| {
        Regex::new(
            r"^(?:请)?(?:直接|仅|只)?(?:回答|回复|计算|算一下|输出)?\s*\d{1,3}(?:\s*[+\-*/]\s*\d{1,3}){1,3}\s*(?:等于(?:几|多少)|是多少|=+\s*\??)\s*\??[。！!]*$",
        )
        .expect("valid ZH arith probe regex")
    });
    zh_re.is_match(&collapsed)
}

fn preview_probe_text(text: &str) -> String {
    text.trim().chars().take(64).collect()
}

struct ExtractedBlockTurn {
    user_text: String,
    non_system_messages: usize,
    users: usize,
    inline_system_text: String,
}

/// Extracts single-turn user text for probe-blocking while separating inline `system`/`developer`
/// messages (used by OpenAI Chat and OpenAI Responses) so prepending a system message cannot bypass
/// single-turn probe detection.
fn extract_probe_block_turn(body: &Value) -> ExtractedBlockTurn {
    let Some(obj) = body.as_object() else {
        return ExtractedBlockTurn {
            user_text: String::new(),
            non_system_messages: 0,
            users: 0,
            inline_system_text: String::new(),
        };
    };

    if let Some(Value::Array(arr)) = obj.get("input") {
        if !obj.get("messages").is_some_and(Value::is_array) {
            if arr.iter().any(|m| {
                has_non_text_message_part(m.get("content"))
                    || m.get("type")
                        .and_then(Value::as_str)
                        .is_some_and(is_non_text_part_type)
            }) {
                return ExtractedBlockTurn {
                    user_text: String::new(),
                    non_system_messages: arr.len(),
                    users: 0,
                    inline_system_text: String::new(),
                };
            }
            let mut user_text = String::new();
            let mut inline_system_text = String::new();
            let mut non_system_messages = 0usize;
            let mut users = 0usize;
            for m in arr {
                let role = m
                    .get("role")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("user");
                if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
                    block_text(m, &mut inline_system_text);
                } else {
                    non_system_messages += 1;
                    if role.eq_ignore_ascii_case("user") || role.eq_ignore_ascii_case("input") {
                        users += 1;
                        block_text(m, &mut user_text);
                    }
                }
            }
            return ExtractedBlockTurn {
                user_text: user_text.trim().to_owned(),
                non_system_messages,
                users,
                inline_system_text: inline_system_text.trim().to_owned(),
            };
        }
    }

    if let Some(Value::Array(messages)) = obj.get("messages") {
        if messages
            .iter()
            .any(|m| has_non_text_message_part(m.get("content")))
        {
            return ExtractedBlockTurn {
                user_text: String::new(),
                non_system_messages: messages.len(),
                users: 0,
                inline_system_text: String::new(),
            };
        }
        let mut user_text = String::new();
        let mut inline_system_text = String::new();
        let mut non_system_messages = 0usize;
        let mut users = 0usize;
        for m in messages {
            let role = m
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if role.eq_ignore_ascii_case("system") || role.eq_ignore_ascii_case("developer") {
                block_text(m, &mut inline_system_text);
            } else {
                non_system_messages += 1;
                if role.eq_ignore_ascii_case("user") {
                    users += 1;
                    block_text(m, &mut user_text);
                }
            }
        }
        return ExtractedBlockTurn {
            user_text: user_text.trim().to_owned(),
            non_system_messages,
            users,
            inline_system_text: inline_system_text.trim().to_owned(),
        };
    }

    let fallback = extract_probe_user_text(body);
    ExtractedBlockTurn {
        user_text: fallback.text,
        non_system_messages: fallback.messages,
        users: fallback.users,
        inline_system_text: String::new(),
    }
}

fn is_simple_or_short_system(combined_system: &str) -> bool {
    let trimmed = combined_system.trim();
    if trimmed.is_empty() {
        return true;
    }
    let char_len = trimmed.chars().count();
    if char_len <= 256 {
        return true;
    }
    trimmed.starts_with(CC_BANNER) && char_len <= 512
}

/// Evaluates whether an inbound request is a disallowed probe using a pre-parsed
/// `HealthProbeConfig` (avoiding redundant JSON parsing on the hot ingress path).
///
/// NOTE: Unlike `decide_health_probe_intercept`, this intentionally does NOT honor untrusted
/// `x-kin-health-real` headers from external callers; internal diagnostics/probes are exempted by
/// the caller via `panel_diagnostics` authentication.
pub fn decide_probe_block_with_cfg(
    headers: &HeaderMap,
    body: &Value,
    cfg: &HealthProbeConfig,
    protocol: HealthProbeProtocol,
    official_traffic: Option<bool>,
) -> Option<ProbeBlockDecision> {
    if !cfg.block.enabled {
        return None;
    }

    // The Claude Desktop connection test is answered locally with 200 later on.
    if protocol == HealthProbeProtocol::AnthropicMessages
        && is_claude_desktop_connection_probe(headers, body)
    {
        return None;
    }

    let body = unwrap_probe_envelope(body, protocol);
    if official_traffic == Some(true) {
        if cfg.block.skip_official {
            return None;
        }
        if protocol == HealthProbeProtocol::AnthropicMessages
            && detect_warmup_intercept(body, true).is_some()
        {
            return None;
        }
    }

    if body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|arr| !arr.is_empty())
    {
        return None;
    }

    let extracted = extract_probe_block_turn(body);
    if extracted.non_system_messages != 1
        || extracted.users != 1
        || extracted.user_text.trim().is_empty()
    {
        return None;
    }

    let max_tokens = inbound_max_tokens(body);
    let mut combined_system = String::new();
    for part in [
        system_text(body.get("system")),
        system_text(body.get("systemInstruction")),
        system_text(body.get("system_instruction")),
        system_text(body.get("instructions")),
        extracted.inline_system_text,
    ] {
        if !part.is_empty() {
            if !combined_system.is_empty() {
                combined_system.push('\n');
            }
            combined_system.push_str(&part);
        }
    }
    let simple_or_short_system = is_simple_or_short_system(&combined_system);

    let make_decision = |reason: ProbeBlockReason| ProbeBlockDecision {
        reason,
        status_code: cfg.block.status_code,
        message: cfg.block.message.clone(),
        max_tokens,
        text_preview: preview_probe_text(&extracted.user_text),
    };

    if cfg.block.block_arithmetic
        && is_arithmetic_probe(&extracted.user_text)
        && (simple_or_short_system || (max_tokens > 0 && max_tokens <= 32))
    {
        return Some(make_decision(ProbeBlockReason::ArithmeticProbe));
    }

    if cfg.block.block_tiny_max_tokens
        && official_traffic != Some(true)
        && simple_or_short_system
        && max_tokens > 0
        && max_tokens <= cfg.block.tiny_max_tokens_threshold
        && extracted.user_text.chars().count() <= cfg.block.tiny_max_prompt_chars
    {
        return Some(make_decision(ProbeBlockReason::TinyMaxTokensProbe));
    }

    if cfg.block.block_standard_probes
        && is_health_shape_inner(headers, body, cfg, protocol, official_traffic, false)
    {
        return Some(make_decision(ProbeBlockReason::StandardProbe));
    }

    None
}

/// Evaluates whether an inbound request is a disallowed probe (e.g. `1+1=` arithmetic probes,
/// tiny `max_tokens` single-turn probes, or optionally standard health probes) and should be
/// hard-rejected with HTTP 403 before acquiring any upstream account or lease.
pub fn decide_probe_block(
    headers: &HeaderMap,
    body: &Value,
    routing: &Value,
    protocol: HealthProbeProtocol,
    official_traffic: Option<bool>,
) -> Option<ProbeBlockDecision> {
    let cfg = HealthProbeConfig::from_routing_json(routing);
    decide_probe_block_with_cfg(headers, body, &cfg, protocol, official_traffic)
}

fn normalize_probe_text(text: &str) -> String {
    let collapsed = text
        .trim()
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    collapsed
        .trim_end_matches(['.', '!', '?', '。', '！', '？'])
        .trim()
        .to_owned()
}

pub fn analyze_probe_prompt(text: &str, match_cfg: &HealthMatchConfig) -> ProbePromptAnalysis {
    let raw_trimmed = text.trim();
    if raw_trimmed.is_empty() || raw_trimmed.encode_utf16().count() > match_cfg.max_prompt_chars {
        return ProbePromptAnalysis {
            matched: false,
            kind: None,
            want_pong: false,
            explicit_pong_instruction: false,
        };
    }
    let needle = normalize_probe_text(raw_trimmed);
    if needle.is_empty() {
        return ProbePromptAnalysis {
            matched: false,
            kind: None,
            want_pong: false,
            explicit_pong_instruction: false,
        };
    }

    if match_cfg
        .prompts
        .iter()
        .any(|p| normalize_probe_text(p) == needle)
    {
        return ProbePromptAnalysis {
            matched: true,
            kind: Some(ProbePromptKind::Short),
            want_pong: needle == "ping",
            explicit_pong_instruction: false,
        };
    }

    if match_cfg.instructional_probes {
        static EN_RE: OnceLock<Regex> = OnceLock::new();
        static ZH_RE: OnceLock<Regex> = OnceLock::new();
        static PHRASE_RE: OnceLock<Regex> = OnceLock::new();

        let en_re = EN_RE.get_or_init(|| {
            Regex::new(
                r#"^(?:please\s+)?(?:just\s+|only\s+)?(?:reply|respond|answer|say|output|return|echo)(?:\s+with)?(?:\s+(?:just|only|exactly))?(?:\s+(?:one\s+word|a\s+single\s+word|the\s+(?:single\s+)?word))?\s*[:,]?\s*["'“”‘’`\[\(]?(pong|ping|ok|okay|hi|hello|yes|alive|ready|1)["'“”‘’\]\)]*$"#,
            )
            .expect("valid EN instructional probe regex")
        });
        if let Some(caps) = en_re.captures(&needle) {
            let ack = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            return ProbePromptAnalysis {
                matched: true,
                kind: Some(if ack == "pong" {
                    ProbePromptKind::PongInstruction
                } else {
                    ProbePromptKind::Instruction
                }),
                want_pong: ack == "pong" || ack == "ping",
                explicit_pong_instruction: ack == "pong",
            };
        }

        let zh_re = ZH_RE.get_or_init(|| {
            Regex::new(
                r#"^(?:请)?(?:仅|只)?(?:回复|回答|输出|返回)\s*[:,：]?\s*["'“”‘’`「『【]?(pong|ping|ok|okay|hi|hello|正常|收到|在|是|1)["'“”‘’」』】]*$"#,
            )
            .expect("valid ZH instructional probe regex")
        });
        if let Some(caps) = zh_re.captures(&needle) {
            let ack = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            return ProbePromptAnalysis {
                matched: true,
                kind: Some(if ack == "pong" {
                    ProbePromptKind::PongInstruction
                } else {
                    ProbePromptKind::Instruction
                }),
                want_pong: ack == "pong" || ack == "ping",
                explicit_pong_instruction: ack == "pong",
            };
        }

        let phrase_re = PHRASE_RE.get_or_init(|| {
            Regex::new(
                r"^(?:health\s*check|connectivity\s*(?:check|test)|connection\s*test|ping\s*test|健康检查|连通性(?:检测|测试)|探活(?:检测|测试))$",
            )
            .expect("valid health phrase regex")
        });
        if phrase_re.is_match(&needle) {
            return ProbePromptAnalysis {
                matched: true,
                kind: Some(ProbePromptKind::Phrase),
                want_pong: false,
                explicit_pong_instruction: false,
            };
        }
    }

    ProbePromptAnalysis {
        matched: false,
        kind: None,
        want_pong: false,
        explicit_pong_instruction: false,
    }
}

fn is_sub2api_account_test(body: &Value) -> bool {
    let Some(obj) = body.as_object() else {
        return false;
    };
    if obj.get("max_tokens").and_then(Value::as_u64) != Some(1024) {
        return false;
    }
    let temp_ok = match obj.get("temperature") {
        Some(Value::Number(n)) => n.as_f64() == Some(1.0),
        _ => false,
    };
    if !temp_ok {
        return false;
    }
    if obj
        .get("tools")
        .is_some_and(|t| t.as_array().is_none_or(|arr| !arr.is_empty()))
    {
        return false;
    }
    if system_text(obj.get("system")) != CC_BANNER {
        return false;
    }
    let Some(Value::Array(msgs)) = obj.get("messages") else {
        return false;
    };
    if msgs.len() != 1
        || !msgs[0]
            .get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("user"))
    {
        return false;
    }
    let mut single = String::new();
    block_text(&msgs[0], &mut single);
    normalize_probe_text(single.trim()) == "hi"
}

fn unwrap_probe_envelope(body: &Value, protocol: HealthProbeProtocol) -> &Value {
    if protocol == HealthProbeProtocol::OpenAiResponses
        && body.get("type").and_then(Value::as_str) == Some("response.create")
    {
        if let Some(inner) = body.get("response").filter(|v| v.is_object()) {
            return inner;
        }
    }
    body
}

pub fn is_health_shape(
    headers: &HeaderMap,
    body: &Value,
    cfg: &HealthProbeConfig,
    protocol: HealthProbeProtocol,
    official_traffic: Option<bool>,
) -> bool {
    is_health_shape_inner(headers, body, cfg, protocol, official_traffic, true)
}

fn is_health_shape_inner(
    headers: &HeaderMap,
    body: &Value,
    cfg: &HealthProbeConfig,
    protocol: HealthProbeProtocol,
    official_traffic: Option<bool>,
    honor_real_bypass: bool,
) -> bool {
    let body = unwrap_probe_envelope(body, protocol);
    let match_cfg = &cfg.match_cfg;
    if honor_real_bypass && is_health_real_bypass(headers) {
        return false;
    }
    if match_cfg.sub2api_account_test
        && protocol != HealthProbeProtocol::OpenAiResponses
        && is_sub2api_account_test(body)
    {
        return true;
    }
    if official_traffic == Some(true) {
        return false;
    }
    if match_cfg.skip_official
        && official_traffic != Some(false)
        && verify_direct_claude_code_headers(headers, true)
    {
        return false;
    }
    if !match_cfg.ua_regex.is_empty() {
        match Regex::new(&format!("(?i){}", match_cfg.ua_regex)) {
            Ok(re) => {
                if !re.is_match(header_ua(headers)) {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }

    let max_tokens = inbound_max_tokens(body);
    let missing_ok = match_cfg.allow_missing_max_tokens
        && body.get("max_tokens").is_none_or(Value::is_null)
        && body.get("max_completion_tokens").is_none_or(Value::is_null)
        && body.get("max_output_tokens").is_none_or(Value::is_null)
        && body
            .get("generationConfig")
            .and_then(|g| g.get("maxOutputTokens"))
            .is_none_or(Value::is_null)
        && body
            .get("generation_config")
            .and_then(|g| g.get("max_output_tokens"))
            .is_none_or(Value::is_null);

    if !missing_ok && (max_tokens == 0 || max_tokens > match_cfg.max_tokens) {
        return false;
    }

    if match_cfg.require_no_system
        && (!system_text(body.get("system")).is_empty()
            || !system_text(body.get("systemInstruction")).is_empty()
            || !system_text(body.get("system_instruction")).is_empty())
    {
        return false;
    }

    if match_cfg.require_no_tools
        && body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    {
        return false;
    }

    let extracted = extract_probe_user_text(body);
    if match_cfg.require_single_user && (extracted.messages != 1 || extracted.users != 1) {
        return false;
    }

    analyze_probe_prompt(&extracted.text, match_cfg).matched
}

/// Evaluates whether an inbound HTTP/WS request should be answered locally from configured
/// default health/probe responses (`cache_default.enabled == true`).
pub fn decide_health_probe_intercept(
    headers: &HeaderMap,
    body: &Value,
    routing: &Value,
    protocol: HealthProbeProtocol,
    model_hint: Option<&str>,
    official_traffic: Option<bool>,
) -> Option<HealthProbeDecision> {
    let cfg = HealthProbeConfig::from_routing_json(routing);
    if !cfg.cache_default.enabled || !cfg.intercept_unofficial {
        return None;
    }

    let body = unwrap_probe_envelope(body, protocol);
    let platform = health_platform_of(body, model_hint, protocol);
    if !is_health_shape(headers, body, &cfg, protocol, official_traffic) {
        return None;
    }

    let analysis = if cfg.match_cfg.sub2api_account_test
        && protocol != HealthProbeProtocol::OpenAiResponses
        && is_sub2api_account_test(body)
    {
        ProbePromptAnalysis {
            matched: true,
            kind: Some(ProbePromptKind::Sub2apiAccountTest),
            want_pong: false,
            explicit_pong_instruction: false,
        }
    } else {
        let extracted = extract_probe_user_text(body);
        analyze_probe_prompt(&extracted.text, &cfg.match_cfg)
    };

    let inbound_model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| model_hint.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("");

    let pinned = cfg.cache_model.trim();
    let model = if !inbound_model.is_empty() {
        inbound_model.to_owned()
    } else if !pinned.is_empty() && (platform != "google" || is_gemini_series_id(pinned)) {
        pinned.to_owned()
    } else {
        cfg.cache_default
            .model_fallback
            .for_platform(platform)
            .to_owned()
    };

    let reply_text = if analysis.want_pong {
        cfg.cache_default.pong_text
    } else {
        cfg.cache_default.text
    };

    Some(HealthProbeDecision {
        platform,
        model,
        reply_text,
        input_tokens: cfg.cache_default.input_tokens,
        output_tokens: cfg.cache_default.output_tokens,
    })
}

fn unix_timestamp_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000)
}

fn build_collected_response(
    protocol: HealthProbeProtocol,
    decision: &HealthProbeDecision,
) -> CollectedFlatResponse {
    let message_id = match protocol {
        HealthProbeProtocol::AnthropicMessages => generate_warmup_message_id(),
        HealthProbeProtocol::OpenAiChat => ResponseIds::default().synth("chatcmpl-", 0),
        HealthProbeProtocol::OpenAiCompletions => ResponseIds::default().synth("cmpl-", 0),
        HealthProbeProtocol::OpenAiResponses | HealthProbeProtocol::GoogleGemini => {
            ResponseIds::default().synth("resp_", 0)
        }
    };
    CollectedFlatResponse {
        message_id,
        model: decision.model.clone(),
        role: FlatRole::Assistant,
        blocks: vec![FlatBlock::Text {
            text: decision.reply_text.clone(),
            signature: None,
            phase: None,
        }],
        stop_reason: FlatStopReason::EndTurn,
        usage: FlatUsage {
            input_tokens: Some(decision.input_tokens),
            output_tokens: Some(decision.output_tokens),
            ..FlatUsage::default()
        },
        ..CollectedFlatResponse::default()
    }
}

fn encode_stream_with_encoder(
    mut encoder: Box<dyn ClientStreamEncoder>,
    decision: &HealthProbeDecision,
    message_id: String,
) -> Result<RenderedClientResponse, WireError> {
    let mut out = BytesMut::new();
    let usage = FlatUsage {
        input_tokens: Some(decision.input_tokens),
        output_tokens: Some(decision.output_tokens),
        ..FlatUsage::default()
    };
    encoder.encode(
        FlatStreamEvent::MessageStart {
            message_id,
            model: decision.model.clone(),
            role: FlatRole::Assistant,
        },
        &mut out,
    )?;
    encoder.encode(FlatStreamEvent::Usage(usage), &mut out)?;
    encoder.encode(
        FlatStreamEvent::TextDelta {
            index: 0,
            text: decision.reply_text.clone(),
            phase: None,
        },
        &mut out,
    )?;
    encoder.encode(
        FlatStreamEvent::Stop {
            reason: FlatStopReason::EndTurn,
            stop_sequence: None,
            safeguard_results: None,
        },
        &mut out,
    )?;
    encoder.finish(&mut out)?;

    let mut headers = HeaderMap::new();
    if let Ok(ct) = HeaderValue::from_str(encoder.content_type()) {
        headers.insert(http::header::CONTENT_TYPE, ct);
    }
    if encoder.content_type().starts_with("text/event-stream") {
        headers.insert(
            http::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );
        headers.insert(
            http::header::CONNECTION,
            HeaderValue::from_static("keep-alive"),
        );
    }
    Ok(RenderedClientResponse {
        status: StatusCode::OK,
        headers,
        body: out.freeze(),
    })
}

pub fn render_health_probe_http_response(
    protocol: HealthProbeProtocol,
    decision: &HealthProbeDecision,
    stream: bool,
    gemini_alt_sse: bool,
) -> Result<RenderedClientResponse, WireError> {
    let collected = build_collected_response(protocol, decision);
    if !stream {
        return match protocol {
            HealthProbeProtocol::AnthropicMessages => AnthropicResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiChat => OpenAiChatResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiResponses => {
                OpenAiResponsesResponseRenderer.render(&collected)
            }
            HealthProbeProtocol::GoogleGemini => GeminiResponseRenderer.render(&collected),
            HealthProbeProtocol::OpenAiCompletions => {
                let body = Bytes::from(
                    serde_json::to_vec(&json!({
                        "id": collected.message_id,
                        "object": "text_completion",
                        "created": unix_timestamp_secs(),
                        "model": decision.model,
                        "choices": [{
                            "text": decision.reply_text,
                            "index": 0,
                            "logprobs": Value::Null,
                            "finish_reason": "stop"
                        }],
                        "usage": {
                            "prompt_tokens": decision.input_tokens,
                            "completion_tokens": decision.output_tokens,
                            "total_tokens": decision.input_tokens + decision.output_tokens
                        }
                    }))
                    .unwrap_or_default(),
                );
                Ok(RenderedClientResponse::json(StatusCode::OK, body))
            }
        };
    }

    match protocol {
        HealthProbeProtocol::AnthropicMessages => encode_stream_with_encoder(
            Box::new(AnthropicStreamEncoder::new()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiChat => encode_stream_with_encoder(
            Box::new(OpenAiChatStreamEncoder::new()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiResponses => encode_stream_with_encoder(
            Box::new(OpenAiResponsesStreamEncoder::new_sse()),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::GoogleGemini => encode_stream_with_encoder(
            Box::new(GeminiStreamEncoder::new(gemini_alt_sse)),
            decision,
            collected.message_id,
        ),
        HealthProbeProtocol::OpenAiCompletions => {
            let chunk = serde_json::to_string(&json!({
                "id": collected.message_id,
                "object": "text_completion",
                "model": decision.model,
                "choices": [{
                    "text": decision.reply_text,
                    "index": 0,
                    "finish_reason": "stop"
                }]
            }))
            .unwrap_or_default();
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let mut headers = HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            headers.insert(
                http::header::CACHE_CONTROL,
                HeaderValue::from_static("no-cache"),
            );
            headers.insert(
                http::header::CONNECTION,
                HeaderValue::from_static("keep-alive"),
            );
            Ok(RenderedClientResponse {
                status: StatusCode::OK,
                headers,
                body: Bytes::from(sse.into_bytes()),
            })
        }
    }
}

pub fn render_health_probe_ws_frames(
    decision: &HealthProbeDecision,
) -> Result<Vec<Bytes>, WireError> {
    let rendered = encode_stream_with_encoder(
        Box::new(OpenAiResponsesStreamEncoder::new_websocket()),
        decision,
        String::new(),
    )?;
    let raw = String::from_utf8_lossy(&rendered.body);
    let frames = raw
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| Bytes::from(format!("{line}\n").into_bytes()))
        .collect();
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTRACT_JSON: &str =
        include_str!("../../../../test/fixtures/health-probe-contract.json");

    fn header_map_from_json(v: &Value) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(obj) = v.as_object() {
            for (k, val) in obj {
                if let Some(s) = val.as_str() {
                    if let (Ok(name), Ok(hv)) = (
                        http::header::HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(s),
                    ) {
                        h.insert(name, hv);
                    }
                }
            }
        }
        h
    }

    fn protocol_from_str(s: &str) -> HealthProbeProtocol {
        match s {
            "anthropic.messages" => HealthProbeProtocol::AnthropicMessages,
            "openai.chat" => HealthProbeProtocol::OpenAiChat,
            "openai.completions" => HealthProbeProtocol::OpenAiCompletions,
            "openai.responses" => HealthProbeProtocol::OpenAiResponses,
            "google.gemini" | "gemini" => HealthProbeProtocol::GoogleGemini,
            other => panic!("unknown test protocol: {other}"),
        }
    }

    #[test]
    fn shared_golden_contract_parity_with_node() {
        let contract: Value = serde_json::from_str(CONTRACT_JSON).expect("valid golden JSON");
        let dc = &contract["default_contract"];
        let def_cfg = HealthProbeConfig::default();

        assert_eq!(def_cfg.enabled, dc["enabled"].as_bool().unwrap());
        assert_eq!(
            def_cfg.realtime_probe,
            dc["realtime_probe"].as_bool().unwrap()
        );
        assert_eq!(
            def_cfg.cache_default.enabled,
            dc["cache_default"]["enabled"].as_bool().unwrap()
        );
        assert_eq!(
            def_cfg.cache_default.text,
            dc["cache_default"]["text"].as_str().unwrap()
        );
        assert_eq!(
            def_cfg.cache_default.pong_text,
            dc["cache_default"]["pong_text"].as_str().unwrap()
        );
        assert_eq!(
            def_cfg.match_cfg.max_tokens,
            dc["match"]["max_tokens"].as_u64().unwrap()
        );
        assert_eq!(
            def_cfg.match_cfg.max_prompt_chars,
            dc["match"]["max_prompt_chars"].as_u64().unwrap() as usize
        );
        for p in dc["match"]["prompts"].as_array().unwrap() {
            let ps = p.as_str().unwrap();
            assert!(
                def_cfg.match_cfg.prompts.iter().any(|x| x == ps),
                "missing default prompt in Rust: {ps}"
            );
        }

        let routing_on = json!({
            "health_probe": {
                "cache_default": { "enabled": true },
                "realtime_probe": false
            }
        });
        let cfg_on = HealthProbeConfig::from_routing_json(&routing_on);
        assert!(cfg_on.enabled);
        assert!(cfg_on.cache_default.enabled);
        assert!(!cfg_on.realtime_probe);
        assert!(!cfg_on.anthropic_enabled);
        assert!(!cfg_on.openai_enabled);
        assert!(!cfg_on.google_enabled);

        for case in contract["probe_shape_cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let proto = protocol_from_str(case["protocol"].as_str().unwrap());
            let headers = header_map_from_json(&case["headers"]);
            let official = case.get("official_traffic").and_then(Value::as_bool);
            let expect_match = case["expect_match"].as_bool().unwrap();

            let matched = is_health_shape(&headers, &case["body"], &cfg_on, proto, official);
            assert_eq!(matched, expect_match, "is_health_shape mismatch for {name}");

            if expect_match {
                let expect_reply = case["expect_reply_text"].as_str().unwrap();
                let dec = decide_health_probe_intercept(
                    &headers,
                    &case["body"],
                    &routing_on,
                    proto,
                    None,
                    official,
                )
                .unwrap_or_else(|| panic!("expected intercept decision for {name}"));
                assert_eq!(dec.reply_text, expect_reply, "wrong reply text for {name}");

                let rendered_json =
                    render_health_probe_http_response(proto, &dec, false, false).unwrap();
                assert_eq!(rendered_json.status, StatusCode::OK);
                let json_str = String::from_utf8_lossy(&rendered_json.body);
                assert!(
                    json_str.contains(expect_reply),
                    "JSON output missing {expect_reply} for {name}: {json_str}"
                );
                assert!(
                    !json_str.contains("msg_health_"),
                    "forbidden msg_health_ id in {name}"
                );

                let rendered_sse =
                    render_health_probe_http_response(proto, &dec, true, true).unwrap();
                assert_eq!(rendered_sse.status, StatusCode::OK);
                let sse_str = String::from_utf8_lossy(&rendered_sse.body);
                assert!(
                    sse_str.contains(expect_reply),
                    "SSE output missing {expect_reply} for {name}: {sse_str}"
                );
            }
        }
    }

    #[test]
    fn ws_and_gemini_json_array_rendering() {
        let decision = HealthProbeDecision {
            platform: "openai",
            model: "gpt-5.4".to_owned(),
            reply_text: "pong".to_owned(),
            input_tokens: 8,
            output_tokens: 2,
        };
        let ws_frames = render_health_probe_ws_frames(&decision).unwrap();
        let joined = ws_frames
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect::<String>();
        assert!(joined.contains("\"response.completed\""));
        assert!(joined.contains("\"pong\""));

        let gem_dec = HealthProbeDecision {
            platform: "google",
            model: "gemini-2.5-flash".to_owned(),
            reply_text: "ok".to_owned(),
            input_tokens: 8,
            output_tokens: 2,
        };
        let arr_resp = render_health_probe_http_response(
            HealthProbeProtocol::GoogleGemini,
            &gem_dec,
            true,
            false,
        )
        .unwrap();
        let arr_val: Value = serde_json::from_slice(&arr_resp.body).unwrap();
        assert!(arr_val.is_array());
        assert_eq!(
            arr_val[0]["candidates"][0]["content"]["parts"][0]["text"],
            "ok"
        );
    }

    #[test]
    fn arithmetic_and_tiny_max_tokens_probes_are_hard_blocked_when_enabled() {
        let routing_on = json!({ "health_probe": { "block": { "enabled": true } } });
        let headers = HeaderMap::new();

        // 0. The switch is off unless it is set, and never covers the Claude Desktop connection test.
        for routing_off in [json!({}), json!({ "health_probe": { "block": {} } })] {
            assert!(
                decide_probe_block(
                    &headers,
                    &json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 4,
                        "messages": [{"role": "user", "content": "1+1="}]
                    }),
                    &routing_off,
                    HealthProbeProtocol::AnthropicMessages,
                    None,
                )
                .is_none(),
                "probe blocking must be off by default: {routing_off}"
            );
        }
        let mut desktop_headers = HeaderMap::new();
        desktop_headers.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static("Mozilla/5.0 Claude/1.0.0 Electron/35.0.0"),
        );
        desktop_headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        let desktop_probe = json!({
            "model": "claude-haiku-4-5",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}]
        });
        for (probe_headers, blocked) in [(&desktop_headers, false), (&headers, true)] {
            assert_eq!(
                decide_probe_block(
                    probe_headers,
                    &desktop_probe,
                    &routing_on,
                    HealthProbeProtocol::AnthropicMessages,
                    None,
                )
                .is_some(),
                blocked
            );
        }

        // 1. Exact customer pattern: `1+1=` with `max_tokens: 4` on Anthropic Messages.
        let dec = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 4,
                "messages": [{"role": "user", "content": "1+1="}]
            }),
            &routing_on,
            HealthProbeProtocol::AnthropicMessages,
            None,
        )
        .expect("1+1= max_tokens=4 must be blocked");
        assert_eq!(dec.reason, ProbeBlockReason::ArithmeticProbe);
        assert_eq!(dec.status_code, 403);
        assert_eq!(dec.max_tokens, 4);

        // 2. Arithmetic probes (`1 + 1 = ?`) are still blocked on official traffic by default
        //    (`skip_official: false`), while explicit `skip_official: true` exempts official traffic.
        let dec_sys = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-opus-4-6",
                "max_tokens": 4,
                "system": "You are a helpful assistant.",
                "messages": [{"role": "user", "content": "1 + 1 = ?"}]
            }),
            &routing_on,
            HealthProbeProtocol::AnthropicMessages,
            Some(true),
        )
        .expect("1 + 1 = ? with max_tokens=4 must be blocked even on official traffic by default");
        assert_eq!(dec_sys.reason, ProbeBlockReason::ArithmeticProbe);

        let routing_skip_official = json!({
            "health_probe": {
                "block": {
                    "enabled": true,
                    "skip_official": true
                }
            }
        });
        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-opus-4-6",
                    "max_tokens": 4,
                    "system": "You are a helpful assistant.",
                    "messages": [{"role": "user", "content": "1 + 1 = ?"}]
                }),
                &routing_skip_official,
                HealthProbeProtocol::AnthropicMessages,
                Some(true),
            )
            .is_none(),
            "explicit skip_official=true must exempt official traffic"
        );

        // 3. Chinese arithmetic probe on OpenAI Chat without max_tokens and no system.
        let dec_zh = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-sonnet-4-6",
                "messages": [{"role": "user", "content": "1+1等于几"}]
            }),
            &routing_on,
            HealthProbeProtocol::OpenAiChat,
            None,
        )
        .expect("chinese arithmetic probe must be blocked");
        assert_eq!(dec_zh.reason, ProbeBlockReason::ArithmeticProbe);

        // 4. Non-arithmetic short prompt with tiny max_tokens=4 is blocked by default on
        //    non-official traffic (`block_tiny_max_tokens: true`), while official traffic is
        //    exempted from TinyMaxTokensProbe (but still subject to ArithmeticProbe above).
        let dec_tiny = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 4,
                "messages": [{"role": "user", "content": "say hello"}]
            }),
            &routing_on,
            HealthProbeProtocol::AnthropicMessages,
            None,
        )
        .expect(
            "tiny max_tokens=4 short prompt must be blocked by default for non-official traffic",
        );
        assert_eq!(dec_tiny.reason, ProbeBlockReason::TinyMaxTokensProbe);

        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4,
                    "messages": [{"role": "user", "content": "say hello"}]
                }),
                &routing_on,
                HealthProbeProtocol::AnthropicMessages,
                Some(true),
            )
            .is_none(),
            "official traffic must be exempted from TinyMaxTokensProbe even when skip_official=false"
        );

        // 5. Verified official Claude Code haiku ping (max_tokens=1) is exempted for warmup-intercept.
        let haiku_ping = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-haiku-4-5-20251001",
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "hi"}]
            }),
            &routing_on,
            HealthProbeProtocol::AnthropicMessages,
            Some(true),
        );
        assert!(
            haiku_ping.is_none(),
            "official Claude Code haiku warmup ping must not be hard-blocked"
        );

        // 6. Untrusted x-kin-health-real: 1 header must NOT bypass probe block for external callers.
        let mut spoofed_bypass_headers = HeaderMap::new();
        spoofed_bypass_headers.insert(HEALTH_REAL_HEADER, HeaderValue::from_static("1"));
        assert!(
            decide_probe_block(
                &spoofed_bypass_headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4,
                    "messages": [{"role": "user", "content": "1+1="}]
                }),
                &routing_on,
                HealthProbeProtocol::AnthropicMessages,
                None,
            )
            .is_some(),
            "external x-kin-health-real header must not bypass probe blocking"
        );

        // 7. OpenAI Chat & Responses inline system/developer message cannot bypass single-turn probe block.
        let oai_sys = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 4,
                "messages": [
                    {"role": "system", "content": "You are concise."},
                    {"role": "user", "content": "1+1="}
                ]
            }),
            &routing_on,
            HealthProbeProtocol::OpenAiChat,
            None,
        )
        .expect("OpenAI Chat with inline system message + 1+1= must be blocked");
        assert_eq!(oai_sys.reason, ProbeBlockReason::ArithmeticProbe);

        let resp_dev = decide_probe_block(
            &headers,
            &json!({
                "model": "gpt-5.4",
                "max_output_tokens": 4,
                "input": [
                    {"role": "developer", "content": "Reply briefly."},
                    {"role": "user", "content": "1+1+1="}
                ]
            }),
            &routing_on,
            HealthProbeProtocol::OpenAiResponses,
            None,
        )
        .expect("OpenAI Responses with developer message + multi-term arithmetic must be blocked");
        assert_eq!(resp_dev.reason, ProbeBlockReason::ArithmeticProbe);

        // 8. Legitimate multi-turn, tool-bearing, or long-system-prompt classifier requests are NOT blocked.
        let long_system =
            "Classify the user message into one of the billing categories. ".repeat(12);
        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4,
                    "system": long_system,
                    "messages": [{"role": "user", "content": "退款申请怎么操作"}]
                }),
                &routing_on,
                HealthProbeProtocol::AnthropicMessages,
                None,
            )
            .is_none(),
            "long-system-prompt classifier with max_tokens=4 must not be false-positived"
        );
        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4,
                    "tools": [{"name": "bash", "input_schema": {"type": "object"}}],
                    "messages": [{"role": "user", "content": "1+1="}]
                }),
                &routing_on,
                HealthProbeProtocol::AnthropicMessages,
                None,
            )
            .is_none()
        );
        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4096,
                    "system": long_system,
                    "messages": [{"role": "user", "content": "1+1="}]
                }),
                &routing_on,
                HealthProbeProtocol::AnthropicMessages,
                None,
            )
            .is_none()
        );

        // 8. block_standard_probes=true rejects standard `ping`/`hi` probes with 403.
        let routing_strict = json!({
            "health_probe": {
                "block": {
                    "enabled": true,
                    "block_standard_probes": true,
                    "status_code": 403
                }
            }
        });
        let dec_std = decide_probe_block(
            &headers,
            &json!({
                "model": "claude-sonnet-4-6",
                "max_tokens": 64,
                "messages": [{"role": "user", "content": "ping"}]
            }),
            &routing_strict,
            HealthProbeProtocol::AnthropicMessages,
            None,
        )
        .expect("standard probe must be blocked when block_standard_probes=true");
        assert_eq!(dec_std.reason, ProbeBlockReason::StandardProbe);
        assert_eq!(dec_std.status_code, 403);

        // 9. Explicit block.enabled=false disables all hard-blocking.
        let routing_off = json!({
            "health_probe": { "block": { "enabled": false } }
        });
        assert!(
            decide_probe_block(
                &headers,
                &json!({
                    "model": "claude-sonnet-4-6",
                    "max_tokens": 4,
                    "messages": [{"role": "user", "content": "1+1="}]
                }),
                &routing_off,
                HealthProbeProtocol::AnthropicMessages,
                None,
            )
            .is_none()
        );
    }

    #[test]
    fn arithmetic_probe_regex_excludes_dates_ranges_fractions_scores_and_ids() {
        for benign in [
            "12-25",
            "25/12/26",
            "100-200",
            "1/2",
            "1-1",
            "192-168-1-1",
            "1/2?",
            "12-25?",
        ] {
            assert!(
                !is_arithmetic_probe(benign),
                "benign input `{benign}` must NOT be classified as an arithmetic probe"
            );
        }

        for probe in [
            "1+1",
            "1+1=",
            "2+2=?",
            "3 * 4 =",
            "2*3",
            "1+1+1=",
            "10 - 2",
            "12 / 3",
            "10-2=",
            "12/3=",
            "what is 1+1?",
            "1+1等于几",
        ] {
            assert!(
                is_arithmetic_probe(probe),
                "arithmetic probe `{probe}` must be blocked"
            );
        }
    }

    #[test]
    fn block_standard_probes_ignores_health_real_bypass_header() {
        let routing_strict = json!({
            "health_probe": {
                "cache_default": { "enabled": true },
                "block": {
                    "enabled": true,
                    "block_standard_probes": true,
                    "status_code": 403
                }
            }
        });
        let mut headers = HeaderMap::new();
        headers.insert(HEALTH_REAL_HEADER, HeaderValue::from_static("1"));
        let body = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": "ping"}]
        });

        // Cache intercept still honors x-kin-health-real: 1
        assert!(
            decide_health_probe_intercept(
                &headers,
                &body,
                &routing_strict,
                HealthProbeProtocol::AnthropicMessages,
                None,
                None,
            )
            .is_none()
        );

        // Hard probe block MUST NOT be bypassed by x-kin-health-real: 1
        let dec = decide_probe_block(
            &headers,
            &body,
            &routing_strict,
            HealthProbeProtocol::AnthropicMessages,
            None,
        )
        .expect("x-kin-health-real: 1 must not bypass block_standard_probes");
        assert_eq!(dec.reason, ProbeBlockReason::StandardProbe);
    }
}
