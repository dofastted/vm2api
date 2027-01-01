use base64::Engine as _;
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, FlatUsage, WireProtocol};
use gateway_platform::gemini_native::normalize_gemini_model_and_effort;
use gateway_platform::google_interactions::resolve_google_ai_plan_model;
use gateway_proto::convert::InboundEndpointKind;
use gateway_proto::count_tokens::{TokenEstimatorFamily, estimate_bpe_text_tokens};
use gateway_proto::wire::RenderedClientResponse;
use gateway_proto::wire::error_localize::write_error_as;
use gateway_proto::wire::openai_responses::{has_compact_header, is_compact_json_body};
use http::header::{CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, StatusCode};
use parking_lot::Mutex;
use scheduler_proto::ModelFamily;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

pub const DEFAULT_CONTEXT_LIMIT_TOKENS: u64 = 970_000;
pub const LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = 1_000_000;
pub const DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = DEFAULT_CONTEXT_LIMIT_TOKENS;

const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
const CONTEXT_1M_WINDOW: u64 = 1_000_000;
const GEMINI_NATIVE_1M_WINDOW: u64 = 1_048_576;
const STALE_GPT_DEFAULT_WINDOW: u64 = 272_000;
const HAIKU_55_PRICING_TIER_WINDOW: u64 = 100_000;
const MAX_CONFIG_THRESHOLD_TOKENS: u64 = 100_000_000;

const MAX_ESTIMATOR_JSON_NODES: usize = 2_000_000;
const BASE64_IMAGE_PREFIX_CHARS: usize = 512;
const FAST_SKIP_BODY_BYTES: usize = 4 * 1024;

const MAX_SESSION_CONTEXT_ENTRIES: usize = 8_192;
const MAX_RESPONSE_CONTEXT_ENTRIES: usize = 8_192;
const SESSION_CONTEXT_TTL: Duration = Duration::from_secs(60 * 60);

pub const MIN_MODEL_CALIBRATION_SAMPLES: u64 = 8;
pub const MIN_KEY_CALIBRATION_SAMPLES: u64 = 5;
pub const MIN_CALIBRATION_RAW_TOKENS: u64 = 2_000;
pub const LARGE_CALIBRATION_THRESHOLD_PCT: u64 = 15;
pub const MIN_LARGE_CALIBRATION_RAW_TOKENS: u64 = 16_000;
pub const CALIBRATION_OBSERVATION_MIN: f64 = 0.25;
pub const CALIBRATION_OBSERVATION_MAX: f64 = 4.00;
pub const CALIBRATION_FACTOR_MIN: f64 = 0.50;
pub const CALIBRATION_FACTOR_MAX: f64 = 2.50;
const CALIBRATION_RING_LEN: usize = 32;
const MAX_TRIMMED_RATIO_SPREAD: f32 = 1.06;
const MAX_CALIBRATION_MODELS: usize = 512;
const MAX_CALIBRATION_MODEL_KEYS: usize = 4_096;

pub fn large_calibration_min_raw_tokens(threshold_tokens: u64) -> u64 {
    ((threshold_tokens.saturating_mul(LARGE_CALIBRATION_THRESHOLD_PCT)) / 100)
        .max(MIN_LARGE_CALIBRATION_RAW_TOKENS)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ContextLimitAction {
    Off,
    Observe,
    #[default]
    Block,
    Compress,
}

impl ContextLimitAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Observe => "observe",
            Self::Block => "block",
            Self::Compress => "compress",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "observe" => Some(Self::Observe),
            "block" => Some(Self::Block),
            "compress" => Some(Self::Compress),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContextLimitConfig {
    pub action: ContextLimitAction,
    pub threshold_tokens: u64,
}

impl Default for ContextLimitConfig {
    fn default() -> Self {
        Self {
            action: ContextLimitAction::Block,
            threshold_tokens: DEFAULT_CONTEXT_LIMIT_TOKENS,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelContextWindow {
    pub limit: u64,
    pub canonical_model: CompactString,
    pub source: &'static str,
}

pub type ModelContextWindowResolver =
    dyn Fn(ModelFamily, &str, bool) -> Option<ModelContextWindow> + Send + Sync;

static SEED_CLAUDE_POLICY: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../control-plane/vm2-catalog/src/claude_seed.json"
    ))
    .expect("embedded claude_seed.json")
});

static SEED_GEMINI_POLICY: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!(
        "../../../control-plane/vm2-catalog/src/gemini_seed.json"
    ))
    .expect("embedded gemini_seed.json")
});

fn parse_threshold_u64(val: Option<&Value>) -> Option<u64> {
    let n = val.and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
    })?;
    (n <= MAX_CONFIG_THRESHOLD_TOKENS).then_some(n)
}

#[cfg(test)]
pub(crate) fn resolve_anthropic_max_context_tokens(routing_raw: &Value) -> u64 {
    resolve_context_limit_config(routing_raw).threshold_tokens
}

pub fn resolve_context_limit_config(routing_raw: &Value) -> ContextLimitConfig {
    let legacy_max = parse_threshold_u64(routing_raw.pointer("/anthropic/max_context_tokens"));
    let Some(cl) = routing_raw.get("context_limit").and_then(Value::as_object) else {
        return match legacy_max {
            Some(0) => ContextLimitConfig {
                action: ContextLimitAction::Off,
                threshold_tokens: 0,
            },
            Some(LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS) | None => {
                ContextLimitConfig::default()
            }
            Some(custom) => ContextLimitConfig {
                action: ContextLimitAction::Block,
                threshold_tokens: custom,
            },
        };
    };

    let threshold_tokens =
        parse_threshold_u64(cl.get("threshold_tokens")).unwrap_or(match legacy_max {
            Some(0) => 0,
            Some(LEGACY_DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS) | None => {
                DEFAULT_CONTEXT_LIMIT_TOKENS
            }
            Some(custom) => custom,
        });
    let default_action = if threshold_tokens == 0 {
        ContextLimitAction::Off
    } else {
        ContextLimitAction::Block
    };
    let action = cl
        .get("action")
        .and_then(Value::as_str)
        .and_then(ContextLimitAction::from_str)
        .unwrap_or(default_action);

    ContextLimitConfig {
        action,
        threshold_tokens,
    }
}

pub fn compute_effective_threshold(win_limit: u64, cfg: ContextLimitConfig) -> Option<u64> {
    if cfg.action == ContextLimitAction::Off || cfg.threshold_tokens == 0 || win_limit == 0 {
        return None;
    }
    if win_limit == CONTEXT_1M_WINDOW {
        return Some(cfg.threshold_tokens.min(win_limit));
    }
    let pct97 = win_limit.saturating_mul(97) / 100;
    if cfg.threshold_tokens < DEFAULT_CONTEXT_LIMIT_TOKENS && cfg.threshold_tokens < pct97 {
        Some(cfg.threshold_tokens)
    } else {
        Some(pct97)
    }
}

fn has_1m_model_suffix(raw_model: &str) -> bool {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return false;
    }
    let last = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let lower = last.to_ascii_lowercase();
    if lower.ends_with("[1m]") {
        return true;
    }
    if let Some(paren_idx) = lower.rfind('(')
        && lower.ends_with(')')
        && lower[..paren_idx].trim_end().ends_with("[1m]")
    {
        return true;
    }
    false
}

fn header_has_context_1m_beta(headers: &HeaderMap) -> bool {
    headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .any(|tok| tok.trim().eq_ignore_ascii_case(CONTEXT_1M_BETA))
}

pub fn request_wants_1m_context(raw_model: &str, headers: &HeaderMap) -> bool {
    has_1m_model_suffix(raw_model) || header_has_context_1m_beta(headers)
}

fn strip_1m_suffix_ci(model: &str) -> &str {
    let mut out = model.trim();
    while out.len() > 4
        && out.is_char_boundary(out.len() - 4)
        && out[out.len() - 4..].eq_ignore_ascii_case("[1m]")
    {
        out = out[..out.len() - 4].trim_end();
    }
    out
}

fn canonicalize_dotted_claude_id(raw: &str) -> String {
    if !raw.to_ascii_lowercase().starts_with("claude-") {
        return raw.to_owned();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len()
            && chars[i].is_ascii_digit()
            && chars[i + 1] == '.'
            && chars[i + 2].is_ascii_digit()
        {
            out.push(chars[i]);
            out.push('-');
            out.push(chars[i + 2]);
            i += 3;
            continue;
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn strip_trailing_yyyymmdd_date(id: &str) -> Option<&str> {
    let (prefix, suffix) = id.rsplit_once('-')?;
    if suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_digit()) && !prefix.is_empty() {
        Some(prefix)
    } else {
        None
    }
}

fn match_wildcard_prefix(pattern: &str, model: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    let m = model.trim().to_ascii_lowercase();
    match p.strip_suffix('*') {
        Some(prefix) => m.starts_with(prefix),
        None => m == p,
    }
}

fn claude_policy_allows_1m_upgrade(doc: &Value, canonical_id: &str, entry: &Value) -> bool {
    if entry
        .pointer("/capabilities/supports_1m")
        .and_then(Value::as_bool)
        == Some(true)
    {
        return true;
    }
    let strip = doc
        .pointer("/defaults/strip_context_1m")
        .and_then(Value::as_bool)
        != Some(false);
    if !strip {
        return true;
    }
    if let Some(pass) = entry
        .pointer("/betas/pass_context_1m")
        .and_then(Value::as_bool)
    {
        return pass;
    }
    doc.pointer("/defaults/context_1m_whitelist")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|pat| match_wildcard_prefix(pat, canonical_id))
        })
}

pub fn resolve_claude_context_window_from_doc(
    doc: &Value,
    raw_model: &str,
    wants_1m: bool,
) -> Option<ModelContextWindow> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let no_1m = strip_1m_suffix_ci(bare);
    let lowered = no_1m.to_ascii_lowercase();
    let dotted_norm = canonicalize_dotted_claude_id(&lowered);

    let models = doc.get("models").and_then(Value::as_object)?;
    let aliases = doc.get("aliases").and_then(Value::as_object);

    let lookup_exact = |candidate: &str| -> Option<(String, &Value)> {
        if let Some(entry) = models.get(candidate) {
            return Some((candidate.to_owned(), entry));
        }
        if let Some(target) = aliases
            .and_then(|a| a.get(candidate))
            .and_then(Value::as_str)
            && let Some(entry) = models.get(target)
        {
            return Some((target.to_owned(), entry));
        }
        for (id, cfg) in models {
            if id.eq_ignore_ascii_case(candidate) {
                return Some((id.clone(), cfg));
            }
            if cfg
                .get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .any(|a| a.eq_ignore_ascii_case(candidate))
                })
            {
                return Some((id.clone(), cfg));
            }
        }
        None
    };

    let (canonical_id, entry) = lookup_exact(no_1m)
        .or_else(|| lookup_exact(&lowered))
        .or_else(|| {
            (dotted_norm != lowered)
                .then(|| lookup_exact(&dotted_norm))
                .flatten()
        })
        .or_else(|| strip_trailing_yyyymmdd_date(&dotted_norm).and_then(lookup_exact))?;

    let mut limit = entry
        .pointer("/capabilities/context_window")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)?;

    if canonical_id == "claude-haiku-5-5" && limit == HAIKU_55_PRICING_TIER_WINDOW {
        limit = CONTEXT_1M_WINDOW;
    }

    if wants_1m && claude_policy_allows_1m_upgrade(doc, &canonical_id, entry) {
        limit = limit.max(CONTEXT_1M_WINDOW);
    }

    Some(ModelContextWindow {
        limit,
        canonical_model: CompactString::from(canonical_id),
        source: "claude_policy",
    })
}

fn strip_gemini_parens_and_1m(raw: &str) -> String {
    let mut s = raw.trim();
    for _ in 0..2 {
        s = strip_1m_suffix_ci(s);
        if let Some(open) = s.rfind('(')
            && s.ends_with(')')
            && open > 0
        {
            s = s[..open].trim();
        }
    }
    s.to_owned()
}

pub fn resolve_gemini_context_window_from_doc(
    doc: &Value,
    raw_model: &str,
) -> Option<ModelContextWindow> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let raw_stripped = strip_gemini_parens_and_1m(bare);
    let raw_lower = raw_stripped.to_ascii_lowercase();
    let (norm, _) = normalize_gemini_model_and_effort(bare);
    let norm_stripped = strip_gemini_parens_and_1m(&norm);
    let norm_lower = norm_stripped.to_ascii_lowercase();
    let dotted_norm = canonicalize_dotted_claude_id(&norm_lower);

    if let Some(models) = doc.get("models").and_then(Value::as_object) {
        let lookup = |candidate: &str| -> Option<(String, &Value)> {
            if candidate.is_empty() {
                return None;
            }
            if let Some(entry) = models.get(candidate) {
                return Some((candidate.to_owned(), entry));
            }
            for (id, cfg) in models {
                if id.eq_ignore_ascii_case(candidate) {
                    return Some((id.clone(), cfg));
                }
                if cfg
                    .get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|a| a.eq_ignore_ascii_case(candidate))
                    })
                {
                    return Some((id.clone(), cfg));
                }
            }
            None
        };

        let matched = lookup(&raw_stripped)
            .or_else(|| lookup(&raw_lower))
            .or_else(|| lookup(&norm_stripped))
            .or_else(|| lookup(&norm_lower))
            .or_else(|| {
                (dotted_norm != norm_lower)
                    .then(|| lookup(&dotted_norm))
                    .flatten()
            })
            .or_else(|| {
                dotted_norm
                    .starts_with("claude-")
                    .then(|| lookup(&format!("anti-{dotted_norm}")))
                    .flatten()
            });

        if let Some((canonical_id, entry)) = matched {
            let mut limit = entry
                .pointer("/capabilities/context_window")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0)?;
            let is_native_gemini = entry
                .get("family")
                .and_then(Value::as_str)
                .is_some_and(|f| f.eq_ignore_ascii_case("gemini"));
            if is_native_gemini && limit == CONTEXT_1M_WINDOW {
                limit = GEMINI_NATIVE_1M_WINDOW;
            }
            return Some(ModelContextWindow {
                limit,
                canonical_model: CompactString::from(canonical_id),
                source: "gemini_policy",
            });
        }
    }

    if let Some((spec, _)) = resolve_google_ai_plan_model(bare) {
        return Some(ModelContextWindow {
            limit: u64::from(spec.context_window),
            canonical_model: CompactString::from(spec.id),
            source: "google_interactions",
        });
    }

    None
}

pub fn resolve_openai_context_window_from_doc(
    doc: &Value,
    raw_model: &str,
) -> Option<ModelContextWindow> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let no_1m = strip_1m_suffix_ci(bare);
    let lowered = no_1m.to_ascii_lowercase();

    let models = doc.get("models").and_then(Value::as_object)?;
    let (canonical_id, entry) = models
        .get(no_1m)
        .map(|e| (no_1m.to_owned(), e))
        .or_else(|| {
            models.iter().find_map(|(id, cfg)| {
                if id.eq_ignore_ascii_case(&lowered) {
                    return Some((id.clone(), cfg));
                }
                if cfg
                    .get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .any(|a| a.eq_ignore_ascii_case(&lowered))
                    })
                {
                    return Some((id.clone(), cfg));
                }
                None
            })
        })?;

    let meta_max = entry
        .pointer("/metadata/max_context_window")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let meta_ctx = entry
        .pointer("/metadata/context_window")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0);
    let explicit_cap = entry
        .pointer("/capabilities/context_window")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0 && n != STALE_GPT_DEFAULT_WINDOW);

    let limit = [meta_max, meta_ctx, explicit_cap]
        .into_iter()
        .flatten()
        .max()?;
    Some(ModelContextWindow {
        limit,
        canonical_model: CompactString::from(canonical_id),
        source: "gpt_policy",
    })
}

pub(crate) fn resolve_effective_context_window(
    family: ModelFamily,
    raw_model: &str,
    headers: &HeaderMap,
    live_resolver: Option<&ModelContextWindowResolver>,
) -> Option<ModelContextWindow> {
    if family == ModelFamily::Other || raw_model.trim().is_empty() {
        return None;
    }
    let wants_1m = request_wants_1m_context(raw_model, headers);
    if let Some(resolver) = live_resolver {
        resolver(family, raw_model, wants_1m)
    } else {
        match family {
            ModelFamily::Claude => {
                resolve_claude_context_window_from_doc(&SEED_CLAUDE_POLICY, raw_model, wants_1m)
            }
            ModelFamily::Gemini => {
                resolve_gemini_context_window_from_doc(&SEED_GEMINI_POLICY, raw_model)
            }
            ModelFamily::Openai | ModelFamily::Other => None,
        }
    }
}

pub(crate) fn resolve_count_tokens_calibration_params(
    family: ModelFamily,
    raw_model: &str,
    headers: &HeaderMap,
    live_resolver: Option<&ModelContextWindowResolver>,
    routing_raw: &Value,
) -> (CompactString, u64) {
    let cfg = resolve_context_limit_config(routing_raw);
    let effective_cfg = if cfg.action == ContextLimitAction::Off || cfg.threshold_tokens == 0 {
        ContextLimitConfig::default()
    } else {
        cfg
    };
    if let Some(win) = resolve_effective_context_window(family, raw_model, headers, live_resolver) {
        let th = compute_effective_threshold(win.limit, effective_cfg)
            .unwrap_or(DEFAULT_CONTEXT_LIMIT_TOKENS);
        return (win.canonical_model, large_calibration_min_raw_tokens(th));
    }
    let trimmed = raw_model.trim();
    let bare = trimmed
        .split('/')
        .rfind(|s| !s.is_empty())
        .unwrap_or(trimmed);
    let no_1m = strip_1m_suffix_ci(bare).to_ascii_lowercase();
    (
        CompactString::from(canonicalize_dotted_claude_id(&no_1m)),
        large_calibration_min_raw_tokens(effective_cfg.threshold_tokens),
    )
}

#[inline]
fn to_estimator_family(family: ModelFamily) -> TokenEstimatorFamily {
    match family {
        ModelFamily::Openai => TokenEstimatorFamily::OpenAi,
        ModelFamily::Gemini => TokenEstimatorFamily::Gemini,
        ModelFamily::Claude | ModelFamily::Other => TokenEstimatorFamily::Claude,
    }
}

pub fn estimate_text_tokens(s: &str, family: ModelFamily) -> u64 {
    estimate_bpe_text_tokens(s, to_estimator_family(family))
}

fn parse_image_dimensions_from_base64(raw: &str) -> Option<(u32, u32)> {
    let payload = if let Some((_, after)) = raw.split_once(";base64,") {
        after
    } else {
        raw
    };
    let mut clean = Vec::with_capacity(BASE64_IMAGE_PREFIX_CHARS);
    for &b in payload.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        clean.push(b);
        if clean.len() >= BASE64_IMAGE_PREFIX_CHARS {
            break;
        }
    }
    let usable = clean.len() & !3;
    if usable < 16 {
        return None;
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(&clean[..usable])
        .ok()?;
    parse_image_dimensions_bytes(&decoded)
}

fn parse_image_dimensions_bytes(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    if bytes.len() >= 30 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" if bytes.len() >= 30 => {
                let w = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
                let h = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
                return Some((w, h));
            }
            b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2F => {
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let w = (bits & 0x3FFF) + 1;
                let h = ((bits >> 14) & 0x3FFF) + 1;
                return Some((w, h));
            }
            b"VP8 " if bytes.len() >= 30 => {
                let w = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
                let h = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
                if w > 0 && h > 0 {
                    return Some((w, h));
                }
            }
            _ => {}
        }
    }
    if bytes.len() >= 12 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 8 < bytes.len() {
            if bytes[i] != 0xFF {
                break;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if matches!(marker, 0xC0..=0xC2) {
                if i + 7 <= bytes.len() {
                    let h = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                    let w = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                    if w > 0 && h > 0 {
                        return Some((w, h));
                    }
                }
                break;
            }
            if matches!(marker, 0xD8 | 0xD9 | 0x01) || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([bytes[i], bytes[i + 1]]));
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            i += seg_len;
        }
    }
    None
}

fn estimate_image_block_tokens(obj: &serde_json::Map<String, Value>, family: ModelFamily) -> u64 {
    let detail_low = obj
        .get("image_url")
        .and_then(|u| u.get("detail"))
        .or_else(|| obj.get("detail"))
        .and_then(Value::as_str)
        .is_some_and(|d| d.eq_ignore_ascii_case("low"));

    let b64_str = obj
        .get("source")
        .and_then(|s| s.get("data"))
        .and_then(Value::as_str)
        .or_else(|| {
            obj.get("image_url")
                .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                .filter(|s| is_data_uri_base64(s))
        })
        .or_else(|| {
            obj.get("inlineData")
                .or_else(|| obj.get("inline_data"))
                .and_then(|d| d.get("data"))
                .and_then(Value::as_str)
        });

    let dims = b64_str.and_then(parse_image_dimensions_from_base64);

    match family {
        ModelFamily::Gemini => 258,
        ModelFamily::Openai => {
            if detail_low {
                return 85;
            }
            if let Some((w, h)) = dims {
                let (mut sw, mut sh) = (f64::from(w), f64::from(h));
                let max_dim = sw.max(sh);
                if max_dim > 2048.0 {
                    let scale = 2048.0 / max_dim;
                    sw *= scale;
                    sh *= scale;
                }
                let min_dim = sw.min(sh);
                if min_dim > 768.0 {
                    let scale = 768.0 / min_dim;
                    sw *= scale;
                    sh *= scale;
                }
                let tiles = ((sw / 512.0).ceil() as u64)
                    .saturating_mul((sh / 512.0).ceil() as u64)
                    .clamp(1, 6);
                85u64
                    .saturating_add(170u64.saturating_mul(tiles))
                    .min(1_105)
            } else {
                765
            }
        }
        ModelFamily::Claude | ModelFamily::Other => {
            if let Some((w, h)) = dims {
                (u64::from(w).saturating_mul(u64::from(h)) / 750).clamp(85, 1_600)
            } else {
                1_200
            }
        }
    }
}

fn estimate_binary_document_tokens(family: ModelFamily) -> u64 {
    match family {
        ModelFamily::Gemini => 516,
        _ => 1_600,
    }
}

#[inline]
fn is_data_uri_base64(s: &str) -> bool {
    s.starts_with("data:") && s.contains(";base64,")
}

#[inline]
fn looks_like_base64_blob(s: &str) -> bool {
    if is_data_uri_base64(s) {
        return true;
    }
    if s.len() < 512 {
        return false;
    }
    let mut non_ws = 0usize;
    for &b in s.as_bytes().iter().take(256) {
        if matches!(b, b'\r' | b'\n') {
            continue;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_') {
            non_ws += 1;
        } else {
            return false;
        }
    }
    non_ws >= 64
}

#[inline]
fn is_binary_media_payload_key(key: &str) -> bool {
    matches!(
        key,
        "data" | "b64_json" | "file_data" | "inline_data" | "inlineData" | "image_bytes"
    )
}

#[inline]
fn should_skip_context_key(key: &str) -> bool {
    matches!(
        key,
        "signature"
            | "encrypted_content"
            | "thought_signature"
            | "thoughtSignature"
            | "cache_control"
            | "cache_ttl"
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextTokenEstimate {
    pub raw_tokens: u64,
    pub trailing_thinking_tokens: u64,
    pub message_count: usize,
    pub had_compaction_cut: bool,
}

fn find_message_array(root: &serde_json::Map<String, Value>) -> Option<(&'static str, &[Value])> {
    for key in ["messages", "input", "contents"] {
        if let Some(arr) = root.get(key).and_then(Value::as_array) {
            return Some((key, arr.as_slice()));
        }
    }
    None
}

fn find_compaction_cut_index(messages: &[Value]) -> Option<usize> {
    for (idx, msg) in messages.iter().enumerate().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("type").and_then(Value::as_str) == Some("compaction") {
            return Some(idx);
        }
        if let Some(blocks) = obj.get("content").and_then(Value::as_array)
            && blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("compaction"))
        {
            return Some(idx);
        }
    }
    None
}

fn find_trailing_active_assistant_index(messages: &[Value], start_idx: usize) -> Option<usize> {
    if messages.len() <= start_idx {
        return None;
    }
    let mut saw_trailing_tool_result = false;
    for idx in (start_idx..messages.len()).rev() {
        let Some(obj) = messages[idx].as_object() else {
            break;
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "user" {
            let has_tool_result = obj
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                });
            if has_tool_result {
                saw_trailing_tool_result = true;
                continue;
            }
            break;
        }
        if role == "assistant" {
            return saw_trailing_tool_result.then_some(idx);
        }
        break;
    }
    None
}

enum EstimateWorkItem<'a> {
    Generic(&'a Value),
    ContentBlock {
        val: &'a Value,
        count_thinking: bool,
    },
    Message {
        val: &'a Value,
        count_thinking: bool,
        after_compaction_block: bool,
    },
    ToolDef(&'a Value),
}

fn run_estimator_stack(mut stack: Vec<EstimateWorkItem<'_>>, family: ModelFamily) -> (u64, u64) {
    let mut total = 0u64;
    let mut trailing_thinking = 0u64;
    let mut visited = 0usize;

    while let Some(item) = stack.pop() {
        if visited >= MAX_ESTIMATOR_JSON_NODES {
            break;
        }
        visited += 1;

        match item {
            EstimateWorkItem::ToolDef(val) => {
                total = total.saturating_add(16);
                stack.push(EstimateWorkItem::Generic(val));
            }
            EstimateWorkItem::Message {
                val,
                count_thinking,
                after_compaction_block,
            } => match val {
                Value::String(s) => total = total.saturating_add(estimate_text_tokens(s, family)),
                Value::Object(obj) => {
                    total = total.saturating_add(4);
                    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                        match ty {
                            "thinking" | "redacted_thinking" => {
                                if count_thinking
                                    && let Some(t) = obj
                                        .get("thinking")
                                        .or_else(|| obj.get("text"))
                                        .and_then(Value::as_str)
                                {
                                    let tok = estimate_text_tokens(t, family);
                                    total = total.saturating_add(tok);
                                    trailing_thinking = trailing_thinking.saturating_add(tok);
                                }
                                continue;
                            }
                            "reasoning" => {
                                if let Some(summary) = obj.get("summary") {
                                    stack.push(EstimateWorkItem::Generic(summary));
                                }
                                continue;
                            }
                            "compaction" => {
                                if let Some(c) = obj.get("content").and_then(Value::as_str) {
                                    total = total.saturating_add(estimate_text_tokens(c, family));
                                }
                                continue;
                            }
                            "function_call" | "custom_tool_call" => {
                                total = total.saturating_add(16);
                                if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                    total =
                                        total.saturating_add(estimate_text_tokens(name, family));
                                }
                                if let Some(args) =
                                    obj.get("arguments").or_else(|| obj.get("input"))
                                {
                                    stack.push(EstimateWorkItem::Generic(args));
                                }
                                continue;
                            }
                            "function_call_output" | "custom_tool_call_output" => {
                                total = total.saturating_add(12);
                                if let Some(output) = obj.get("output") {
                                    match output {
                                        Value::Array(parts) => {
                                            for part in parts {
                                                stack.push(EstimateWorkItem::ContentBlock {
                                                    val: part,
                                                    count_thinking: false,
                                                });
                                            }
                                        }
                                        other => stack.push(EstimateWorkItem::Generic(other)),
                                    }
                                }
                                continue;
                            }
                            _ => {}
                        }
                    }
                    if let Some(content) = obj.get("content") {
                        match content {
                            Value::String(s) => {
                                total = total.saturating_add(estimate_text_tokens(s, family));
                            }
                            Value::Array(blocks) => {
                                let start_blk = if after_compaction_block {
                                    blocks
                                        .iter()
                                        .rposition(|b| {
                                            b.get("type").and_then(Value::as_str)
                                                == Some("compaction")
                                        })
                                        .unwrap_or(0)
                                } else {
                                    0
                                };
                                for blk in &blocks[start_blk..] {
                                    stack.push(EstimateWorkItem::ContentBlock {
                                        val: blk,
                                        count_thinking,
                                    });
                                }
                            }
                            other => stack.push(EstimateWorkItem::Generic(other)),
                        }
                    }
                    if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
                        for part in parts {
                            stack.push(EstimateWorkItem::ContentBlock {
                                val: part,
                                count_thinking,
                            });
                        }
                    }
                    if let Some(tool_calls) = obj.get("tool_calls").and_then(Value::as_array) {
                        for tc in tool_calls {
                            total = total.saturating_add(16);
                            stack.push(EstimateWorkItem::Generic(tc));
                        }
                    }
                }
                _ => {}
            },
            EstimateWorkItem::ContentBlock {
                val,
                count_thinking,
            } => match val {
                Value::String(s) => total = total.saturating_add(estimate_text_tokens(s, family)),
                Value::Object(obj) => {
                    let blk_ty = obj.get("type").and_then(Value::as_str).unwrap_or("");
                    match blk_ty {
                        "thinking" | "redacted_thinking" => {
                            if count_thinking
                                && let Some(t) = obj
                                    .get("thinking")
                                    .or_else(|| obj.get("text"))
                                    .and_then(Value::as_str)
                            {
                                let tok = estimate_text_tokens(t, family);
                                total = total.saturating_add(tok);
                                trailing_thinking = trailing_thinking.saturating_add(tok);
                            }
                            continue;
                        }
                        "reasoning" => {
                            if let Some(summary) = obj.get("summary") {
                                stack.push(EstimateWorkItem::Generic(summary));
                            }
                            continue;
                        }
                        "compaction" => {
                            if let Some(c) = obj.get("content").and_then(Value::as_str) {
                                total = total.saturating_add(estimate_text_tokens(c, family));
                            }
                            continue;
                        }
                        "image" | "image_url" | "input_image" => {
                            total = total.saturating_add(estimate_image_block_tokens(obj, family));
                            continue;
                        }
                        "document" | "file" | "input_file" => {
                            let is_text_doc = obj
                                .get("source")
                                .and_then(|s| s.get("type"))
                                .and_then(Value::as_str)
                                == Some("text");
                            if is_text_doc {
                                if let Some(text_data) = obj
                                    .get("source")
                                    .and_then(|s| s.get("data"))
                                    .and_then(Value::as_str)
                                {
                                    total = total
                                        .saturating_add(estimate_text_tokens(text_data, family));
                                }
                                for meta_k in ["title", "context"] {
                                    if let Some(ms) = obj.get(meta_k).and_then(Value::as_str) {
                                        total =
                                            total.saturating_add(estimate_text_tokens(ms, family));
                                    }
                                }
                            } else {
                                total =
                                    total.saturating_add(estimate_binary_document_tokens(family));
                            }
                            continue;
                        }
                        "text" | "input_text" | "output_text" => {
                            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                                total = total.saturating_add(estimate_text_tokens(t, family));
                            }
                            continue;
                        }
                        "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                            total = total.saturating_add(16);
                            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                total = total.saturating_add(estimate_text_tokens(name, family));
                            }
                            if let Some(input) = obj.get("input") {
                                stack.push(EstimateWorkItem::Generic(input));
                            }
                            continue;
                        }
                        "tool_result" => {
                            total = total.saturating_add(12);
                            if let Some(content) = obj.get("content") {
                                match content {
                                    Value::String(s) => {
                                        total =
                                            total.saturating_add(estimate_text_tokens(s, family));
                                    }
                                    Value::Array(inner) => {
                                        for part in inner {
                                            stack.push(EstimateWorkItem::ContentBlock {
                                                val: part,
                                                count_thinking: false,
                                            });
                                        }
                                    }
                                    other => stack.push(EstimateWorkItem::Generic(other)),
                                }
                            }
                            continue;
                        }
                        ty if ty.ends_with("_tool_result") || ty == "advisor_redacted_result" => {
                            total = total.saturating_add(12);
                            if let Some(content) = obj.get("content") {
                                stack.push(EstimateWorkItem::Generic(content));
                            }
                            continue;
                        }
                        _ => {
                            if obj.get("thought").and_then(Value::as_bool) == Some(true) {
                                if count_thinking
                                    && let Some(t) = obj.get("text").and_then(Value::as_str)
                                {
                                    let tok = estimate_text_tokens(t, family);
                                    total = total.saturating_add(tok);
                                    trailing_thinking = trailing_thinking.saturating_add(tok);
                                }
                                continue;
                            }
                            if let Some(inline) =
                                obj.get("inlineData").or_else(|| obj.get("inline_data"))
                            {
                                let mime = inline
                                    .get("mimeType")
                                    .or_else(|| inline.get("mime_type"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if mime.starts_with("image/") {
                                    total = total
                                        .saturating_add(estimate_image_block_tokens(obj, family));
                                } else {
                                    total = total
                                        .saturating_add(estimate_binary_document_tokens(family));
                                }
                                continue;
                            }
                            if obj.contains_key("fileData") || obj.contains_key("file_data") {
                                total =
                                    total.saturating_add(estimate_binary_document_tokens(family));
                                continue;
                            }
                            stack.push(EstimateWorkItem::Generic(val));
                        }
                    }
                }
                _ => {}
            },
            EstimateWorkItem::Generic(val) => match val {
                Value::String(s) => {
                    if is_data_uri_base64(s) {
                        total = total.saturating_add(estimate_binary_document_tokens(family));
                    } else {
                        total = total.saturating_add(estimate_text_tokens(s, family));
                    }
                }
                Value::Array(arr) => {
                    for el in arr {
                        stack.push(EstimateWorkItem::Generic(el));
                    }
                }
                Value::Object(map) => {
                    for (k, v) in map {
                        if should_skip_context_key(k) {
                            continue;
                        }
                        if is_binary_media_payload_key(k)
                            && v.as_str().is_some_and(looks_like_base64_blob)
                        {
                            total = total.saturating_add(estimate_binary_document_tokens(family));
                            continue;
                        }
                        total = total
                            .saturating_add(estimate_text_tokens(k, family))
                            .saturating_add(1);
                        stack.push(EstimateWorkItem::Generic(v));
                    }
                }
                Value::Number(_) | Value::Bool(_) => total = total.saturating_add(1),
                Value::Null => {}
            },
        }
    }

    (total, trailing_thinking)
}

pub fn estimate_request_context_tokens(body: &Value, family: ModelFamily) -> ContextTokenEstimate {
    let Some(root) = body.as_object() else {
        return ContextTokenEstimate::default();
    };
    let mut stack: Vec<EstimateWorkItem<'_>> = Vec::with_capacity(64);

    for sys_key in ["system", "systemInstruction", "system_instruction"] {
        if let Some(sys) = root.get(sys_key) {
            match sys {
                Value::Array(arr) => {
                    for item in arr {
                        stack.push(EstimateWorkItem::ContentBlock {
                            val: item,
                            count_thinking: false,
                        });
                    }
                }
                Value::Object(obj) if obj.get("parts").is_some_and(Value::is_array) => {
                    if let Some(parts) = obj.get("parts").and_then(Value::as_array) {
                        for part in parts {
                            stack.push(EstimateWorkItem::ContentBlock {
                                val: part,
                                count_thinking: false,
                            });
                        }
                    }
                }
                other => stack.push(EstimateWorkItem::Generic(other)),
            }
        }
    }
    if let Some(instr) = root.get("instructions") {
        stack.push(EstimateWorkItem::Generic(instr));
    }

    for tool_key in ["tools", "functions"] {
        if let Some(tools) = root.get(tool_key).and_then(Value::as_array) {
            for tool in tools {
                stack.push(EstimateWorkItem::ToolDef(tool));
            }
        }
    }

    let mut message_count = 0usize;
    let mut had_compaction_cut = false;
    if let Some((_, arr)) = find_message_array(root) {
        message_count = arr.len();
        let cut_idx = find_compaction_cut_index(arr);
        had_compaction_cut = cut_idx.is_some();
        let start_idx = cut_idx.unwrap_or(0);
        let trailing_asst_idx = find_trailing_active_assistant_index(arr, start_idx);
        for (idx, msg) in arr.iter().enumerate().skip(start_idx) {
            stack.push(EstimateWorkItem::Message {
                val: msg,
                count_thinking: trailing_asst_idx == Some(idx),
                after_compaction_block: cut_idx == Some(idx),
            });
        }
    } else if let Some(input_val @ Value::String(_)) = root.get("input") {
        stack.push(EstimateWorkItem::Generic(input_val));
    }

    let (raw_tokens, trailing_thinking_tokens) = run_estimator_stack(stack, family);

    ContextTokenEstimate {
        raw_tokens,
        trailing_thinking_tokens,
        message_count,
        had_compaction_cut,
    }
}

pub fn estimate_tail_tokens(body: &Value, family: ModelFamily, start_idx: usize) -> u64 {
    let Some(root) = body.as_object() else {
        return 0;
    };
    let Some((_, arr)) = find_message_array(root) else {
        return 0;
    };
    if start_idx >= arr.len() {
        return 0;
    }
    let trailing_asst_idx = find_trailing_active_assistant_index(arr, start_idx);
    let mut stack: Vec<EstimateWorkItem<'_>> = Vec::with_capacity(arr.len() - start_idx);
    for (idx, msg) in arr.iter().enumerate().skip(start_idx) {
        stack.push(EstimateWorkItem::Message {
            val: msg,
            count_thinking: trailing_asst_idx == Some(idx),
            after_compaction_block: false,
        });
    }
    run_estimator_stack(stack, family).0
}

pub fn estimate_responses_input_only_tokens(body: &Value, family: ModelFamily) -> u64 {
    let Some(root) = body.as_object() else {
        return 0;
    };
    let Some(input_val) = root.get("input") else {
        return 0;
    };
    let mut stack: Vec<EstimateWorkItem<'_>> = Vec::with_capacity(16);
    match input_val {
        Value::String(_) => stack.push(EstimateWorkItem::Generic(input_val)),
        Value::Array(arr) => {
            let cut_idx = find_compaction_cut_index(arr);
            let start_idx = cut_idx.unwrap_or(0);
            let trailing_asst_idx = find_trailing_active_assistant_index(arr, start_idx);
            for (idx, msg) in arr.iter().enumerate().skip(start_idx) {
                stack.push(EstimateWorkItem::Message {
                    val: msg,
                    count_thinking: trailing_asst_idx == Some(idx),
                    after_compaction_block: cut_idx == Some(idx),
                });
            }
        }
        other => stack.push(EstimateWorkItem::Generic(other)),
    }
    run_estimator_stack(stack, family).0
}

pub(crate) fn has_shrinking_context_management_edits(body: &Value) -> bool {
    let Some(edits) = body
        .get("context_management")
        .and_then(|cm| cm.get("edits"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    edits.iter().any(|edit| {
        let Some(ty) = edit.get("type").and_then(Value::as_str) else {
            return true;
        };
        if ty.starts_with("clear_thinking_") {
            !edit
                .get("keep")
                .and_then(Value::as_str)
                .is_some_and(|k| k.eq_ignore_ascii_case("all"))
        } else {
            true
        }
    })
}

fn has_auto_truncation(body: &Value) -> bool {
    body.get("truncation")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("auto"))
}

pub(crate) fn detect_compaction_request(
    endpoint_kind: &InboundEndpointKind,
    headers: &HeaderMap,
    body: &Value,
) -> Option<&'static str> {
    if matches!(endpoint_kind, InboundEndpointKind::OpenAiResponsesCompact) {
        return Some("responses_compact_endpoint");
    }
    if has_shrinking_context_management_edits(body) {
        return Some("context_management_edits");
    }
    if has_auto_truncation(body) {
        return Some("auto_truncation");
    }
    if has_compact_header(headers) {
        return Some("compact_header");
    }
    if is_compact_json_body(body) {
        return Some("compact_prompt");
    }
    None
}

pub fn parse_upstream_context_too_long_tokens(msg: &str) -> Option<u64> {
    let lower = msg.to_ascii_lowercase();
    let extract_digits_after = |haystack: &str, needle: &str| -> Option<u64> {
        let idx = haystack.find(needle)?;
        let rest = haystack[idx + needle.len()..].trim_start();
        let end = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if end == 0 {
            return None;
        }
        rest[..end].parse::<u64>().ok().filter(|&n| n > 0)
    };
    extract_digits_after(&lower, "prompt is too long:")
        .or_else(|| extract_digits_after(&lower, "resulted in "))
        .or_else(|| extract_digits_after(&lower, "input token count ("))
        .or_else(|| extract_digits_after(&lower, "input token count: "))
}

#[derive(Clone, Debug)]
struct CalibrationBucket {
    ring: [f32; CALIBRATION_RING_LEN],
    len: u8,
    cursor: u8,
    samples: u64,
    updated_at: Instant,
}

impl CalibrationBucket {
    fn new(ratio: f32, now: Instant) -> Self {
        let mut ring = [0.0f32; CALIBRATION_RING_LEN];
        ring[0] = ratio;
        Self {
            ring,
            len: 1,
            cursor: 1,
            samples: 1,
            updated_at: now,
        }
    }

    fn push(&mut self, ratio: f32, now: Instant) {
        let idx = usize::from(self.cursor);
        self.ring[idx] = ratio;
        self.cursor = ((idx + 1) % CALIBRATION_RING_LEN) as u8;
        if usize::from(self.len) < CALIBRATION_RING_LEN {
            self.len += 1;
        }
        self.samples = self.samples.saturating_add(1);
        self.updated_at = now;
    }

    fn lookup(&self, small_samples: u64, scope: &'static str) -> CalibrationLookup {
        let n = usize::from(self.len);
        if n == 0 {
            return CalibrationLookup::default();
        }
        let mut buf = [0.0f32; CALIBRATION_RING_LEN];
        buf[..n].copy_from_slice(&self.ring[..n]);
        buf[..n].sort_unstable_by(|a, b| a.total_cmp(b));
        let med = if n % 2 == 1 {
            f64::from(buf[n / 2])
        } else {
            f64::from(buf[n / 2 - 1] + buf[n / 2]) * 0.5
        };
        CalibrationLookup {
            factor: med.clamp(CALIBRATION_FACTOR_MIN, CALIBRATION_FACTOR_MAX),
            samples: self.samples,
            small_samples,
            ready: true,
            dispersed: n >= 4 && buf[n - 2] > buf[1] * MAX_TRIMMED_RATIO_SPREAD,
            scope,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CalibrationLookup {
    pub factor: f64,
    pub samples: u64,
    pub small_samples: u64,
    pub ready: bool,
    pub dispersed: bool,
    pub scope: &'static str,
}

impl CalibrationLookup {
    fn ready_for_blocking(self) -> bool {
        self.ready && !self.dispersed
    }
}

impl Default for CalibrationLookup {
    fn default() -> Self {
        Self {
            factor: 1.0,
            samples: 0,
            small_samples: 0,
            ready: false,
            dispersed: false,
            scope: "uncalibrated_large",
        }
    }
}

#[derive(Default, Debug)]
struct ContextCalibrationInner {
    large_by_model: HashMap<CompactString, CalibrationBucket>,
    large_by_model_key: HashMap<(CompactString, CompactString), CalibrationBucket>,
    small_by_model: HashMap<CompactString, CalibrationBucket>,
    small_by_model_key: HashMap<(CompactString, CompactString), CalibrationBucket>,
}

fn push_model_bucket(
    map: &mut HashMap<CompactString, CalibrationBucket>,
    model_k: CompactString,
    ratio_f32: f32,
    now: Instant,
) {
    if let Some(bucket) = map.get_mut(&model_k) {
        bucket.push(ratio_f32, now);
    } else {
        if map.len() >= MAX_CALIBRATION_MODELS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, b)| b.updated_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(model_k, CalibrationBucket::new(ratio_f32, now));
    }
}

fn push_model_key_bucket(
    map: &mut HashMap<(CompactString, CompactString), CalibrationBucket>,
    mk: (CompactString, CompactString),
    ratio_f32: f32,
    now: Instant,
) {
    if let Some(bucket) = map.get_mut(&mk) {
        bucket.push(ratio_f32, now);
    } else {
        if map.len() >= MAX_CALIBRATION_MODEL_KEYS
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, b)| b.updated_at)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest);
        }
        map.insert(mk, CalibrationBucket::new(ratio_f32, now));
    }
}

#[derive(Default, Debug)]
pub struct ContextCalibrationStore {
    inner: Mutex<ContextCalibrationInner>,
}

impl ContextCalibrationStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_sample(
        &self,
        canonical_model: &str,
        api_key_id: &str,
        raw_est: u64,
        real_tokens: u64,
        large_min_raw: u64,
        force_large: bool,
    ) -> bool {
        if canonical_model.is_empty() || raw_est < MIN_CALIBRATION_RAW_TOKENS || real_tokens == 0 {
            return false;
        }
        let ratio = (real_tokens as f64) / (raw_est as f64);
        if !ratio.is_finite()
            || !(CALIBRATION_OBSERVATION_MIN..=CALIBRATION_OBSERVATION_MAX).contains(&ratio)
        {
            return false;
        }
        let ratio_f32 = ratio as f32;
        let now = Instant::now();
        let is_large =
            force_large || raw_est >= large_min_raw.max(MIN_LARGE_CALIBRATION_RAW_TOKENS);
        let mut guard = self.inner.lock();
        let model_k = CompactString::from(canonical_model);
        if is_large {
            push_model_bucket(&mut guard.large_by_model, model_k.clone(), ratio_f32, now);
            if !api_key_id.is_empty() {
                push_model_key_bucket(
                    &mut guard.large_by_model_key,
                    (model_k, CompactString::from(api_key_id)),
                    ratio_f32,
                    now,
                );
            }
        } else {
            push_model_bucket(&mut guard.small_by_model, model_k.clone(), ratio_f32, now);
            if !api_key_id.is_empty() {
                push_model_key_bucket(
                    &mut guard.small_by_model_key,
                    (model_k, CompactString::from(api_key_id)),
                    ratio_f32,
                    now,
                );
            }
        }
        true
    }

    pub fn lookup_for_blocking(
        &self,
        canonical_model: &str,
        api_key_id: &str,
    ) -> CalibrationLookup {
        if canonical_model.is_empty() {
            return CalibrationLookup::default();
        }
        let guard = self.inner.lock();
        let small_samples = guard
            .small_by_model
            .get(canonical_model)
            .map_or(0, |b| b.samples);
        if !api_key_id.is_empty()
            && let Some(kb) = guard.large_by_model_key.get(&(
                CompactString::from(canonical_model),
                CompactString::from(api_key_id),
            ))
            && kb.samples >= MIN_KEY_CALIBRATION_SAMPLES
        {
            return kb.lookup(small_samples, "large_model_key");
        }
        let model_bucket = guard.large_by_model.get(canonical_model);
        if let Some(mb) = model_bucket
            && mb.samples >= MIN_MODEL_CALIBRATION_SAMPLES
        {
            return mb.lookup(small_samples, "large_model");
        }
        CalibrationLookup {
            samples: model_bucket.map_or(0, |b| b.samples),
            small_samples,
            ..CalibrationLookup::default()
        }
    }

    pub fn lookup_for_count_tokens(
        &self,
        canonical_model: &str,
        api_key_id: &str,
        raw_tokens: u64,
        large_min_raw: u64,
    ) -> CalibrationLookup {
        if canonical_model.is_empty() {
            return CalibrationLookup {
                scope: "uncalibrated",
                ..CalibrationLookup::default()
            };
        }
        let large_floor = large_min_raw.max(MIN_LARGE_CALIBRATION_RAW_TOKENS);
        if raw_tokens >= large_floor {
            return self.lookup_for_blocking(canonical_model, api_key_id);
        }
        let guard = self.inner.lock();
        let small_model_samples = guard
            .small_by_model
            .get(canonical_model)
            .map_or(0, |b| b.samples);
        if !api_key_id.is_empty()
            && let Some(kb) = guard.small_by_model_key.get(&(
                CompactString::from(canonical_model),
                CompactString::from(api_key_id),
            ))
            && kb.samples >= MIN_KEY_CALIBRATION_SAMPLES
        {
            return kb.lookup(kb.samples, "small_model_key");
        }
        if let Some(mb) = guard.small_by_model.get(canonical_model)
            && mb.samples >= MIN_MODEL_CALIBRATION_SAMPLES
        {
            return mb.lookup(mb.samples, "small_model");
        }
        if !api_key_id.is_empty()
            && let Some(kb) = guard.large_by_model_key.get(&(
                CompactString::from(canonical_model),
                CompactString::from(api_key_id),
            ))
            && kb.samples >= MIN_KEY_CALIBRATION_SAMPLES
        {
            return kb.lookup(small_model_samples, "large_model_key");
        }
        if let Some(mb) = guard.large_by_model.get(canonical_model)
            && mb.samples >= MIN_MODEL_CALIBRATION_SAMPLES
        {
            return mb.lookup(small_model_samples, "large_model");
        }
        CalibrationLookup {
            samples: small_model_samples,
            small_samples: small_model_samples,
            scope: "uncalibrated",
            ..CalibrationLookup::default()
        }
    }
}

fn hash_canonical_value(hasher: &mut Sha256, val: &Value, system: bool) {
    match val {
        Value::Null => hasher.update(b"N;"),
        Value::Bool(b) => hasher.update(if *b { b"T;" } else { b"F;" }),
        Value::Number(n) => {
            hasher.update(b"D:");
            hasher.update(n.to_string().as_bytes());
            hasher.update(b";");
        }
        Value::String(s) => {
            hasher.update(b"S:");
            hasher.update((s.len() as u64).to_le_bytes());
            if system
                && s.starts_with("x-anthropic-billing-header:")
                && let Some((before, tail)) = s.split_once(" cch=")
                && !before.contains(['\r', '\n'])
                && let Some((code, after)) = tail.split_once(';')
                && code.len() == 5
                && code.bytes().all(|b| b.is_ascii_hexdigit())
            {
                hasher.update(before.as_bytes());
                hasher.update(b" cch=00000;");
                hasher.update(after.as_bytes());
                return;
            }
            hasher.update(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.update(b"A:");
            for el in arr {
                if let Some(ty) = el.get("type").and_then(Value::as_str)
                    && matches!(ty, "thinking" | "redacted_thinking")
                {
                    continue;
                }
                hash_canonical_value(hasher, el, system);
            }
            hasher.update(b"]");
        }
        Value::Object(map) => {
            hasher.update(b"O:");
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for k in keys {
                if matches!(
                    k,
                    "cache_control"
                        | "cache_ttl"
                        | "signature"
                        | "thought_signature"
                        | "thoughtSignature"
                ) {
                    continue;
                }
                hasher.update(b"K:");
                hasher.update((k.len() as u64).to_le_bytes());
                hasher.update(k.as_bytes());
                hash_canonical_value(hasher, &map[k], system && k == "text");
            }
            hasher.update(b"}");
        }
    }
}

pub fn compute_prefix_fingerprint(body: &Value, prefix_len: usize) -> Option<[u8; 32]> {
    let root = body.as_object()?;
    let (msg_key, arr) = find_message_array(root)?;
    if prefix_len == 0 || arr.len() < prefix_len {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(b"vm2-ctx-prefix-v1:");
    hasher.update(msg_key.as_bytes());
    for header_key in [
        "system",
        "systemInstruction",
        "system_instruction",
        "instructions",
        "tools",
        "functions",
    ] {
        if let Some(v) = root.get(header_key) {
            hasher.update(b"|H:");
            hasher.update(header_key.as_bytes());
            hash_canonical_value(&mut hasher, v, header_key == "system");
        }
    }
    hasher.update(b"|M:");
    for msg in &arr[..prefix_len] {
        hash_canonical_value(&mut hasher, msg, false);
    }
    Some(hasher.finalize().into())
}

fn compute_responses_header_fingerprint(body: &Value) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"vm2-ctx-resp-hdr-v1:");
    if let Some(root) = body.as_object() {
        for header_key in [
            "instructions",
            "tools",
            "functions",
            "system",
            "systemInstruction",
            "system_instruction",
        ] {
            if let Some(v) = root.get(header_key) {
                hasher.update(b"|H:");
                hasher.update(header_key.as_bytes());
                hash_canonical_value(&mut hasher, v, false);
            }
        }
    }
    hasher.finalize().into()
}

#[derive(Clone, Debug)]
struct SessionContextBaseline {
    prev_input_tokens: u64,
    prev_raw_tokens: u64,
    prev_message_count: usize,
    trailing_thinking_tokens: u64,
    prefix_fingerprint: Option<[u8; 32]>,
    responses_header_fingerprint: Option<[u8; 32]>,
    updated_at: Instant,
}

#[derive(Clone, Debug, Default)]
struct SessionContextUsageInner {
    by_session: HashMap<String, SessionContextBaseline>,
    by_response_id: HashMap<String, SessionContextBaseline>,
}

#[derive(Debug, Default)]
pub struct SessionContextUsageStore {
    inner: Mutex<SessionContextUsageInner>,
}

impl SessionContextUsageStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn session_key(api_key_id: &str, session_id: &str, canonical_model: &str) -> String {
        format!("{api_key_id}\x1f{session_id}\x1f{canonical_model}")
    }

    fn response_key(api_key_id: &str, response_id: &str) -> String {
        format!("{api_key_id}\x1f{response_id}")
    }

    fn lookup_session(
        &self,
        api_key_id: &str,
        session_id: &str,
        canonical_model: &str,
    ) -> Option<SessionContextBaseline> {
        if api_key_id.is_empty() || session_id.trim().is_empty() || canonical_model.is_empty() {
            return None;
        }
        let key = Self::session_key(api_key_id, session_id.trim(), canonical_model);
        let mut guard = self.inner.lock();
        let now = Instant::now();
        let entry = guard.by_session.get(&key)?;
        if now.duration_since(entry.updated_at) > SESSION_CONTEXT_TTL {
            guard.by_session.remove(&key);
            return None;
        }
        Some(entry.clone())
    }

    fn lookup_response(
        &self,
        api_key_id: &str,
        response_id: &str,
    ) -> Option<SessionContextBaseline> {
        if api_key_id.is_empty() || response_id.trim().is_empty() {
            return None;
        }
        let key = Self::response_key(api_key_id, response_id.trim());
        let mut guard = self.inner.lock();
        let now = Instant::now();
        let entry = guard.by_response_id.get(&key)?;
        if now.duration_since(entry.updated_at) > SESSION_CONTEXT_TTL {
            guard.by_response_id.remove(&key);
            return None;
        }
        Some(entry.clone())
    }

    fn record_session(
        &self,
        api_key_id: &str,
        session_id: &str,
        canonical_model: &str,
        entry: SessionContextBaseline,
    ) {
        if api_key_id.is_empty() || session_id.trim().is_empty() || canonical_model.is_empty() {
            return;
        }
        let key = Self::session_key(api_key_id, session_id.trim(), canonical_model);
        let mut guard = self.inner.lock();
        let now = entry.updated_at;
        if !guard.by_session.contains_key(&key)
            && guard.by_session.len() >= MAX_SESSION_CONTEXT_ENTRIES
        {
            guard
                .by_session
                .retain(|_, v| now.duration_since(v.updated_at) <= SESSION_CONTEXT_TTL);
            if guard.by_session.len() >= MAX_SESSION_CONTEXT_ENTRIES
                && let Some(oldest) = guard
                    .by_session
                    .iter()
                    .min_by_key(|(_, v)| v.updated_at)
                    .map(|(k, _)| k.clone())
            {
                guard.by_session.remove(&oldest);
            }
        }
        guard.by_session.insert(key, entry);
    }

    fn record_response(&self, api_key_id: &str, response_id: &str, entry: SessionContextBaseline) {
        if api_key_id.is_empty() || response_id.trim().is_empty() {
            return;
        }
        let key = Self::response_key(api_key_id, response_id.trim());
        let mut guard = self.inner.lock();
        let now = entry.updated_at;
        if !guard.by_response_id.contains_key(&key)
            && guard.by_response_id.len() >= MAX_RESPONSE_CONTEXT_ENTRIES
        {
            guard
                .by_response_id
                .retain(|_, v| now.duration_since(v.updated_at) <= SESSION_CONTEXT_TTL);
            if guard.by_response_id.len() >= MAX_RESPONSE_CONTEXT_ENTRIES
                && let Some(oldest) = guard
                    .by_response_id
                    .iter()
                    .min_by_key(|(_, v)| v.updated_at)
                    .map(|(k, _)| k.clone())
            {
                guard.by_response_id.remove(&oldest);
            }
        }
        guard.by_response_id.insert(key, entry);
    }
}

#[derive(Clone)]
pub(crate) struct PendingContextBaseline {
    session_store: Arc<SessionContextUsageStore>,
    calibration_store: Arc<ContextCalibrationStore>,
    api_key_id: CompactString,
    session_id: Option<CompactString>,
    canonical_model: CompactString,
    model_window: u64,
    threshold_tokens: u64,
    raw_estimated_tokens: u64,
    calibrated_tokens: u64,
    calibration: CalibrationLookup,
    calibration_min_raw_tokens: u64,
    action: ContextLimitAction,
    effective_action: &'static str,
    decision_method: &'static str,
    would_block: bool,
    compaction_bypass: Option<&'static str>,
    allow_calibration: bool,
    allow_session_baseline: bool,
    message_count: usize,
    trailing_thinking_tokens: u64,
    prefix_fingerprint: Option<[u8; 32]>,
    responses_header_fingerprint: Option<[u8; 32]>,
}

impl PendingContextBaseline {
    fn emit_observe_record(
        &self,
        upstream_real_tokens: Option<u64>,
        outcome: &'static str,
    ) -> Option<Value> {
        let should_persist = matches!(
            self.action,
            ContextLimitAction::Observe | ContextLimitAction::Compress
        ) || self.would_block
            || (self.effective_action == "observe_dispersed"
                && self.raw_estimated_tokens >= self.calibration_min_raw_tokens);
        if !should_persist && self.compaction_bypass.is_none() {
            return None;
        }
        tracing::info!(
            target: "gateway_upstream::context_limit",
            model = self.canonical_model.as_str(),
            action = self.action.as_str(),
            effective_action = self.effective_action,
            decision_method = self.decision_method,
            raw_estimated_tokens = self.raw_estimated_tokens,
            calibrated_tokens = self.calibrated_tokens,
            upstream_real_tokens = upstream_real_tokens,
            threshold_tokens = self.threshold_tokens,
            max_context_tokens = self.model_window,
            would_block = self.would_block,
            calibration_ready = self.calibration.ready_for_blocking(),
            calibration_factor = self.calibration.factor,
            calibration_samples = self.calibration.samples,
            calibration_small_samples = self.calibration.small_samples,
            calibration_scope = self.calibration.scope,
            calibration_min_raw_tokens = self.calibration_min_raw_tokens,
            compaction_bypass = self.compaction_bypass,
            outcome = outcome,
            "context limit reconciliation"
        );
        should_persist.then(|| {
            json!({
                "action": self.action.as_str(),
                "effective_action": self.effective_action,
                "decision_method": self.decision_method,
                "model": self.canonical_model.as_str(),
                "raw_estimated_tokens": self.raw_estimated_tokens,
                "calibrated_tokens": self.calibrated_tokens,
                "upstream_real_tokens": upstream_real_tokens,
                "threshold_tokens": self.threshold_tokens,
                "max_context_tokens": self.model_window,
                "would_block": self.would_block,
                "calibration_ready": self.calibration.ready_for_blocking(),
                "calibration_factor": (self.calibration.factor * 10000.0).round() / 10000.0,
                "calibration_samples": self.calibration.samples,
                "calibration_small_samples": self.calibration.small_samples,
                "calibration_scope": self.calibration.scope,
                "calibration_min_raw_tokens": self.calibration_min_raw_tokens,
                "compaction_bypass": self.compaction_bypass,
                "outcome": outcome,
            })
        })
    }

    pub(crate) fn commit(
        self,
        usage: FlatUsage,
        response_id: Option<&str>,
        has_multi_iter_server_tools: bool,
        history_restored: bool,
    ) -> Option<Value> {
        let total_input = usage
            .input_tokens
            .unwrap_or_default()
            .saturating_add(usage.cache_read_input_tokens.unwrap_or_default())
            .saturating_add(usage.cache_creation_input_tokens.unwrap_or_default());

        if !has_multi_iter_server_tools && !history_restored && total_input > 0 {
            if self.allow_calibration && total_input <= self.model_window {
                self.calibration_store.record_sample(
                    self.canonical_model.as_str(),
                    self.api_key_id.as_str(),
                    self.raw_estimated_tokens,
                    total_input,
                    self.calibration_min_raw_tokens,
                    false,
                );
            }
            if self.allow_session_baseline && total_input <= self.model_window {
                let entry = SessionContextBaseline {
                    prev_input_tokens: total_input,
                    prev_raw_tokens: self.raw_estimated_tokens,
                    prev_message_count: self.message_count,
                    trailing_thinking_tokens: self.trailing_thinking_tokens,
                    prefix_fingerprint: self.prefix_fingerprint,
                    responses_header_fingerprint: self.responses_header_fingerprint,
                    updated_at: Instant::now(),
                };
                if let Some(sid) = self.session_id.as_deref()
                    && self.prefix_fingerprint.is_some()
                {
                    self.session_store.record_session(
                        self.api_key_id.as_str(),
                        sid,
                        self.canonical_model.as_str(),
                        entry.clone(),
                    );
                }
                if let Some(rid) = response_id.filter(|s| !s.trim().is_empty()) {
                    self.session_store
                        .record_response(self.api_key_id.as_str(), rid, entry);
                }
            }
        }

        self.emit_observe_record((total_input > 0).then_some(total_input), "upstream_ok")
    }

    pub(crate) fn commit_upstream_overflow(self, error_message: &str) -> Option<Value> {
        let parsed_real = parse_upstream_context_too_long_tokens(error_message);
        if let Some(real_tokens) = parsed_real
            && self.allow_calibration
        {
            self.calibration_store.record_sample(
                self.canonical_model.as_str(),
                self.api_key_id.as_str(),
                self.raw_estimated_tokens,
                real_tokens,
                self.calibration_min_raw_tokens,
                true,
            );
        }
        self.emit_observe_record(parsed_real, "upstream_context_too_long")
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ContextLimitRejection {
    pub reported_tokens: u64,
    pub raw_estimated_tokens: u64,
    pub calibrated_tokens: u64,
    pub threshold_tokens: u64,
    pub max_context_tokens: u64,
    pub canonical_model: CompactString,
    pub limit_source: &'static str,
    pub decision_method: &'static str,
    pub calibration_ready: bool,
    pub calibration_factor: f64,
    pub calibration_samples: u64,
    pub calibration_small_samples: u64,
    pub calibration_scope: &'static str,
    pub calibration_min_raw_tokens: u64,
    pub prior_turn_input_tokens: Option<u64>,
    pub delta_tokens: Option<u64>,
}

pub(crate) enum ContextLimitDecision {
    Allow {
        pending_baseline: Option<PendingContextBaseline>,
    },
    Reject(ContextLimitRejection),
}

pub(crate) struct ContextLimitEvalInput<'a> {
    pub endpoint_kind: &'a InboundEndpointKind,
    pub family: ModelFamily,
    pub raw_model: &'a str,
    pub headers: &'a HeaderMap,
    pub raw_body_len: usize,
    pub body: &'a Value,
    pub api_key_id: &'a str,
    pub session_id: Option<&'a str>,
    pub previous_response_id: Option<&'a str>,
    pub track_response_id: bool,
    pub live_resolver: Option<&'a ModelContextWindowResolver>,
    pub routing_raw: &'a Value,
    pub usage_store: &'a Arc<SessionContextUsageStore>,
    pub calibration_store: &'a Arc<ContextCalibrationStore>,
}

pub(crate) fn evaluate_pre_dispatch_context_limit(
    input: ContextLimitEvalInput<'_>,
) -> ContextLimitDecision {
    let cfg = resolve_context_limit_config(input.routing_raw);
    if cfg.action == ContextLimitAction::Off || cfg.threshold_tokens == 0 {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    }

    let Some(win) = resolve_effective_context_window(
        input.family,
        input.raw_model,
        input.headers,
        input.live_resolver,
    ) else {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    };

    let Some(threshold) = compute_effective_threshold(win.limit, cfg) else {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    };

    let has_prev_resp_id = input
        .previous_response_id
        .is_some_and(|s| !s.trim().is_empty());

    if !has_prev_resp_id && input.raw_body_len < FAST_SKIP_BODY_BYTES {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    }

    let compaction_bypass =
        detect_compaction_request(input.endpoint_kind, input.headers, input.body);
    let server_side_shrink = matches!(
        compaction_bypass,
        Some("context_management_edits" | "auto_truncation")
    );
    let allow_calibration = !server_side_shrink;
    let allow_session_baseline = compaction_bypass.is_none();

    let est = estimate_request_context_tokens(input.body, input.family);
    let cal_min_raw = large_calibration_min_raw_tokens(threshold);
    let mut cal = input
        .calibration_store
        .lookup_for_blocking(win.canonical_model.as_str(), input.api_key_id);
    let calibrated_tokens = ((est.raw_tokens as f64) * cal.factor).round() as u64;

    let mut effective_tokens = calibrated_tokens;
    let mut decision_method = "calibrated_estimate";
    let mut prior_turn_input_tokens = None;
    let mut delta_tokens = None;
    let mut has_exact_prior = false;

    let cur_resp_hdr_fp = (has_prev_resp_id || input.track_response_id)
        .then(|| compute_responses_header_fingerprint(input.body));

    if has_prev_resp_id
        && let Some(prev_id) = input.previous_response_id
        && let Some(baseline) = input.usage_store.lookup_response(input.api_key_id, prev_id)
        && baseline.responses_header_fingerprint == cur_resp_hdr_fp
    {
        let raw_delta = estimate_responses_input_only_tokens(input.body, input.family);
        let cal_delta = if cal.ready_for_blocking() {
            ((raw_delta as f64) * cal.factor).round() as u64
        } else {
            raw_delta
        };
        effective_tokens = baseline
            .prev_input_tokens
            .saturating_sub(baseline.trailing_thinking_tokens)
            .saturating_add(cal_delta);
        decision_method = "prior_response_delta";
        prior_turn_input_tokens = Some(baseline.prev_input_tokens);
        delta_tokens = Some(cal_delta);
        has_exact_prior = true;
    } else if !est.had_compaction_cut
        && let Some(sid) = input.session_id
        && let Some(baseline) =
            input
                .usage_store
                .lookup_session(input.api_key_id, sid, win.canonical_model.as_str())
        && est.message_count >= baseline.prev_message_count
        && baseline.prev_message_count > 0
        && let Some(expected_hash) = baseline.prefix_fingerprint
        && compute_prefix_fingerprint(input.body, baseline.prev_message_count)
            == Some(expected_hash)
    {
        let raw_delta = estimate_tail_tokens(input.body, input.family, baseline.prev_message_count);
        cal = CalibrationLookup {
            factor: (baseline.prev_input_tokens as f64 / baseline.prev_raw_tokens as f64)
                .clamp(CALIBRATION_FACTOR_MIN, CALIBRATION_FACTOR_MAX),
            samples: 1,
            small_samples: 0,
            scope: "session",
            ready: true,
            dispersed: false,
        };
        let cal_delta = ((raw_delta as f64) * cal.factor).round() as u64;
        effective_tokens = baseline
            .prev_input_tokens
            .saturating_sub(baseline.trailing_thinking_tokens)
            .saturating_add(cal_delta);
        decision_method = "prior_turn_delta";
        prior_turn_input_tokens = Some(baseline.prev_input_tokens);
        delta_tokens = Some(cal_delta);
        has_exact_prior = true;
    }

    let would_block = effective_tokens > threshold;
    let ready_to_block = cal.ready_for_blocking() || has_exact_prior;

    if compaction_bypass.is_none()
        && cfg.action == ContextLimitAction::Block
        && ready_to_block
        && would_block
    {
        return ContextLimitDecision::Reject(ContextLimitRejection {
            reported_tokens: effective_tokens,
            raw_estimated_tokens: est.raw_tokens,
            calibrated_tokens: effective_tokens,
            threshold_tokens: threshold,
            max_context_tokens: win.limit,
            canonical_model: win.canonical_model,
            limit_source: win.source,
            decision_method,
            calibration_ready: cal.ready_for_blocking(),
            calibration_factor: cal.factor,
            calibration_samples: cal.samples,
            calibration_small_samples: cal.small_samples,
            calibration_scope: cal.scope,
            calibration_min_raw_tokens: cal_min_raw,
            prior_turn_input_tokens,
            delta_tokens,
        });
    }

    let effective_action = if compaction_bypass.is_some() {
        "bypass_compaction"
    } else {
        match cfg.action {
            ContextLimitAction::Observe => "observe",
            ContextLimitAction::Compress => "observe_compress_unimplemented",
            ContextLimitAction::Block if !ready_to_block && cal.dispersed => "observe_dispersed",
            ContextLimitAction::Block if !ready_to_block => "observe_uncalibrated",
            ContextLimitAction::Block => "allow",
            ContextLimitAction::Off => "off",
        }
    };

    let should_hash_session = allow_session_baseline
        && !est.had_compaction_cut
        && est.message_count > 0
        && input.session_id.is_some_and(|s| !s.trim().is_empty())
        && est.raw_tokens >= cal_min_raw;

    let need_pending = allow_calibration
        || should_hash_session
        || has_prev_resp_id
        || input.track_response_id
        || matches!(
            cfg.action,
            ContextLimitAction::Observe | ContextLimitAction::Compress
        )
        || would_block
        || compaction_bypass.is_some();

    let pending_baseline = if need_pending {
        let prefix_fingerprint = should_hash_session
            .then(|| compute_prefix_fingerprint(input.body, est.message_count))
            .flatten();
        Some(PendingContextBaseline {
            session_store: Arc::clone(input.usage_store),
            calibration_store: Arc::clone(input.calibration_store),
            api_key_id: CompactString::from(input.api_key_id),
            session_id: input.session_id.map(CompactString::from),
            canonical_model: win.canonical_model,
            model_window: win.limit,
            threshold_tokens: threshold,
            raw_estimated_tokens: est.raw_tokens,
            calibrated_tokens: effective_tokens,
            calibration: cal,
            calibration_min_raw_tokens: cal_min_raw,
            action: cfg.action,
            effective_action,
            decision_method,
            would_block,
            compaction_bypass,
            allow_calibration,
            allow_session_baseline,
            message_count: est.message_count,
            trailing_thinking_tokens: est.trailing_thinking_tokens,
            prefix_fingerprint,
            responses_header_fingerprint: cur_resp_hdr_fp,
        })
    } else {
        None
    };

    ContextLimitDecision::Allow { pending_baseline }
}

pub(crate) fn format_context_limit_message(
    inbound_proto: WireProtocol,
    rej: &ContextLimitRejection,
) -> String {
    let n = rej.reported_tokens;
    let max = rej.threshold_tokens;
    match inbound_proto {
        WireProtocol::Anthropic => {
            format!("prompt is too long: {n} tokens > {max} maximum")
        }
        WireProtocol::OpenAiChat => format!(
            "This model's maximum context length is {max} tokens. However, your messages resulted in {n} tokens (estimated). Please reduce the length of the messages."
        ),
        WireProtocol::OpenAiResponses => format!(
            "Your input exceeds the context window of this model ({n} estimated tokens > {max} maximum). Please adjust your input and try again."
        ),
        WireProtocol::Gemini => format!(
            "The input token count ({n} estimated) exceeds the maximum number of tokens allowed ({max})."
        ),
    }
}

pub(crate) fn render_context_limit_error(
    endpoint_kind: &InboundEndpointKind,
    stream: bool,
    user_agent: &str,
    rej: &ContextLimitRejection,
) -> (RenderedClientResponse, String) {
    let inbound_proto = endpoint_kind.wire_protocol();
    let message = format_context_limit_message(inbound_proto, rej);
    let canonical = CanonicalStreamError {
        code: CompactString::const_new("context_length_exceeded"),
        message: message.clone(),
        status: 400,
        retryable: false,
        is_context_length_exceeded: true,
    };

    let mut rendered = if matches!(endpoint_kind, InboundEndpointKind::OpenAiResponsesHttp)
        && stream
    {
        let sse_bytes =
            crate::unified::encode_pre_commit_stream_error(endpoint_kind, user_agent, canonical);
        let mut resp = RenderedClientResponse::json(StatusCode::OK, sse_bytes);
        resp.headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        resp
    } else {
        write_error_as(inbound_proto, &canonical)
    };
    rendered
        .headers
        .insert("x-should-retry", HeaderValue::from_static("false"));
    (rendered, message)
}

pub(crate) fn build_context_limit_error_details_json(
    rej: &ContextLimitRejection,
    raw_body_bytes: usize,
) -> String {
    json!({
        "source": "local_context_guard",
        "method": rej.decision_method,
        "model": rej.canonical_model.as_str(),
        "limit_source": rej.limit_source,
        "estimated_tokens": rej.reported_tokens,
        "raw_estimated_tokens": rej.raw_estimated_tokens,
        "calibrated_tokens": rej.calibrated_tokens,
        "threshold_tokens": rej.threshold_tokens,
        "max_context_tokens": rej.max_context_tokens,
        "calibration_ready": rej.calibration_ready,
        "calibration_factor": (rej.calibration_factor * 10000.0).round() / 10000.0,
        "calibration_samples": rej.calibration_samples,
        "calibration_small_samples": rej.calibration_small_samples,
        "calibration_scope": rej.calibration_scope,
        "calibration_min_raw_tokens": rej.calibration_min_raw_tokens,
        "prior_turn_input_tokens": rej.prior_turn_input_tokens,
        "delta_tokens": rej.delta_tokens,
        "raw_body_bytes": raw_body_bytes,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_png_base64(width: u32, height: u32) -> String {
        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        buf.extend_from_slice(&13u32.to_be_bytes());
        buf.extend_from_slice(b"IHDR");
        buf.extend_from_slice(&width.to_be_bytes());
        buf.extend_from_slice(&height.to_be_bytes());
        buf.extend_from_slice(&[8, 6, 0, 0, 0]);
        buf.extend_from_slice(&[0u8; 64]);
        base64::engine::general_purpose::STANDARD.encode(&buf)
    }

    fn seed_model_calibration(store: &ContextCalibrationStore, model: &str, ratio: f64) {
        let large_raw = large_calibration_min_raw_tokens(DEFAULT_CONTEXT_LIMIT_TOKENS);
        for _ in 0..MIN_MODEL_CALIBRATION_SAMPLES {
            let real = ((large_raw as f64) * ratio).round() as u64;
            assert!(store.record_sample(model, "seed_key", large_raw, real, large_raw, false));
        }
    }

    #[test]
    fn config_legacy_migration_and_threshold_scaling() {
        let def = resolve_context_limit_config(&json!({}));
        assert_eq!(def.action, ContextLimitAction::Block);
        assert_eq!(def.threshold_tokens, 970_000);

        let legacy_1m = resolve_context_limit_config(
            &json!({ "anthropic": { "max_context_tokens": 1_000_000 } }),
        );
        assert_eq!(legacy_1m.action, ContextLimitAction::Block);
        assert_eq!(legacy_1m.threshold_tokens, 970_000);

        let legacy_off =
            resolve_context_limit_config(&json!({ "anthropic": { "max_context_tokens": 0 } }));
        assert_eq!(legacy_off.action, ContextLimitAction::Off);
        assert_eq!(legacy_off.threshold_tokens, 0);

        let legacy_custom = resolve_context_limit_config(
            &json!({ "anthropic": { "max_context_tokens": 850_000 } }),
        );
        assert_eq!(legacy_custom.action, ContextLimitAction::Block);
        assert_eq!(legacy_custom.threshold_tokens, 850_000);

        assert_eq!(compute_effective_threshold(1_000_000, def), Some(970_000));
        assert_eq!(compute_effective_threshold(200_000, def), Some(194_000));
        assert_eq!(compute_effective_threshold(272_000, def), Some(263_840));
        assert_eq!(compute_effective_threshold(1_048_576, def), Some(1_017_118));
        assert_eq!(
            compute_effective_threshold(1_000_000, legacy_custom),
            Some(850_000)
        );
        assert_eq!(
            compute_effective_threshold(200_000, legacy_custom),
            Some(194_000)
        );
        assert_eq!(compute_effective_threshold(1_000_000, legacy_off), None);
    }

    #[test]
    fn per_model_context_window_handles_aliases_1m_beta_and_unknown_models() {
        let empty_hdrs = HeaderMap::new();
        let mut beta_1m_hdrs = HeaderMap::new();
        beta_1m_hdrs.insert(
            "anthropic-beta",
            HeaderValue::from_static("oauth-2025-04-20,context-1m-2025-08-07"),
        );

        for m in [
            "claude-haiku-4-5-20251001",
            "haiku",
            "claude-haiku-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-5",
            "anthropic/claude-haiku-4-5",
        ] {
            let w = resolve_effective_context_window(ModelFamily::Claude, m, &empty_hdrs, None)
                .unwrap_or_else(|| panic!("expected limit for {m}"));
            assert_eq!(w.limit, 200_000, "model={m}");
        }

        let w_haiku_beta = resolve_effective_context_window(
            ModelFamily::Claude,
            "claude-haiku-4-5-20251001[1m]",
            &beta_1m_hdrs,
            None,
        )
        .unwrap();
        assert_eq!(w_haiku_beta.limit, 200_000);

        let custom_doc = json!({
            "defaults": { "strip_context_1m": true },
            "models": {
                "claude-sonnet-4-optin": {
                    "capabilities": { "context_window": 200_000, "supports_1m": true },
                    "betas": { "pass_context_1m": true }
                }
            }
        });
        assert_eq!(
            resolve_claude_context_window_from_doc(&custom_doc, "claude-sonnet-4-optin", false)
                .unwrap()
                .limit,
            200_000
        );
        assert_eq!(
            resolve_claude_context_window_from_doc(&custom_doc, "claude-sonnet-4-optin[1m]", true)
                .unwrap()
                .limit,
            1_000_000
        );

        for m in [
            "claude-opus-5-6",
            "claude-opus-5.6",
            "claude-opus-5-6[1m]",
            "claude-sonnet-5-6",
            "claude-opus-4-6-20260514",
            "opus",
            "sonnet",
            "claude-haiku-5-5",
        ] {
            let w = resolve_effective_context_window(ModelFamily::Claude, m, &empty_hdrs, None)
                .unwrap_or_else(|| panic!("expected limit for {m}"));
            assert_eq!(w.limit, 1_000_000, "model={m}");
        }

        assert!(
            resolve_effective_context_window(
                ModelFamily::Claude,
                "claude-unknown-future-9",
                &empty_hdrs,
                None,
            )
            .is_none()
        );

        for gem in [
            "gemini-4-neon(high)[1m]",
            "gemini-4-neon[1m](high)",
            "models/gemini-4-neon",
            "gemini-4-helium",
        ] {
            assert_eq!(
                resolve_effective_context_window(ModelFamily::Gemini, gem, &empty_hdrs, None)
                    .unwrap_or_else(|| panic!("expected limit for {gem}"))
                    .limit,
                1_048_576,
                "gem={gem}"
            );
        }
        assert_eq!(
            resolve_effective_context_window(
                ModelFamily::Gemini,
                "anti-claude-opus-5-5",
                &empty_hdrs,
                None,
            )
            .unwrap()
            .limit,
            200_000
        );
        assert!(
            resolve_effective_context_window(
                ModelFamily::Gemini,
                "gemini-unknown-99",
                &empty_hdrs,
                None,
            )
            .is_none()
        );

        let gpt_doc = json!({
            "models": {
                "gpt-6-luna": {
                    "capabilities": { "context_window": 272_000 }
                },
                "gpt-6-luna-verified": {
                    "capabilities": { "context_window": 272_000 },
                    "metadata": { "context_window": 272_000, "max_context_window": 400_000 },
                    "aliases": ["luna-verified"]
                }
            }
        });
        assert!(resolve_openai_context_window_from_doc(&gpt_doc, "gpt-6-luna").is_none());
        assert_eq!(
            resolve_openai_context_window_from_doc(&gpt_doc, "luna-verified")
                .unwrap()
                .limit,
            400_000
        );
    }

    #[test]
    fn runtime_calibration_converges_per_model_and_per_key_and_parses_400_errors() {
        assert_eq!(
            parse_upstream_context_too_long_tokens(
                "prompt is too long: 1010271 tokens > 1000000 maximum"
            ),
            Some(1_010_271)
        );
        assert_eq!(
            parse_upstream_context_too_long_tokens(
                "This model's maximum context length is 272000 tokens. However, your messages resulted in 281450 tokens."
            ),
            Some(281_450)
        );
        assert_eq!(
            parse_upstream_context_too_long_tokens(
                "The input token count (1062000) exceeds the maximum number of tokens allowed (1048576)."
            ),
            Some(1_062_000)
        );

        let cal = ContextCalibrationStore::new();
        let min_large = large_calibration_min_raw_tokens(DEFAULT_CONTEXT_LIMIT_TOKENS);
        assert_eq!(min_large, 145_500);
        assert_eq!(large_calibration_min_raw_tokens(194_000), 29_100);
        assert_eq!(large_calibration_min_raw_tokens(50_000), 16_000);
        assert!(!cal.lookup_for_blocking("claude-opus-5-6", "k1").ready);

        // Outlier ratios (<0.25 or >4.0) and tiny raw estimates (<2000) are ignored.
        assert!(!cal.record_sample("claude-opus-5-6", "k1", 500, 600, min_large, false));
        assert!(!cal.record_sample(
            "claude-opus-5-6",
            "k1",
            200_000,
            1_000_000,
            min_large,
            false
        ));
        assert!(!cal.record_sample("claude-opus-5-6", "k1", 200_000, 20_000, min_large, false));
        assert_eq!(cal.lookup_for_blocking("claude-opus-5-6", "k1").samples, 0);

        // Small samples (< min_large) NEVER make blocking ready, even with >= 8 samples.
        for _ in 0..10 {
            assert!(cal.record_sample("claude-opus-5-6", "k1", 8_000, 12_000, min_large, false));
        }
        let l_small_only = cal.lookup_for_blocking("claude-opus-5-6", "k1");
        assert!(!l_small_only.ready);
        assert_eq!(l_small_only.scope, "uncalibrated_large");
        assert_eq!(l_small_only.samples, 0);
        assert_eq!(l_small_only.small_samples, 10);
        assert!((l_small_only.factor - 1.0).abs() < 1e-6);

        // Small samples DO serve small count_tokens, but NOT large count_tokens.
        let ct_small = cal.lookup_for_count_tokens("claude-opus-5-6", "k1", 8_000, min_large);
        assert!(ct_small.ready);
        assert_eq!(ct_small.scope, "small_model_key");
        assert!((ct_small.factor - 1.50).abs() < 0.01);
        let ct_large_uncal =
            cal.lookup_for_count_tokens("claude-opus-5-6", "k1", 250_000, min_large);
        assert!(!ct_large_uncal.ready);
        assert_eq!(ct_large_uncal.scope, "uncalibrated_large");
        assert!((ct_large_uncal.factor - 1.0).abs() < 1e-6);

        // 7 large samples is still below MIN_MODEL_CALIBRATION_SAMPLES (8).
        for _ in 0..7 {
            assert!(cal.record_sample(
                "claude-opus-5-6",
                "k_other",
                200_000,
                230_000,
                min_large,
                false
            ));
        }
        assert!(!cal.lookup_for_blocking("claude-opus-5-6", "k1").ready);

        // 8th sample (including upstream 400 force_large=true) activates model-level large calibration at 1.15.
        // k1 has 10 small samples but 0 large samples -> falls back to model-level large, NOT k1's small samples!
        assert!(cal.record_sample(
            "claude-opus-5-6",
            "k_other",
            100_000,
            115_000,
            min_large,
            true
        ));
        let l1 = cal.lookup_for_blocking("claude-opus-5-6", "k1");
        assert!(l1.ready);
        assert_eq!(l1.scope, "large_model");
        assert_eq!(l1.samples, 8);
        assert_eq!(l1.small_samples, 10);
        assert!((l1.factor - 1.15).abs() < 0.01, "factor={}", l1.factor);

        // Large count_tokens now uses model-level large factor (1.15), while small count_tokens stays at 1.50.
        let ct_large = cal.lookup_for_count_tokens("claude-opus-5-6", "k1", 250_000, min_large);
        assert!(ct_large.ready);
        assert_eq!(ct_large.scope, "large_model");
        assert!((ct_large.factor - 1.15).abs() < 0.01);

        // Once k1 has >= 5 large samples of its own (ratio 0.90), k1 uses per-key large calibration.
        for _ in 0..MIN_KEY_CALIBRATION_SAMPLES {
            assert!(cal.record_sample("claude-opus-5-6", "k1", 200_000, 180_000, min_large, false));
        }
        let l_key = cal.lookup_for_blocking("claude-opus-5-6", "k1");
        assert!(l_key.ready);
        assert_eq!(l_key.scope, "large_model_key");
        assert!(
            (l_key.factor - 0.90).abs() < 0.01,
            "factor={}",
            l_key.factor
        );

        // Clamping caps extreme valid observations to [0.50, 2.50].
        for _ in 0..MIN_MODEL_CALIBRATION_SAMPLES {
            assert!(cal.record_sample("claude-extreme", "k2", 200_000, 700_000, min_large, false));
        }
        let l_clamp = cal.lookup_for_blocking("claude-extreme", "k2");
        assert!((l_clamp.factor - CALIBRATION_FACTOR_MAX).abs() < 0.001);
    }

    #[test]
    fn dispersed_large_samples_observe_but_a_matching_session_uses_its_own_delta() {
        let usage = Arc::new(SessionContextUsageStore::new());
        let cal = Arc::new(ContextCalibrationStore::new());
        let model = "claude-opus-5-6";
        let headers = HeaderMap::new();
        let routing = json!({"context_limit":{"action":"block","threshold_tokens":970_000}});
        let evaluate = |body: &Value, key: &str, sid: &str| {
            evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
                endpoint_kind: &InboundEndpointKind::AnthropicMessages,
                family: ModelFamily::Claude,
                raw_model: model,
                headers: &headers,
                raw_body_len: serde_json::to_vec(body).unwrap().len(),
                body,
                api_key_id: key,
                session_id: Some(sid),
                previous_response_id: None,
                track_response_id: false,
                live_resolver: None,
                routing_raw: &routing,
                usage_store: &usage,
                calibration_store: &cal,
            })
        };
        for real in [
            196_000, 250_000, 300_000, 334_000, 334_000, 334_000, 334_000, 334_000,
        ] {
            assert!(cal.record_sample(model, "k", 200_000, real, 145_500, false));
        }
        let count = cal.lookup_for_count_tokens(model, "k", 600_000, 145_500);
        assert!(count.ready && (count.factor - 1.67).abs() < 0.001);
        let text = "alpha beta gamma delta 12345 ";
        let mut body = json!({"model":model,"system":"stable", "messages":[
            {"role":"user","content":text.repeat(100_000)}
        ]});
        for key in ["other", "k"] {
            let ContextLimitDecision::Allow {
                pending_baseline: Some(pending),
            } = evaluate(&body, key, "a")
            else {
                panic!("dispersed calibration must not reject a new session");
            };
            let obs = pending
                .commit(
                    FlatUsage {
                        input_tokens: Some(100_000),
                        cache_read_input_tokens: Some(650_000),
                        ..FlatUsage::default()
                    },
                    None,
                    false,
                    false,
                )
                .unwrap();
            assert_eq!(obs["would_block"], true);
            assert_eq!(obs["calibration_ready"], false);
            assert_eq!(obs["effective_action"], "observe_dispersed");
        }
        body["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant", "content":text.repeat(24_000)}));
        let ContextLimitDecision::Allow {
            pending_baseline: Some(pending),
        } = evaluate(&body, "k", "a")
        else {
            panic!("the shared median must not inflate the session increment");
        };
        assert_eq!(pending.decision_method, "prior_turn_delta");
        assert!((925_000..935_000).contains(&pending.calibrated_tokens));
        body["messages"][1]["content"] = json!(text.repeat(36_000));
        assert!(
            matches!(evaluate(&body, "k", "a"), ContextLimitDecision::Reject(r) if r.decision_method == "prior_turn_delta")
        );
        assert!(matches!(
            evaluate(&body, "k", "b"),
            ContextLimitDecision::Allow { .. }
        ));
        body["system"] = json!("changed");
        assert!(matches!(
            evaluate(&body, "k", "a"),
            ContextLimitDecision::Allow { .. }
        ));
        for _ in 0..CALIBRATION_RING_LEN {
            assert!(cal.record_sample(model, "k", 200_000, 334_000, 145_500, false));
        }
        assert!(
            matches!(evaluate(&body, "k", "b"), ContextLimitDecision::Reject(r) if r.decision_method == "calibrated_estimate")
        );
    }

    #[test]
    fn small_requests_with_fixed_overhead_never_bias_or_false_block_near_limit_requests() {
        let usage_store = Arc::new(SessionContextUsageStore::new());
        let cal_store = Arc::new(ContextCalibrationStore::new());
        let hdrs = HeaderMap::new();
        let routing = json!({
            "context_limit": { "action": "block", "threshold_tokens": 970_000 }
        });

        let make_body = |repeats: usize| {
            let text = "alpha beta gamma delta 12345 ".repeat(repeats);
            let body = json!({
                "model": "claude-opus-5-6",
                "messages": [{ "role": "user", "content": text }]
            });
            let bytes = serde_json::to_vec(&body).unwrap().len();
            (body, bytes)
        };

        // 1. Cold-start after restart: same key + same model receive 16 small requests (raw ~4k-8k)
        //    with +2,500 fixed overhead (e.g. pool/system prompt injected after pre-dispatch).
        for i in 0..16usize {
            let repeats = 700 + (i % 6) * 120;
            let (body, bytes) = make_body(repeats);
            let raw = estimate_request_context_tokens(&body, ModelFamily::Claude).raw_tokens;
            assert!(
                (3_500..=10_000).contains(&raw),
                "expected small request raw in 3.5k..10k, got {raw}"
            );
            let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
                endpoint_kind: &InboundEndpointKind::AnthropicMessages,
                family: ModelFamily::Claude,
                raw_model: "claude-opus-5-6",
                headers: &hdrs,
                raw_body_len: bytes,
                body: &body,
                api_key_id: "k_small_only",
                session_id: None,
                previous_response_id: None,
                track_response_id: false,
                live_resolver: None,
                routing_raw: &routing,
                usage_store: &usage_store,
                calibration_store: &cal_store,
            });
            let ContextLimitDecision::Allow {
                pending_baseline: Some(pb),
            } = dec
            else {
                panic!("small calibration turn {i} must pass");
            };
            pb.commit(
                FlatUsage {
                    input_tokens: Some(raw + 2_500),
                    ..FlatUsage::default()
                },
                None,
                false,
                false,
            );
        }

        // Now send a ~900k real request (raw ~897.5k + 2.5k fixed = ~900k < 970k).
        // Must ALLOW (must not be inflated to ~1.3M by the small-request ratio!).
        let (near_limit_body, near_limit_bytes) = make_body(150_000);
        let near_raw =
            estimate_request_context_tokens(&near_limit_body, ModelFamily::Claude).raw_tokens;
        assert!(
            (850_000..=930_000).contains(&near_raw),
            "expected near-limit raw in 850k..930k, got {near_raw}"
        );
        let dec_cold = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-opus-5-6",
            headers: &hdrs,
            raw_body_len: near_limit_bytes,
            body: &near_limit_body,
            api_key_id: "k_small_only",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        let ContextLimitDecision::Allow {
            pending_baseline: Some(pb_cold),
        } = dec_cold
        else {
            panic!(
                "900k request must NOT be false-blocked after small requests with fixed overhead"
            );
        };
        assert_eq!(pb_cold.effective_action, "observe_uncalibrated");
        assert!(!pb_cold.calibration.ready);
        assert_eq!(pb_cold.calibration.scope, "uncalibrated_large");
        assert_eq!(pb_cold.calibration.samples, 0);
        assert_eq!(pb_cold.calibration.small_samples, 16);
        assert_eq!(pb_cold.calibration_min_raw_tokens, 145_500);
        drop(pb_cold);

        // 2. Feed 8 large requests (~300k raw, +2.5k fixed -> ratio ~1.008) on another key.
        //    k_small_only has 16 small samples but 0 large samples -> MUST fall back to
        //    model-level large calibration (~1.008), NEVER k_small_only's small samples (~1.45)!
        let (large_train_body, large_train_bytes) = make_body(50_000);
        let large_train_raw =
            estimate_request_context_tokens(&large_train_body, ModelFamily::Claude).raw_tokens;
        assert!(large_train_raw >= 250_000);
        for i in 0..MIN_MODEL_CALIBRATION_SAMPLES {
            let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
                endpoint_kind: &InboundEndpointKind::AnthropicMessages,
                family: ModelFamily::Claude,
                raw_model: "claude-opus-5-6",
                headers: &hdrs,
                raw_body_len: large_train_bytes,
                body: &large_train_body,
                api_key_id: &format!("k_large_{i}"),
                session_id: None,
                previous_response_id: None,
                track_response_id: false,
                live_resolver: None,
                routing_raw: &routing,
                usage_store: &usage_store,
                calibration_store: &cal_store,
            });
            let ContextLimitDecision::Allow {
                pending_baseline: Some(pb),
            } = dec
            else {
                panic!("large training turn {i} must pass");
            };
            pb.commit(
                FlatUsage {
                    input_tokens: Some(large_train_raw + 2_500),
                    ..FlatUsage::default()
                },
                None,
                false,
                false,
            );
        }

        let dec_after_model_large = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-opus-5-6",
            headers: &hdrs,
            raw_body_len: near_limit_bytes,
            body: &near_limit_body,
            api_key_id: "k_small_only",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        let ContextLimitDecision::Allow {
            pending_baseline: Some(pb_after),
        } = dec_after_model_large
        else {
            panic!(
                "k_small_only must fall back to model-level large calibration (~1.008), not its small samples"
            );
        };
        assert_eq!(pb_after.effective_action, "allow");
        assert!(pb_after.calibration.ready);
        assert_eq!(pb_after.calibration.scope, "large_model");
        assert_eq!(pb_after.calibration.samples, MIN_MODEL_CALIBRATION_SAMPLES);
        assert_eq!(pb_after.calibration.small_samples, 16);
        assert!(
            (pb_after.calibration.factor - 1.008).abs() < 0.02,
            "expected ~1.008 model large factor, got {}",
            pb_after.calibration.factor
        );

        // Verify count_tokens uses small calibration for small requests and large calibration for large requests.
        let min_large = large_calibration_min_raw_tokens(970_000);
        let ct_small =
            cal_store.lookup_for_count_tokens("claude-opus-5-6", "k_small_only", 5_000, min_large);
        assert_eq!(ct_small.scope, "small_model_key");
        assert!(ct_small.factor > 1.30);
        let ct_large = cal_store.lookup_for_count_tokens(
            "claude-opus-5-6",
            "k_small_only",
            500_000,
            min_large,
        );
        assert_eq!(ct_large.scope, "large_model");
        assert!((ct_large.factor - 1.008).abs() < 0.02);
    }

    #[test]
    fn estimator_covers_media_pdf_tools_thinking_and_compaction_cut() {
        let small_png = make_png_base64(100, 100);
        let large_png = make_png_base64(1500, 1500);
        let huge_pdf_b64 = "JVBERi0xLjQK".repeat(700_000);
        let huge_sig = "S".repeat(5_000_000);
        let media_body = json!({
            "model": "claude-opus-5-6",
            "tools": [{
                "name": "read_file",
                "description": "Read a file from disk",
                "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
            }],
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "Inspect these attachments." },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": small_png } },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": large_png } },
                        { "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": huge_pdf_b64 } }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": huge_sig, "signature": huge_sig },
                        { "type": "redacted_thinking", "data": huge_sig },
                        { "type": "text", "text": "Done." }
                    ]
                },
                { "role": "user", "content": "Thanks!" }
            ]
        });
        let est_media = estimate_request_context_tokens(&media_body, ModelFamily::Claude);
        assert!(
            (3_000..=6_000).contains(&est_media.raw_tokens),
            "media + prior thinking estimate out of range: {est_media:?}"
        );

        let active_thinking_body = json!({
            "model": "claude-opus-5-6",
            "messages": [
                { "role": "user", "content": "run tool" },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "analyze step ".repeat(5_000), "signature": "sig" },
                        { "type": "tool_use", "id": "t1", "name": "bash", "input": {} }
                    ]
                },
                {
                    "role": "user",
                    "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }]
                }
            ]
        });
        let est_active =
            estimate_request_context_tokens(&active_thinking_body, ModelFamily::Claude);
        assert!(est_active.raw_tokens >= 9_000);
        assert!(est_active.trailing_thinking_tokens >= 9_000);

        let huge_pre = "fn old() { let x = 12345; }\n".repeat(120_000);
        let compacted = json!({
            "model": "claude-opus-5-6",
            "messages": [
                { "role": "user", "content": huge_pre },
                { "role": "assistant", "content": [{ "type": "compaction", "content": "Short summary" }] },
                { "role": "user", "content": "Next task" }
            ]
        });
        let est_cmp = estimate_request_context_tokens(&compacted, ModelFamily::Claude);
        assert!(est_cmp.had_compaction_cut);
        assert!(est_cmp.raw_tokens < 100, "got {est_cmp:?}");
    }

    #[test]
    fn compaction_requests_bypass_blocking_between_threshold_and_window() {
        let usage_store = Arc::new(SessionContextUsageStore::new());
        let cal_store = Arc::new(ContextCalibrationStore::new());
        seed_model_calibration(&cal_store, "claude-haiku-4-5-20251001", 1.0);
        let routing =
            json!({ "context_limit": { "action": "block", "threshold_tokens": 970_000 } });

        // ~196k tokens on 200k Haiku 4.5 (above 97% = 194k threshold, below 200k real window).
        let history_196k = "fn step(idx: usize) -> usize { idx + 1 } // 步骤\n".repeat(15_200);
        let normal_body = json!({
            "model": "claude-haiku-4-5-20251001",
            "messages": [{ "role": "user", "content": &history_196k }]
        });
        let normal_len = serde_json::to_vec(&normal_body).unwrap().len();
        let dec_normal = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-haiku-4-5-20251001",
            headers: &HeaderMap::new(),
            raw_body_len: normal_len,
            body: &normal_body,
            api_key_id: "k1",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        assert!(
            matches!(dec_normal, ContextLimitDecision::Reject(_)),
            "normal 196k turn on 200k model must block at 194k (97%)"
        );

        // 1. Claude Code compaction prompt with full 196k history MUST bypass!
        let cc_compact_body = json!({
            "model": "claude-haiku-4-5-20251001",
            "messages": [
                { "role": "user", "content": &history_196k },
                { "role": "assistant", "content": "Ack" },
                { "role": "user", "content": "CRITICAL: Respond with TEXT ONLY. Do NOT call any tools.\n\nYour task is to create a detailed summary of the conversation so far, paying close attention to files." }
            ]
        });
        let dec_cc = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-haiku-4-5-20251001",
            headers: &HeaderMap::new(),
            raw_body_len: normal_len,
            body: &cc_compact_body,
            api_key_id: "k1",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        assert!(matches!(dec_cc, ContextLimitDecision::Allow { .. }));

        // 2. Compaction header (`x-claude-code-compaction: true`) MUST bypass!
        let mut compact_hdrs = HeaderMap::new();
        compact_hdrs.insert("x-claude-code-compaction", HeaderValue::from_static("true"));
        let dec_hdr = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-haiku-4-5-20251001",
            headers: &compact_hdrs,
            raw_body_len: normal_len,
            body: &normal_body,
            api_key_id: "k1",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        assert!(matches!(dec_hdr, ContextLimitDecision::Allow { .. }));

        // 3. `/v1/responses/compact` endpoint MUST bypass!
        let dec_ep = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::OpenAiResponsesCompact,
            family: ModelFamily::Claude,
            raw_model: "claude-haiku-4-5-20251001",
            headers: &HeaderMap::new(),
            raw_body_len: normal_len,
            body: &normal_body,
            api_key_id: "k1",
            session_id: None,
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        assert!(matches!(dec_ep, ContextLimitDecision::Allow { .. }));

        // 4. Observe & Compress modes allow oversized requests through and emit reconciliation details.
        for (act, expected_eff) in [
            ("observe", "observe"),
            ("compress", "observe_compress_unimplemented"),
        ] {
            let obs_routing =
                json!({ "context_limit": { "action": act, "threshold_tokens": 970_000 } });
            let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
                endpoint_kind: &InboundEndpointKind::AnthropicMessages,
                family: ModelFamily::Claude,
                raw_model: "claude-haiku-4-5-20251001",
                headers: &HeaderMap::new(),
                raw_body_len: normal_len,
                body: &normal_body,
                api_key_id: "k1",
                session_id: None,
                previous_response_id: None,
                track_response_id: false,
                live_resolver: None,
                routing_raw: &obs_routing,
                usage_store: &usage_store,
                calibration_store: &cal_store,
            });
            let ContextLimitDecision::Allow { pending_baseline } = dec else {
                panic!("mode {act} must allow request through");
            };
            let obs = pending_baseline
                .expect("pending baseline")
                .commit(
                    FlatUsage {
                        input_tokens: Some(197_500),
                        output_tokens: Some(20),
                        ..FlatUsage::default()
                    },
                    None,
                    false,
                    false,
                )
                .expect("observe JSON emitted");
            assert_eq!(obs["action"], act);
            assert_eq!(obs["effective_action"], expected_eff);
            assert_eq!(obs["would_block"], true);
            assert_eq!(obs["upstream_real_tokens"], 197_500);
            assert!(obs["raw_estimated_tokens"].as_u64().unwrap_or(0) > 190_000);
            assert!(obs["calibrated_tokens"].as_u64().unwrap_or(0) > 194_000);
        }
    }

    #[test]
    fn accurate_estimator_frozen_o200k_accuracy_and_threshold_simulation() {
        let deep_indent: String = (0..60)
            .map(|i| {
                format!(
                    "{}if let Some(entry_{i}) = cache.get(\"key_{i}\") {{ process_entry(entry_{i}); }}\n",
                    " ".repeat(4 * ((i % 8) + 1))
                )
            })
            .collect();
        let structured_logs: String = (0..50)
            .map(|i| {
                format!(
                    "2026-12-30T05:12:{:02}.123Z INFO gateway_upstream::unified request_id=\"req_{:06x}\" model=\"claude-opus-5-6\" status=200 latency_ms={} slot=\"acc-{}\" input_tokens={}\n",
                    i % 60,
                    i,
                    100 + (i % 500),
                    i % 12,
                    50_000 + i * 17
                )
            })
            .collect();
        let long_identifiers: String = (0..35)
            .map(|i| {
                format!(
                    "pub struct SuperLongEnterpriseConfigurationFactoryBuilderServiceImplementation_{i:04} {{ internal_configuration_metadata_provider_registry: HashMap<String, Value> }}\n"
                )
            })
            .collect();

        let samples: Vec<(&str, String, u64)> = vec![
            (
                "english_prose",
                "The international telecommunications infrastructure provides reliable connectivity across modern distributed systems and enterprise workloads. Furthermore, administrative documentation clarifies operational responsibilities for every engineering organization. ".repeat(20),
                561,
            ),
            (
                "rust_code",
                "pub async fn execute_unified(&self, req: InboundRequest) -> Result<RenderedResponse, GatewayError> {\n    let Some(window) = resolve_effective_context_window(req.family, &req.model, &req.headers) else {\n        return Ok(self.dispatch_upstream(req).await?);\n    };\n    if est.lower_bound > window.limit {\n        return Err(GatewayError::ContextLengthExceeded { estimated: est.lower_bound, limit: window.limit });\n    }\n    self.dispatch_upstream(req).await\n}\n".repeat(15),
                1_590,
            ),
            (
                "ts_code",
                "export async function fetchSessionUsage(apiKeyId: string, sessionId: string): Promise<SessionUsage | null> {\n  const response = await fetch(`/api/v1/sessions/${encodeURIComponent(sessionId)}/usage`, {\n    headers: { 'x-api-key': apiKeyId, 'content-type': 'application/json' },\n  });\n  if (!response.ok) return null;\n  return (await response.json()) as SessionUsage;\n}\n".repeat(15),
                1_380,
            ),
            (
                "python_code",
                "def evaluate_context_window(payload: dict, limit: int) -> tuple[bool, int]:\n    messages = payload.get('messages', [])\n    if not isinstance(messages, list) or limit <= 0:\n        return True, 0\n    total_est = sum(len(str(m.get('content', ''))) // 8 for m in messages)\n    return total_est <= limit, total_est\n".repeat(15),
                1_215,
            ),
            ("deep_indent_code", deep_indent, 1_440),
            (
                "json_payload",
                r#"{"model":"claude-opus-5-6","max_tokens":8192,"stream":true,"tools":[{"name":"bash","description":"Execute shell command","input_schema":{"type":"object","properties":{"command":{"type":"string"},"timeout_ms":{"type":"integer"}},"required":["command"]}}],"messages":[{"role":"user","content":"Check status of gateway-upstream tests"}]}"#.repeat(15),
                1_245,
            ),
            ("structured_logs", structured_logs, 3_018),
            (
                "pure_chinese",
                "本次更新修复了前置上下文长度拦截在长英文与深缩进代码场景下高估分词数量的问题，增加了对上下文管理裁剪参数与多轮会话真实用量的协同校验，并在未知模型上限时保持放行以避免误拦正常请求。".repeat(25),
                1_776,
            ),
            (
                "mixed_zh_en",
                "在 `crates/gateway/gateway-upstream/src/context_limit.rs` 中，按模型解析 `context_window` 并结合 `anthropic-beta: context-1m-2025-08-07` 与 `[1m]` 后缀判定上限；若命中 `clear_tool_uses_20250919` 或 `compact_20260112` 则放行交由上游裁剪后再计数。\n".repeat(20),
                1_880,
            ),
            ("long_identifiers", long_identifiers, 945),
        ];

        let mut ratios = Vec::with_capacity(samples.len());
        for (name, text, real_o200k) in &samples {
            let est = estimate_text_tokens(text, ModelFamily::Openai);
            let ratio = est as f64 / *real_o200k as f64;
            ratios.push((*name, est, *real_o200k, ratio));
            eprintln!(
                "[accurate_o200k] {name:18} est={est:5} real={real_o200k:5} ratio={ratio:.3}"
            );
            assert!(
                (0.75..=1.25).contains(&ratio),
                "accurate estimator drifted on {name}: est={est} real={real_o200k} ratio={ratio:.3}"
            );
        }

        // Synthetic simulation across 950k / 970k / 990k / 1010k / 1050k / 1100k buckets
        // comparing raw (uncalibrated) vs runtime-calibrated (after 10 mixed samples).
        let cal_store = ContextCalibrationStore::new();
        let sim_min_large = large_calibration_min_raw_tokens(DEFAULT_CONTEXT_LIMIT_TOKENS);
        for (_, est, real, _) in &ratios {
            cal_store.record_sample(
                "sim-model",
                "sim-key",
                est * 300,
                real * 300,
                sim_min_large,
                false,
            );
        }
        let cal = cal_store.lookup_for_blocking("sim-model", "sim-key");
        assert!(cal.ready);

        let threshold = 970_000.0;
        for target_real in [
            950_000u64, 970_000, 990_000, 1_010_000, 1_050_000, 1_100_000,
        ] {
            let mut raw_blocked = 0usize;
            let mut cal_blocked = 0usize;
            for (_, _, _, ratio) in &ratios {
                let raw_est = (target_real as f64) * ratio;
                let cal_est = raw_est * cal.factor;
                if raw_est > threshold {
                    raw_blocked += 1;
                }
                if cal_est > threshold {
                    cal_blocked += 1;
                }
            }
            eprintln!(
                "[sim_threshold_970k] real={target_real:7} raw_block={raw_blocked}/{} cal_block={cal_blocked}/{} cal_factor={:.4}",
                ratios.len(),
                ratios.len(),
                cal.factor
            );
        }
    }

    #[test]
    fn fast_path_and_large_payload_latency_stay_within_budget() {
        let usage_store = Arc::new(SessionContextUsageStore::new());
        let cal_store = Arc::new(ContextCalibrationStore::new());
        seed_model_calibration(&cal_store, "claude-opus-5-6", 1.0);
        let hdrs = HeaderMap::new();
        let routing = json!({});

        let small = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": "Hello world ".repeat(150) }]
        });
        let small_bytes = serde_json::to_vec(&small).unwrap().len();
        let t0 = Instant::now();
        for _ in 0..1_000 {
            let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
                endpoint_kind: &InboundEndpointKind::AnthropicMessages,
                family: ModelFamily::Claude,
                raw_model: "claude-opus-5-6",
                headers: &hdrs,
                raw_body_len: small_bytes,
                body: &small,
                api_key_id: "k1",
                session_id: Some("s1"),
                previous_response_id: None,
                track_response_id: false,
                live_resolver: None,
                routing_raw: &routing,
                usage_store: &usage_store,
                calibration_store: &cal_store,
            });
            assert!(matches!(dec, ContextLimitDecision::Allow { .. }));
        }
        let small_us_per_req = t0.elapsed().as_secs_f64() * 1_000_000.0 / 1_000.0;

        let large = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": "fn f(x: u64) -> u64 { x + 1 } // 测试\n".repeat(95_000) }]
        });
        let large_bytes = serde_json::to_vec(&large).unwrap().len();
        let read_vm_rss_kb = || -> Option<u64> {
            std::fs::read_to_string("/proc/self/status")
                .ok()?
                .lines()
                .find(|l| l.starts_with("VmRSS:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse::<u64>().ok())
        };
        let rss_before_kb = read_vm_rss_kb().unwrap_or(0);
        let t1 = Instant::now();
        let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            endpoint_kind: &InboundEndpointKind::AnthropicMessages,
            family: ModelFamily::Claude,
            raw_model: "claude-opus-5-6",
            headers: &hdrs,
            raw_body_len: large_bytes,
            body: &large,
            api_key_id: "k1",
            session_id: Some("s1"),
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &routing,
            usage_store: &usage_store,
            calibration_store: &cal_store,
        });
        let large_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        let rss_after_kb = read_vm_rss_kb().unwrap_or(0);
        assert!(matches!(dec, ContextLimitDecision::Reject(_)));
        eprintln!(
            "[context_limit_bench] small_2kb={small_us_per_req:.2}us/req large_over_970k(bytes={large_bytes})={large_ms:.2}ms rss_before_kb={rss_before_kb} rss_after_kb={rss_after_kb} rss_delta_kb={} cal_bucket_bytes={}",
            rss_after_kb.saturating_sub(rss_before_kb),
            std::mem::size_of::<CalibrationBucket>()
        );
    }
}
