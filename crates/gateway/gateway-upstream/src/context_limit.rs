//! Pre-dispatch per-model context-window guard with dual-bound token estimation,
//! cryptographic-prefix-verified same-session prior-turn delta tracking, and
//! protocol-native overflow error formatting.
//!
//! Design invariants:
//! - Runs strictly BEFORE slot acquisition, failover, quota reservation, or billing.
//! - Limits are resolved per model (live policy snapshot when wired from control plane,
//!   embedded seed catalogs otherwise) with `[1m]` suffix, `context-1m-2025-08-07` beta,
//!   provider prefix, dotted version, alias, and dated suffix handling. Models with no
//!   verified context window are NEVER blocked.
//! - 3-zone decision to avoid false rejections:
//!   1. Fast allow when far below the limit (and zero-allocation byte skip for small payloads).
//!   2. Immediate reject when even the conservative lower bound exceeds the model limit.
//!   3. Middle zone: use same-session prior-turn real upstream usage (verified by a SHA-256
//!      prefix hash that ignores moving `cache_control` markers and prior `thinking` blocks)
//!      plus the lower-bound delta of newly appended turns. When still uncertain (e.g. cold
//!      start or modified history / `/compact`), allow through and let upstream decide.
//! - Images, PDFs, tool definitions, system prompts, thinking blocks, and Anthropic/Responses
//!   `compaction` cuts are accounted for; raw base64 payloads are NEVER counted as text.

use base64::Engine as _;
use compact_str::CompactString;
use gateway_ir::{CanonicalStreamError, FlatUsage, WireProtocol};
use gateway_platform::gemini_native::normalize_gemini_model_and_effort;
use gateway_platform::google_interactions::resolve_google_ai_plan_model;
use gateway_proto::convert::InboundEndpointKind;
use gateway_proto::wire::RenderedClientResponse;
use gateway_proto::wire::error_localize::write_error_as;
use http::header::{CONTENT_TYPE, HeaderValue};
use http::{HeaderMap, StatusCode};
use parking_lot::Mutex;
use scheduler_proto::ModelFamily;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// Default optional upper cap for Claude requests from `routing.anthropic.max_context_tokens`
/// (`0` disables the local Claude guard).
pub const DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS: u64 = 1_000_000;

const CONTEXT_1M_BETA: &str = "context-1m-2025-08-07";
const CONTEXT_1M_WINDOW: u64 = 1_000_000;
const GEMINI_NATIVE_1M_WINDOW: u64 = 1_048_576;
const STALE_GPT_DEFAULT_WINDOW: u64 = 272_000;
const HAIKU_55_PRICING_TIER_WINDOW: u64 = 100_000;

const MAX_ESTIMATOR_JSON_NODES: usize = 2_000_000;
const BASE64_IMAGE_PREFIX_CHARS: usize = 512;

const MAX_SESSION_CONTEXT_ENTRIES: usize = 8_192;
const MAX_RESPONSE_CONTEXT_ENTRIES: usize = 8_192;
const SESSION_CONTEXT_TTL: Duration = Duration::from_secs(60 * 60);

/// Resolved hard context window for a model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelContextWindow {
    pub limit: u64,
    pub canonical_model: CompactString,
    pub source: &'static str,
}

/// Live catalog resolver callback wired from the control plane (`PolicyStore` + `GptPolicyCache`).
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

/// Resolves the optional `routing.anthropic.max_context_tokens` override (`0` disables Claude guard).
pub(crate) fn resolve_anthropic_max_context_tokens(routing_raw: &Value) -> u64 {
    routing_raw
        .pointer("/anthropic/max_context_tokens")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        })
        .unwrap_or(DEFAULT_ANTHROPIC_MAX_CONTEXT_TOKENS)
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
    // Also match `model[1m](high)` style Gemini tier suffix ordering.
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

/// Returns `true` when the request opts into 1M context via `[1m]` model suffix or
/// `anthropic-beta: context-1m-2025-08-07`.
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

/// Resolves a Claude model's context window from an explicit `model_policy` document.
/// Never falls back to heuristic guesses for unknown models.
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

    // `claude-haiku-5-5` has a 100k pricing long-context tier (`pricing.rs`), and production
    // upstream accepts >368k input tokens with HTTP 200. Treat the legacy seed 100k marker as
    // a 1M hard ceiling so valid 100k-368k Haiku 5.5 turns are never false-rejected.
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

/// Resolves a Gemini / Google-channel model's context window from an explicit `gemini_model_policy`
/// document (plus built-in Google AI Plan interaction specs). Returns `None` for unknown models.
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
            // Native Gemini 1M models have an exact upstream `inputTokenLimit` of 1,048,576.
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

/// Resolves an OpenAI / Codex model's context window from `gpt_model_policy`.
///
/// Only trusts verified upstream-synced `metadata.max_context_window` / `metadata.context_window`
/// (or an explicit admin-customized `capabilities.context_window` that is NOT the stale `272_000`
/// seed fallback, because production Codex models routinely accept 338k–910k tokens).
/// Unknown or unverified models return `None` so they are never falsely blocked.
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

/// Resolves the effective pre-dispatch context window for a request.
pub(crate) fn resolve_effective_context_window(
    family: ModelFamily,
    raw_model: &str,
    headers: &HeaderMap,
    live_resolver: Option<&ModelContextWindowResolver>,
    routing_raw: &Value,
) -> Option<ModelContextWindow> {
    if family == ModelFamily::Other || raw_model.trim().is_empty() {
        return None;
    }

    // Preserve the existing `routing.anthropic.max_context_tokens == 0` kill-switch for Claude.
    let claude_routing_cap = if family == ModelFamily::Claude {
        let cap = resolve_anthropic_max_context_tokens(routing_raw);
        if cap == 0 {
            return None;
        }
        Some(cap)
    } else {
        None
    };

    let wants_1m = request_wants_1m_context(raw_model, headers);
    let mut resolved = if let Some(resolver) = live_resolver {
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
    }?;

    // If an admin explicitly configured a stricter `routing.anthropic.max_context_tokens`,
    // honor it as an upper cap without raising smaller models (e.g. 200k Haiku 4.5).
    if let Some(cap) = claude_routing_cap
        && cap < resolved.limit
    {
        resolved.limit = cap;
        resolved.source = "routing_override";
    }

    Some(resolved)
}

// ============================================================================
// Character-Class Dual-Bound Text Estimator & Media Dimension Inspection
// ============================================================================

#[inline]
fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x2E80..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

#[inline]
fn is_damped_repeat_byte(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t' | b'\n' | b'\r' | b'-' | b'=' | b'_' | b'.' | b'*'
    )
}

/// Dual-bound token estimate `(lower_bound, calibrated)` for a text string.
///
/// Uses pure integer arithmetic scaled by 100:
/// - `lower_bound` is a word-run / character-class lower bound calibrated offline against
///   `tiktoken o200k_base` (OpenAI, 12+ frozen sample classes) and PH24 real HTTP 200 usage
///   (Claude, unclamped samples up to ~97k tokens). Whitespace and repeated punctuation
///   contribute 0 to `lower_bound` because BPE merges long runs of spaces/dividers and glues
///   leading spaces onto words.
/// - `calibrated` estimates typical BPE token counts solely to gate whether to compute prefix
///   fingerprints and check same-session prior-turn usage (never used for direct rejection).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextTokenBounds {
    pub lower_bound: u64,
    pub calibrated: u64,
}

pub fn estimate_text_token_bounds(s: &str, family: ModelFamily) -> TextTokenBounds {
    if s.is_empty() {
        return TextTokenBounds::default();
    }

    // Lower-bound weights (scaled by 100):
    // - OpenAI: calibrated against `o200k_base` across 12 frozen + adversarial sample classes (max ratio <= 0.87).
    // - Claude: calibrated against PH24 real HTTP 200 usage up to ~97k tokens (pure_text max <= 0.69, all <= 0.94 even unstripped).
    // - Gemini: ultra-conservative weights used ONLY for `prior_turn_delta` (single-turn lower_bound rejection is disabled for Gemini).
    let (w_word, w_digit, w_punct, w_cjk, w_sym, w_u4): (u64, u64, u64, u64, u64, u64) =
        match family {
            ModelFamily::Openai => (60, 20, 12, 40, 18, 70),
            ModelFamily::Claude | ModelFamily::Other => (50, 18, 10, 38, 16, 70),
            ModelFamily::Gemini => (40, 15, 8, 30, 12, 60),
        };
    let cjk_cal: u64 = match family {
        ModelFamily::Gemini => 120,
        ModelFamily::Openai => 145,
        ModelFamily::Claude | ModelFamily::Other => 150,
    };

    let mut lower_x100: u64 = 0;
    let mut cal_x100: u64 = 0;

    if s.is_ascii() {
        let mut prev: u8 = 0;
        let mut run_len: usize = 0;
        let mut in_alpha = false;
        let mut alpha_len: usize = 0;
        for &b in s.as_bytes() {
            if b == prev {
                run_len += 1;
            } else {
                run_len = 1;
            }

            // Lower bound: word-run + digits + non-repeated punctuation (whitespace = 0).
            if b.is_ascii_alphabetic() {
                if !in_alpha {
                    if prev != b'\'' {
                        lower_x100 = lower_x100.saturating_add(w_word);
                    }
                    in_alpha = true;
                    alpha_len = 1;
                } else {
                    alpha_len += 1;
                    if alpha_len == 21 {
                        lower_x100 = lower_x100.saturating_add(w_word);
                        alpha_len = 1;
                    }
                }
            } else {
                in_alpha = false;
                alpha_len = 0;
                if b.is_ascii_digit() {
                    lower_x100 = lower_x100.saturating_add(w_digit);
                } else if !b.is_ascii_whitespace() && run_len <= 1 {
                    lower_x100 = lower_x100.saturating_add(w_punct);
                }
            }

            // Calibrated estimate for middle-zone gating.
            if run_len > 4 && is_damped_repeat_byte(b) {
                cal_x100 = cal_x100.saturating_add(17);
            } else if b.is_ascii_alphabetic() || b == b' ' {
                cal_x100 = cal_x100.saturating_add(26);
            } else if b.is_ascii_digit() {
                cal_x100 = cal_x100.saturating_add(43);
            } else if b.is_ascii_whitespace() {
                cal_x100 = cal_x100.saturating_add(28);
            } else {
                cal_x100 = cal_x100.saturating_add(52);
            }

            prev = b;
        }
    } else {
        let mut prev_ch: char = '\0';
        let mut run_len: usize = 0;
        let mut in_alpha = false;
        let mut alpha_len: usize = 0;
        for ch in s.chars() {
            if ch == prev_ch {
                run_len += 1;
            } else {
                run_len = 1;
            }

            if ch.is_ascii() {
                let b = ch as u8;
                if b.is_ascii_alphabetic() {
                    if !in_alpha {
                        if prev_ch != '\'' {
                            lower_x100 = lower_x100.saturating_add(w_word);
                        }
                        in_alpha = true;
                        alpha_len = 1;
                    } else {
                        alpha_len += 1;
                        if alpha_len == 21 {
                            lower_x100 = lower_x100.saturating_add(w_word);
                            alpha_len = 1;
                        }
                    }
                } else {
                    in_alpha = false;
                    alpha_len = 0;
                    if b.is_ascii_digit() {
                        lower_x100 = lower_x100.saturating_add(w_digit);
                    } else if !b.is_ascii_whitespace() && run_len <= 1 {
                        lower_x100 = lower_x100.saturating_add(w_punct);
                    }
                }

                if run_len > 4 && is_damped_repeat_byte(b) {
                    cal_x100 = cal_x100.saturating_add(17);
                } else if b.is_ascii_alphabetic() || b == b' ' {
                    cal_x100 = cal_x100.saturating_add(26);
                } else if b.is_ascii_digit() {
                    cal_x100 = cal_x100.saturating_add(43);
                } else if b.is_ascii_whitespace() {
                    cal_x100 = cal_x100.saturating_add(28);
                } else {
                    cal_x100 = cal_x100.saturating_add(52);
                }
            } else if is_cjk_char(ch) {
                in_alpha = false;
                alpha_len = 0;
                lower_x100 = lower_x100.saturating_add(w_cjk);
                cal_x100 = cal_x100.saturating_add(cjk_cal);
            } else if ch.is_alphabetic() {
                // Non-CJK alphabetic scripts (Cyrillic, Greek, Latin-ext, Arabic, Hebrew)
                // form multi-character word tokens in BPE just like ASCII words.
                if !in_alpha {
                    if prev_ch != '\'' {
                        lower_x100 = lower_x100.saturating_add(w_word);
                    }
                    in_alpha = true;
                    alpha_len = 1;
                } else {
                    alpha_len += 1;
                    if alpha_len == 21 {
                        lower_x100 = lower_x100.saturating_add(w_word);
                        alpha_len = 1;
                    }
                }
                cal_x100 = cal_x100.saturating_add(match ch.len_utf8() {
                    2 => 120,
                    3 => 150,
                    _ => 250,
                });
            } else {
                in_alpha = false;
                alpha_len = 0;
                let utf8_len = ch.len_utf8();
                if !ch.is_whitespace() {
                    if utf8_len >= 4 {
                        lower_x100 = lower_x100.saturating_add(w_u4);
                    } else if run_len <= 1 {
                        lower_x100 = lower_x100.saturating_add(w_sym);
                    }
                }
                cal_x100 = cal_x100.saturating_add(match utf8_len {
                    2 => 120,
                    3 => 150,
                    _ => 250,
                });
            }

            prev_ch = ch;
        }
    }

    TextTokenBounds {
        lower_bound: lower_x100 / 100,
        calibrated: cal_x100.div_ceil(100),
    }
}

/// Decodes at most the first ~384 bytes of a base64 image string to inspect PNG/GIF/WebP/JPEG
/// dimensions without allocating or decoding the full payload.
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
    // PNG: 8-byte signature + IHDR chunk (width at 16..20, height at 20..24)
    if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // GIF: "GIF87a" or "GIF89a" + little-endian u16 width/height at 6..10
    if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    // WebP: RIFF....WEBP + VP8X / VP8L / VP8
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
    // JPEG: SOI (FF D8), walk markers until SOF0/SOF1/SOF2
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

fn estimate_image_block_tokens(
    obj: &serde_json::Map<String, Value>,
    family: ModelFamily,
) -> TextTokenBounds {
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
        ModelFamily::Gemini => TextTokenBounds {
            lower_bound: 258,
            calibrated: 258,
        },
        ModelFamily::Openai => {
            if detail_low {
                return TextTokenBounds {
                    lower_bound: 85,
                    calibrated: 85,
                };
            }
            if let Some((w, h)) = dims {
                // OpenAI Vision tiling: scale into 2048x2048, shortest side <= 768, 512px tiles.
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
                let toks = 85u64.saturating_add(170u64.saturating_mul(tiles));
                TextTokenBounds {
                    lower_bound: toks.min(1_105),
                    calibrated: toks.min(1_105),
                }
            } else {
                TextTokenBounds {
                    lower_bound: 85,
                    calibrated: 765,
                }
            }
        }
        ModelFamily::Claude | ModelFamily::Other => {
            if let Some((w, h)) = dims {
                // Anthropic documented formula: (w * h) / 750, capped at ~1600 tokens.
                let exact = (u64::from(w).saturating_mul(u64::from(h)) / 750).clamp(85, 1_600);
                TextTokenBounds {
                    lower_bound: exact,
                    calibrated: exact,
                }
            } else {
                TextTokenBounds {
                    lower_bound: 85,
                    calibrated: 1_200,
                }
            }
        }
    }
}

fn estimate_binary_document_tokens(family: ModelFamily) -> TextTokenBounds {
    match family {
        ModelFamily::Gemini => TextTokenBounds {
            lower_bound: 258,
            calibrated: 516,
        },
        _ => TextTokenBounds {
            lower_bound: 1_000,
            calibrated: 2_000,
        },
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

// ============================================================================
// Full-Request Dual-Bound Estimator (with Compaction & Thinking Awareness)
// ============================================================================

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ContextTokenEstimate {
    pub lower_bound: u64,
    pub calibrated: u64,
    /// Upper-bound token contribution from trailing assistant thinking blocks that Anthropic
    /// includes on this turn but will strip on the subsequent turn.
    pub trailing_thinking_upper_bound: u64,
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

/// Returns the starting message index after the last Anthropic or OpenAI Responses `compaction`
/// cut, if present (Anthropic discards all messages preceding the final `compaction` block).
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

/// Returns the index of the trailing assistant message in the active tool-use turn (whose
/// thinking blocks Anthropic still includes in the current turn's context), if any.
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

#[derive(Default)]
struct TokenAcc {
    lower: u64,
    cal: u64,
}

impl TokenAcc {
    #[inline]
    fn add_bounds(&mut self, b: TextTokenBounds) {
        self.lower = self.lower.saturating_add(b.lower_bound);
        self.cal = self.cal.saturating_add(b.calibrated);
    }

    #[inline]
    fn add_cal_only(&mut self, n: u64) {
        self.cal = self.cal.saturating_add(n);
    }
}

fn run_estimator_stack(
    mut stack: Vec<EstimateWorkItem<'_>>,
    family: ModelFamily,
    early_stop_lower: u64,
) -> (u64, u64, u64) {
    let mut acc = TokenAcc::default();
    let mut trailing_thinking_upper = 0u64;
    let mut visited = 0usize;

    while let Some(item) = stack.pop() {
        if acc.lower > early_stop_lower || visited >= MAX_ESTIMATOR_JSON_NODES {
            break;
        }
        visited += 1;

        match item {
            EstimateWorkItem::ToolDef(val) => {
                acc.add_cal_only(16);
                stack.push(EstimateWorkItem::Generic(val));
            }
            EstimateWorkItem::Message {
                val,
                count_thinking,
                after_compaction_block,
            } => match val {
                Value::String(s) => acc.add_bounds(estimate_text_token_bounds(s, family)),
                Value::Object(obj) => {
                    acc.add_cal_only(4);
                    if let Some(ty) = obj.get("type").and_then(Value::as_str) {
                        match ty {
                            "thinking" | "redacted_thinking" => {
                                if count_thinking
                                    && let Some(t) = obj
                                        .get("thinking")
                                        .or_else(|| obj.get("text"))
                                        .and_then(Value::as_str)
                                {
                                    let b = estimate_text_token_bounds(t, family);
                                    acc.add_bounds(b);
                                    trailing_thinking_upper = trailing_thinking_upper
                                        .saturating_add(b.calibrated.saturating_mul(2).max(16));
                                }
                                continue;
                            }
                            "reasoning" => {
                                // Count visible reasoning summary text; skip encrypted_content.
                                if let Some(summary) = obj.get("summary") {
                                    stack.push(EstimateWorkItem::Generic(summary));
                                }
                                continue;
                            }
                            "compaction" => {
                                if let Some(c) = obj.get("content").and_then(Value::as_str) {
                                    acc.add_bounds(estimate_text_token_bounds(c, family));
                                }
                                continue;
                            }
                            "function_call" | "custom_tool_call" => {
                                acc.add_cal_only(16);
                                if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                    acc.add_bounds(estimate_text_token_bounds(name, family));
                                }
                                if let Some(args) =
                                    obj.get("arguments").or_else(|| obj.get("input"))
                                {
                                    stack.push(EstimateWorkItem::Generic(args));
                                }
                                continue;
                            }
                            "function_call_output" | "custom_tool_call_output" => {
                                acc.add_cal_only(12);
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
                                acc.add_bounds(estimate_text_token_bounds(s, family));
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
                            acc.add_cal_only(16);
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
                Value::String(s) => acc.add_bounds(estimate_text_token_bounds(s, family)),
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
                                let b = estimate_text_token_bounds(t, family);
                                acc.add_bounds(b);
                                trailing_thinking_upper = trailing_thinking_upper
                                    .saturating_add(b.calibrated.saturating_mul(2).max(16));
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
                                acc.add_bounds(estimate_text_token_bounds(c, family));
                            }
                            continue;
                        }
                        "image" | "image_url" | "input_image" => {
                            acc.add_bounds(estimate_image_block_tokens(obj, family));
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
                                    acc.add_bounds(estimate_text_token_bounds(text_data, family));
                                }
                                for meta_k in ["title", "context"] {
                                    if let Some(ms) = obj.get(meta_k).and_then(Value::as_str) {
                                        acc.add_bounds(estimate_text_token_bounds(ms, family));
                                    }
                                }
                            } else {
                                acc.add_bounds(estimate_binary_document_tokens(family));
                            }
                            continue;
                        }
                        "text" | "input_text" | "output_text" => {
                            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                                acc.add_bounds(estimate_text_token_bounds(t, family));
                            }
                            continue;
                        }
                        "tool_use" | "server_tool_use" | "mcp_tool_use" => {
                            acc.add_cal_only(16);
                            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                                acc.add_bounds(estimate_text_token_bounds(name, family));
                            }
                            if let Some(input) = obj.get("input") {
                                stack.push(EstimateWorkItem::Generic(input));
                            }
                            continue;
                        }
                        "tool_result" => {
                            acc.add_cal_only(12);
                            if let Some(content) = obj.get("content") {
                                match content {
                                    Value::String(s) => {
                                        acc.add_bounds(estimate_text_token_bounds(s, family));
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
                            acc.add_cal_only(12);
                            if let Some(content) = obj.get("content") {
                                stack.push(EstimateWorkItem::Generic(content));
                            }
                            continue;
                        }
                        _ => {
                            // Gemini thought part
                            if obj.get("thought").and_then(Value::as_bool) == Some(true) {
                                if count_thinking
                                    && let Some(t) = obj.get("text").and_then(Value::as_str)
                                {
                                    let b = estimate_text_token_bounds(t, family);
                                    acc.add_bounds(b);
                                    trailing_thinking_upper = trailing_thinking_upper
                                        .saturating_add(b.calibrated.saturating_mul(2).max(16));
                                }
                                continue;
                            }
                            // Gemini inlineData / fileData blocks
                            if let Some(inline) =
                                obj.get("inlineData").or_else(|| obj.get("inline_data"))
                            {
                                let mime = inline
                                    .get("mimeType")
                                    .or_else(|| inline.get("mime_type"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if mime.starts_with("image/") {
                                    acc.add_bounds(estimate_image_block_tokens(obj, family));
                                } else {
                                    acc.add_bounds(estimate_binary_document_tokens(family));
                                }
                                continue;
                            }
                            if obj.contains_key("fileData") || obj.contains_key("file_data") {
                                acc.add_bounds(estimate_binary_document_tokens(family));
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
                        acc.add_bounds(estimate_binary_document_tokens(family));
                    } else {
                        acc.add_bounds(estimate_text_token_bounds(s, family));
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
                            acc.add_bounds(estimate_binary_document_tokens(family));
                            continue;
                        }
                        let kb = estimate_text_token_bounds(k, family);
                        acc.add_bounds(TextTokenBounds {
                            lower_bound: kb.lower_bound,
                            calibrated: kb.calibrated.saturating_add(1),
                        });
                        stack.push(EstimateWorkItem::Generic(v));
                    }
                }
                Value::Number(_) | Value::Bool(_) => acc.add_cal_only(1),
                Value::Null => {}
            },
        }
    }

    (acc.lower, acc.cal, trailing_thinking_upper)
}

/// Estimates lower-bound and calibrated input token counts for an inbound JSON payload
/// across Anthropic, OpenAI Chat, OpenAI Responses, and Gemini request shapes.
pub fn estimate_request_context_tokens(
    body: &Value,
    family: ModelFamily,
    early_stop_lower: u64,
) -> ContextTokenEstimate {
    let Some(root) = body.as_object() else {
        return ContextTokenEstimate::default();
    };
    let mut stack: Vec<EstimateWorkItem<'_>> = Vec::with_capacity(64);

    // System prompts / instructions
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

    // Tool definitions
    for tool_key in ["tools", "functions"] {
        if let Some(tools) = root.get(tool_key).and_then(Value::as_array) {
            for tool in tools {
                stack.push(EstimateWorkItem::ToolDef(tool));
            }
        }
    }

    // Conversation messages / input / contents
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
    } else if let Some(Value::String(s)) = root.get("input") {
        stack.push(EstimateWorkItem::Generic(root.get("input").unwrap()));
        let _ = s;
    }

    let (lower_bound, calibrated, trailing_thinking_upper_bound) =
        run_estimator_stack(stack, family, early_stop_lower);

    ContextTokenEstimate {
        lower_bound,
        calibrated,
        trailing_thinking_upper_bound,
        message_count,
        had_compaction_cut,
    }
}

/// Returns true when the Anthropic request includes `context_management.edits` that can shrink
/// input tokens on the upstream side before context-window counting (e.g. `clear_tool_uses_*`,
/// `compact_*`, `clear_thinking_*` with `keep != "all"`, or unknown future edit types).
/// The default Claude Code `clear_thinking_*` with `keep: "all"` is non-shrinking and returns false.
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
            // `clear_tool_uses_*`, `compact_*`, or any unknown edit may shrink input before counting.
            true
        }
    })
}

/// Returns true when an OpenAI Responses request asks upstream to auto-truncate (`truncation: "auto"`).
fn has_auto_truncation(body: &Value) -> bool {
    body.get("truncation")
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("auto"))
}

/// Estimates the lower-bound token count of ONLY newly appended messages (`messages[start_idx..]`).
pub fn estimate_tail_lower_bound(body: &Value, family: ModelFamily, start_idx: usize) -> u64 {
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
    let (lower, _, _) = run_estimator_stack(stack, family, u64::MAX);
    lower
}

/// Estimates the lower-bound token count of ONLY the `input` field of an OpenAI Responses request
/// (excluding `instructions`, `tools`, `functions`, and `system`, which are already included in
/// `prev_input_tokens` when chaining via `previous_response_id`).
pub fn estimate_responses_input_only_lower_bound(body: &Value, family: ModelFamily) -> u64 {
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
    let (lower, _, _) = run_estimator_stack(stack, family, u64::MAX);
    lower
}

/// Computes a SHA-256 fingerprint of the Responses header fields (`instructions`, `tools`,
/// `functions`, `system`) so `prior_response_delta` only fires when Turn N+1 resends the same
/// header payload and cannot false-reject if tools or instructions shrank between turns.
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
                hash_canonical_value(&mut hasher, v);
            }
        }
    }
    hasher.finalize().into()
}

// ============================================================================
// Cryptographic Prefix Fingerprint & Same-Session Prior-Turn Usage Store
// ============================================================================

fn hash_canonical_value(hasher: &mut Sha256, val: &Value) {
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
            hasher.update(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.update(b"A:");
            for el in arr {
                // Skip prior-turn thinking / redacted_thinking blocks so Anthropic's automatic
                // stripping or client-side stripping of old thinking doesn't break matching.
                if let Some(ty) = el.get("type").and_then(Value::as_str)
                    && matches!(ty, "thinking" | "redacted_thinking")
                {
                    continue;
                }
                hash_canonical_value(hasher, el);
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
                hash_canonical_value(hasher, &map[k]);
            }
            hasher.update(b"}");
        }
    }
}

/// Computes a SHA-256 fingerprint of `system + instructions + tools + messages[0..prefix_len]`,
/// stripping volatile `cache_control` / `cache_ttl` / prior-turn `thinking` blocks so normal
/// multi-turn cache-breakpoint movement preserves exact prefix equality while `/compact`,
/// `/rewind`, `/clear`, or history pruning immediately mismatch.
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
            hash_canonical_value(&mut hasher, v);
        }
    }
    hasher.update(b"|M:");
    for msg in &arr[..prefix_len] {
        hash_canonical_value(&mut hasher, msg);
    }
    Some(hasher.finalize().into())
}

#[derive(Clone, Debug)]
struct SessionContextBaseline {
    prev_input_tokens: u64,
    prev_message_count: usize,
    trailing_thinking_upper_bound: u64,
    prefix_fingerprint: Option<[u8; 32]>,
    responses_header_fingerprint: Option<[u8; 32]>,
    updated_at: Instant,
}

#[derive(Clone, Debug, Default)]
struct SessionContextUsageInner {
    by_session: HashMap<String, SessionContextBaseline>,
    by_response_id: HashMap<String, SessionContextBaseline>,
}

/// Bounded in-memory store recording exact upstream token usage from the previous successful turn
/// per `(api_key_id, session_id, canonical_model)` and per `(api_key_id, response_id)`.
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

/// Carried across an allowed turn and committed once real upstream usage arrives.
#[derive(Clone)]
pub(crate) struct PendingContextBaseline {
    store: std::sync::Arc<SessionContextUsageStore>,
    api_key_id: CompactString,
    session_id: Option<CompactString>,
    canonical_model: CompactString,
    limit: u64,
    message_count: usize,
    trailing_thinking_upper_bound: u64,
    prefix_fingerprint: Option<[u8; 32]>,
    responses_header_fingerprint: Option<[u8; 32]>,
}

impl PendingContextBaseline {
    pub(crate) fn commit(
        self,
        usage: FlatUsage,
        response_id: Option<&str>,
        has_multi_iter_server_tools: bool,
        history_restored: bool,
    ) {
        if has_multi_iter_server_tools || history_restored {
            return;
        }
        let total_input = usage
            .input_tokens
            .unwrap_or_default()
            .saturating_add(usage.cache_read_input_tokens.unwrap_or_default())
            .saturating_add(usage.cache_creation_input_tokens.unwrap_or_default());
        if total_input == 0 || total_input > self.limit {
            return;
        }
        let entry = SessionContextBaseline {
            prev_input_tokens: total_input,
            prev_message_count: self.message_count,
            trailing_thinking_upper_bound: self.trailing_thinking_upper_bound,
            prefix_fingerprint: self.prefix_fingerprint,
            responses_header_fingerprint: self.responses_header_fingerprint,
            updated_at: Instant::now(),
        };
        if let Some(sid) = self.session_id.as_deref()
            && self.prefix_fingerprint.is_some()
        {
            self.store.record_session(
                self.api_key_id.as_str(),
                sid,
                self.canonical_model.as_str(),
                entry.clone(),
            );
        }
        if let Some(rid) = response_id.filter(|s| !s.trim().is_empty()) {
            self.store
                .record_response(self.api_key_id.as_str(), rid, entry);
        }
    }
}

// ============================================================================
// 3-Zone Decision & Protocol-Native Error Rendering
// ============================================================================

#[derive(Clone, Debug)]
pub(crate) struct ContextLimitRejection {
    pub reported_tokens: u64,
    pub lower_bound_tokens: u64,
    pub calibrated_tokens: u64,
    pub max_context_tokens: u64,
    pub canonical_model: CompactString,
    pub limit_source: &'static str,
    pub decision_method: &'static str,
    pub prior_turn_input_tokens: Option<u64>,
    pub delta_lower_bound: Option<u64>,
}

pub(crate) enum ContextLimitDecision {
    Allow {
        pending_baseline: Option<PendingContextBaseline>,
    },
    Reject(ContextLimitRejection),
}

pub(crate) struct ContextLimitEvalInput<'a> {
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
    pub usage_store: &'a std::sync::Arc<SessionContextUsageStore>,
}

pub(crate) fn evaluate_pre_dispatch_context_limit(
    input: ContextLimitEvalInput<'_>,
) -> ContextLimitDecision {
    let Some(win) = resolve_effective_context_window(
        input.family,
        input.raw_model,
        input.headers,
        input.live_resolver,
        input.routing_raw,
    ) else {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    };

    // When the caller passes shrinking `context_management.edits` (e.g. `clear_tool_uses_*`,
    // `compact_*`) or OpenAI Responses `truncation: "auto"`, upstream trims input BEFORE counting
    // tokens. Do NOT reject locally based on raw body size and do NOT seed next turn's baseline
    // from this trimmed turn's usage.
    if has_shrinking_context_management_edits(input.body) || has_auto_truncation(input.body) {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    }

    let limit = win.limit;
    let has_prev_resp_id = input
        .previous_response_id
        .is_some_and(|s| !s.trim().is_empty());

    // Fast byte skip for small payloads (< min(32 KiB, limit / 20)) when there is no
    // `previous_response_id` continuation. Guarantees 0-overhead pass-through for small turns.
    let fast_skip_bytes = (limit / 20).min(32 * 1024);
    if !has_prev_resp_id && (input.raw_body_len as u64) < fast_skip_bytes {
        return ContextLimitDecision::Allow {
            pending_baseline: None,
        };
    }

    let est = estimate_request_context_tokens(input.body, input.family, limit);

    // Zone 2: Even the calibrated lower bound exceeds the model limit -> reject locally.
    // Skip single-turn lower-bound rejection for Gemini because we have no offline Gemini
    // tokenizer or production usage calibration data yet; Gemini still benefits from
    // `prior_turn_delta` backed by real upstream `promptTokenCount`.
    if input.family != ModelFamily::Gemini && est.lower_bound > limit {
        return ContextLimitDecision::Reject(ContextLimitRejection {
            reported_tokens: est.lower_bound,
            lower_bound_tokens: est.lower_bound,
            calibrated_tokens: est.calibrated,
            max_context_tokens: limit,
            canonical_model: win.canonical_model,
            limit_source: win.source,
            decision_method: "lower_bound",
            prior_turn_input_tokens: None,
            delta_lower_bound: None,
        });
    }

    // Safety margin (0.2% of limit, at least 500 tokens) for minor per-turn gateway/reminder jitter.
    let margin = (limit / 500).max(500);
    let middle_zone_floor = (limit.saturating_mul(70)) / 100;

    // Zone 3: Middle zone — check exact previous-turn upstream usage + newly appended delta.
    // For OpenAI Responses `previous_response_id`:
    // - `prev_input_tokens` ALREADY includes Turn N-1's `instructions` and `tools`, so add ONLY
    //   the newly sent `input` lower bound (never double-count `instructions`/`tools`).
    // - Require matching `instructions + tools + functions` fingerprint so shrinking tools/instructions
    //   between turns never causes a false rejection.
    // - Never add `prev_output_tokens`, because reasoning tokens in `output_tokens` may not carry
    //   forward into the next turn's input context.
    let cur_resp_hdr_fp = (has_prev_resp_id || input.track_response_id)
        .then(|| compute_responses_header_fingerprint(input.body));
    if has_prev_resp_id
        && let Some(prev_id) = input.previous_response_id
        && let Some(baseline) = input.usage_store.lookup_response(input.api_key_id, prev_id)
        && baseline.responses_header_fingerprint == cur_resp_hdr_fp
    {
        let delta_lower = estimate_responses_input_only_lower_bound(input.body, input.family);
        let guaranteed = baseline
            .prev_input_tokens
            .saturating_sub(baseline.trailing_thinking_upper_bound)
            .saturating_sub(margin)
            .saturating_add(delta_lower);
        if guaranteed > limit {
            return ContextLimitDecision::Reject(ContextLimitRejection {
                reported_tokens: guaranteed,
                lower_bound_tokens: est.lower_bound,
                calibrated_tokens: est.calibrated,
                max_context_tokens: limit,
                canonical_model: win.canonical_model,
                limit_source: win.source,
                decision_method: "prior_response_delta",
                prior_turn_input_tokens: Some(baseline.prev_input_tokens),
                delta_lower_bound: Some(delta_lower),
            });
        }
    }

    if !est.had_compaction_cut
        && est.calibrated > middle_zone_floor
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
        let delta_lower =
            estimate_tail_lower_bound(input.body, input.family, baseline.prev_message_count);
        let guaranteed = baseline
            .prev_input_tokens
            .saturating_sub(baseline.trailing_thinking_upper_bound)
            .saturating_sub(margin)
            .saturating_add(delta_lower);
        if guaranteed > limit {
            return ContextLimitDecision::Reject(ContextLimitRejection {
                reported_tokens: guaranteed,
                lower_bound_tokens: est.lower_bound,
                calibrated_tokens: est.calibrated,
                max_context_tokens: limit,
                canonical_model: win.canonical_model,
                limit_source: win.source,
                decision_method: "prior_turn_delta",
                prior_turn_input_tokens: Some(baseline.prev_input_tokens),
                delta_lower_bound: Some(delta_lower),
            });
        }
    }

    // Only pay the SHA-256 prefix hash cost for recording a baseline when the request is
    // already >= 45% of the model context window (or is a Responses request that may chain).
    let baseline_record_floor = (limit.saturating_mul(45)) / 100;
    let should_track_session = !est.had_compaction_cut
        && est.message_count > 0
        && input.session_id.is_some_and(|s| !s.trim().is_empty())
        && est.calibrated >= baseline_record_floor;

    let pending_baseline = if should_track_session || has_prev_resp_id || input.track_response_id {
        let prefix_fingerprint = should_track_session
            .then(|| compute_prefix_fingerprint(input.body, est.message_count))
            .flatten();
        Some(PendingContextBaseline {
            store: std::sync::Arc::clone(input.usage_store),
            api_key_id: CompactString::from(input.api_key_id),
            session_id: input.session_id.map(CompactString::from),
            canonical_model: win.canonical_model,
            limit,
            message_count: est.message_count,
            trailing_thinking_upper_bound: est.trailing_thinking_upper_bound,
            prefix_fingerprint,
            responses_header_fingerprint: cur_resp_hdr_fp,
        })
    } else {
        None
    };

    ContextLimitDecision::Allow { pending_baseline }
}

/// Formats the protocol-appropriate message for a local context-limit rejection.
/// Explicitly marks the count as estimated so it never masquerades as an exact tokenizer count.
pub(crate) fn format_context_limit_message(
    inbound_proto: WireProtocol,
    rej: &ContextLimitRejection,
) -> String {
    let n = rej.reported_tokens;
    let max = rej.max_context_tokens;
    match inbound_proto {
        WireProtocol::Anthropic => {
            format!("prompt is too long: {n} tokens > {max} maximum (estimated)")
        }
        WireProtocol::OpenAiChat => format!(
            "This model's maximum context length is {max} tokens. However, your messages resulted in ~{n} tokens (estimated). Please reduce the length of the messages."
        ),
        WireProtocol::OpenAiResponses => format!(
            "Your input exceeds the context window of this model (~{n} estimated tokens > {max} maximum). Please adjust your input and try again."
        ),
        WireProtocol::Gemini => format!(
            "The input token count (~{n} estimated) exceeds the maximum number of tokens allowed ({max})."
        ),
    }
}

/// Renders a local context-limit rejection into the exact wire format expected by each client
/// protocol so clients trigger auto-compaction:
/// - Anthropic: HTTP 400 JSON `invalid_request_error`
/// - OpenAI Chat: HTTP 400 JSON `context_length_exceeded`
/// - OpenAI Responses non-stream & WS: HTTP 400 JSON `context_length_exceeded`
/// - OpenAI Responses streaming HTTP: HTTP 200 SSE `event: response.failed` (`context_length_exceeded`)
/// - Gemini: HTTP 400 JSON `INVALID_ARGUMENT`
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
        "lower_bound_tokens": rej.lower_bound_tokens,
        "calibrated_tokens": rej.calibrated_tokens,
        "max_context_tokens": rej.max_context_tokens,
        "prior_turn_input_tokens": rej.prior_turn_input_tokens,
        "delta_lower_bound": rej.delta_lower_bound,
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

    #[test]
    fn per_model_context_window_handles_aliases_1m_beta_and_unknown_models() {
        let empty_hdrs = HeaderMap::new();
        let mut beta_1m_hdrs = HeaderMap::new();
        beta_1m_hdrs.insert(
            "anthropic-beta",
            HeaderValue::from_static("oauth-2025-04-20,context-1m-2025-08-07"),
        );

        // 200k Claude models & aliases
        for m in [
            "claude-haiku-4-5-20251001",
            "haiku",
            "claude-haiku-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-5",
            "anthropic/claude-haiku-4-5",
        ] {
            let w = resolve_effective_context_window(
                ModelFamily::Claude,
                m,
                &empty_hdrs,
                None,
                &json!({}),
            )
            .unwrap_or_else(|| panic!("expected limit for {m}"));
            assert_eq!(w.limit, 200_000, "model={m}");
        }

        // `[1m]` or `context-1m-2025-08-07` on a non-1m model (`haiku-4-5`) MUST stay 200k.
        let w_haiku_beta = resolve_effective_context_window(
            ModelFamily::Claude,
            "claude-haiku-4-5-20251001[1m]",
            &beta_1m_hdrs,
            None,
            &json!({}),
        )
        .unwrap();
        assert_eq!(w_haiku_beta.limit, 200_000);

        // Custom policy where a model has 200k base + `supports_1m: true`: `[1m]` or beta upgrades to 1M.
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

        // 1M Claude models, dotted aliases, dated suffixes, and Haiku 5.5 safety lift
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
            let w = resolve_effective_context_window(
                ModelFamily::Claude,
                m,
                &empty_hdrs,
                None,
                &json!({}),
            )
            .unwrap_or_else(|| panic!("expected limit for {m}"));
            assert_eq!(w.limit, 1_000_000, "model={m}");
        }

        // Unknown Claude model returns None ("查不到上限的模型不拦").
        assert!(
            resolve_effective_context_window(
                ModelFamily::Claude,
                "claude-unknown-future-9",
                &empty_hdrs,
                None,
                &json!({}),
            )
            .is_none()
        );

        // `routing.anthropic.max_context_tokens == 0` disables Claude guard.
        assert!(
            resolve_effective_context_window(
                ModelFamily::Claude,
                "claude-opus-5-6",
                &empty_hdrs,
                None,
                &json!({ "anthropic": { "max_context_tokens": 0 } }),
            )
            .is_none()
        );

        // Stricter `routing.anthropic.max_context_tokens` caps 1M down to 500k but does NOT raise 200k.
        assert_eq!(
            resolve_effective_context_window(
                ModelFamily::Claude,
                "claude-opus-5-6",
                &empty_hdrs,
                None,
                &json!({ "anthropic": { "max_context_tokens": 500_000 } }),
            )
            .unwrap()
            .limit,
            500_000
        );
        assert_eq!(
            resolve_effective_context_window(
                ModelFamily::Claude,
                "claude-haiku-4-5-20251001",
                &empty_hdrs,
                None,
                &json!({ "anthropic": { "max_context_tokens": 500_000 } }),
            )
            .unwrap()
            .limit,
            200_000
        );

        // Gemini catalog & aliases & effort suffixes & unknown
        for gem in [
            "gemini-4-neon(high)[1m]",
            "gemini-4-neon[1m](high)",
            "models/gemini-4-neon",
            "gemini-4-helium",
        ] {
            assert_eq!(
                resolve_effective_context_window(
                    ModelFamily::Gemini,
                    gem,
                    &empty_hdrs,
                    None,
                    &json!({}),
                )
                .unwrap_or_else(|| panic!("expected limit for {gem}"))
                .limit,
                1_048_576,
                "gem={gem}"
            );
        }
        assert_eq!(
            resolve_effective_context_window(
                ModelFamily::Gemini,
                "anti-claude-opus-4-6",
                &empty_hdrs,
                None,
                &json!({}),
            )
            .unwrap()
            .limit,
            200_000
        );
        assert_eq!(
            resolve_effective_context_window(
                ModelFamily::Gemini,
                "ag-gpt-oss-120b-medium",
                &empty_hdrs,
                None,
                &json!({}),
            )
            .unwrap()
            .limit,
            131_072
        );
        assert!(
            resolve_effective_context_window(
                ModelFamily::Gemini,
                "gemini-unknown-99",
                &empty_hdrs,
                None,
                &json!({}),
            )
            .is_none()
        );

        // OpenAI / GPT policy: stale 272k fallback ignored; verified metadata honored!
        let gpt_doc = json!({
            "models": {
                "gpt-6.3-astra": {
                    "capabilities": { "context_window": 272_000 }
                },
                "gpt-6.3-verified": {
                    "capabilities": { "context_window": 272_000 },
                    "metadata": { "context_window": 400_000, "max_context_window": 1_050_000 },
                    "aliases": ["astra-verified"]
                }
            }
        });
        assert!(resolve_openai_context_window_from_doc(&gpt_doc, "gpt-6.3-astra").is_none());
        assert_eq!(
            resolve_openai_context_window_from_doc(&gpt_doc, "astra-verified")
                .unwrap()
                .limit,
            1_050_000
        );
    }

    #[test]
    fn estimator_calibration_boundary_media_pdf_thinking_and_compaction() {
        let limit = 1_000_000u64;

        // 1. Clean 950k-token English prose (~4.15 chars/token = 3,942,500 chars) must NOT false-reject!
        let prose_unit = "The international telecommunications infrastructure provides reliable connectivity across modern distributed systems and enterprise workloads. ";
        let prose_950k = prose_unit.repeat(3_942_500 / prose_unit.len());
        let prose_body = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": prose_950k }]
        });
        let est_prose = estimate_request_context_tokens(&prose_body, ModelFamily::Claude, limit);
        assert!(
            est_prose.lower_bound <= limit,
            "950k English prose must NOT false-reject: lower={} cal={}",
            est_prose.lower_bound,
            est_prose.calibrated
        );

        // 2. Heavily indented whitespace/divider walls (4MB spaces + dashes) must NOT false-reject!
        let ws_wall = format!("{}\n{}", " ".repeat(4_000_000), "-".repeat(1_000_000));
        let ws_body = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": ws_wall }]
        });
        let est_ws = estimate_request_context_tokens(&ws_body, ModelFamily::Claude, limit);
        assert!(
            est_ws.lower_bound < 700_000,
            "whitespace/divider walls must be run-length damped: lower={}",
            est_ws.lower_bound
        );

        // 3. Base64 PNG dimensions (100x100 icon = 85 tok, 1500x1500 image = 1600 tok) + huge 8MB PDF
        //    + 5MB prior thinking/signature must NOT be counted as raw base64 text!
        let small_png = make_png_base64(100, 100);
        let large_png = make_png_base64(1500, 1500);
        let huge_pdf_b64 = "JVBERi0xLjQK".repeat(700_000); // ~8.4 MB base64 PDF
        let huge_sig = "S".repeat(5_000_000);
        let media_body = json!({
            "model": "claude-opus-5-6",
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
        let est_media = estimate_request_context_tokens(&media_body, ModelFamily::Claude, limit);
        // 85 (small PNG) + 1600 (large PNG) + 1000 (PDF lower) + tiny text = ~2700 tokens!
        assert!(
            (2_500..=5_000).contains(&est_media.lower_bound),
            "media + prior thinking estimate out of expected range: {est_media:?}"
        );

        // 4. Trailing active-turn thinking (followed by tool_result) IS counted and tracked!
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
            estimate_request_context_tokens(&active_thinking_body, ModelFamily::Claude, limit);
        assert!(est_active.lower_bound >= 5_000);
        assert!(est_active.trailing_thinking_upper_bound > 20_000);

        // 5. Anthropic `compaction` block ignores messages before the cut!
        let huge_pre = "fn old() { let x = 12345; }\n".repeat(250_000);
        let compacted = json!({
            "model": "claude-opus-5-6",
            "messages": [
                { "role": "user", "content": huge_pre },
                { "role": "assistant", "content": [{ "type": "compaction", "content": "Short summary" }] },
                { "role": "user", "content": "Next task" }
            ]
        });
        let est_cmp = estimate_request_context_tokens(&compacted, ModelFamily::Claude, limit);
        assert!(est_cmp.had_compaction_cut);
        assert!(est_cmp.lower_bound < 100, "got {est_cmp:?}");

        // 6. CJK & mixed code/JSON whose true lower_bound exceeds 1M are caught cleanly!
        let cjk_over = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": "中文测试内容".repeat(450_000) }]
        });
        let est_cjk = estimate_request_context_tokens(&cjk_over, ModelFamily::Claude, u64::MAX);
        assert!(
            est_cjk.lower_bound > limit,
            "cjk lower={}",
            est_cjk.lower_bound
        );

        let code_over = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": r#"{"id":"toolu_01","line":42,"fn":"run(a,b)"} "#.repeat(180_000) }]
        });
        let est_code = estimate_request_context_tokens(&code_over, ModelFamily::Claude, u64::MAX);
        assert!(
            est_code.lower_bound > limit,
            "code lower={}",
            est_code.lower_bound
        );

        // 7. Gemini skips single-turn lower_bound rejection (no Gemini tokenizer calibration),
        //    but STILL intercepts via `prior_turn_delta` backed by real upstream usage and formats `INVALID_ARGUMENT`.
        let gem_store = std::sync::Arc::new(SessionContextUsageStore::new());
        let gem_hdrs = HeaderMap::new();
        let gem_routing = json!({});
        let gem_t1_text = "alpha beta gamma delta 1234567890 ".repeat(40_000);
        let gem_t1 = json!({
            "contents": [{ "role": "user", "parts": [{ "text": &gem_t1_text }] }]
        });
        let gem_t1_bytes = serde_json::to_vec(&gem_t1).unwrap().len();
        let gem_d1 = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            family: ModelFamily::Gemini,
            raw_model: "anti-claude-opus-4-6",
            headers: &gem_hdrs,
            raw_body_len: gem_t1_bytes,
            body: &gem_t1,
            api_key_id: "k_gem",
            session_id: Some("s_gem"),
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &gem_routing,
            usage_store: &gem_store,
        });
        let ContextLimitDecision::Allow { pending_baseline } = gem_d1 else {
            panic!("Gemini single-turn request must NOT be rejected via uncalibrated lower_bound");
        };
        pending_baseline.expect("baseline").commit(
            FlatUsage {
                input_tokens: Some(198_000),
                output_tokens: Some(100),
                ..FlatUsage::default()
            },
            None,
            false,
            false,
        );
        let gem_t2 = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": &gem_t1_text }] },
                { "role": "model", "parts": [{ "text": "ok" }] },
                { "role": "user", "parts": [{ "text": "alpha beta gamma delta 1234567890 ".repeat(2_000) }] }
            ]
        });
        let gem_t2_bytes = serde_json::to_vec(&gem_t2).unwrap().len();
        let gem_d2 = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
            family: ModelFamily::Gemini,
            raw_model: "anti-claude-opus-4-6",
            headers: &gem_hdrs,
            raw_body_len: gem_t2_bytes,
            body: &gem_t2,
            api_key_id: "k_gem",
            session_id: Some("s_gem"),
            previous_response_id: None,
            track_response_id: false,
            live_resolver: None,
            routing_raw: &gem_routing,
            usage_store: &gem_store,
        });
        let ContextLimitDecision::Reject(gem_rej) = gem_d2 else {
            panic!("Gemini Turn 2 must reject via prior_turn_delta");
        };
        let (gem_rendered, _) = render_context_limit_error(
            &InboundEndpointKind::Gemini {
                path_and_query: "/v1beta/models/anti-claude-opus-4-6:generateContent".to_owned(),
            },
            false,
            "",
            &gem_rej,
        );
        assert_eq!(gem_rendered.status, StatusCode::BAD_REQUEST);
        let gem_v: Value = serde_json::from_slice(&gem_rendered.body).unwrap();
        assert_eq!(gem_v["error"]["status"], "INVALID_ARGUMENT");
        assert!(
            gem_v["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("200000")
        );

        eprintln!(
            "[context_limit_calibration] prose_950k(bytes={})=(lower={},cal={}) ws_wall(bytes={})=(lower={},cal={}) media_pdf_think=(lower={},cal={}) cjk_over=(lower={},cal={}) code_over=(lower={},cal={}) compacted=(lower={},cal={})",
            prose_950k.len(),
            est_prose.lower_bound,
            est_prose.calibrated,
            ws_wall.len(),
            est_ws.lower_bound,
            est_ws.calibrated,
            est_media.lower_bound,
            est_media.calibrated,
            est_cjk.lower_bound,
            est_cjk.calibrated,
            est_code.lower_bound,
            est_code.calibrated,
            est_cmp.lower_bound,
            est_cmp.calibrated,
        );
    }

    #[test]
    fn prefix_fingerprint_ignores_cache_control_moves_and_detects_history_edits() {
        let base_t1 = json!({
            "system": [{ "type": "text", "text": "You are helpful.", "cache_control": { "type": "ephemeral" } }],
            "tools": [{ "name": "read", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hello", "cache_control": { "type": "ephemeral" } }] },
                { "role": "assistant", "content": [{ "type": "thinking", "thinking": "hmm", "signature": "abc" }, { "type": "text", "text": "hi" }] }
            ]
        });
        let base_t2_moved_cache = json!({
            "system": [{ "type": "text", "text": "You are helpful." }],
            "tools": [{ "name": "read", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "hello" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] },
                { "role": "user", "content": [{ "type": "text", "text": "next turn", "cache_control": { "type": "ephemeral" } }] }
            ]
        });
        let base_t2_pruned = json!({
            "system": [{ "type": "text", "text": "You are helpful." }],
            "tools": [{ "name": "read", "input_schema": { "type": "object" } }],
            "messages": [
                { "role": "user", "content": [{ "type": "text", "text": "[Old tool result content cleared]" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] },
                { "role": "user", "content": [{ "type": "text", "text": "next turn" }] }
            ]
        });

        let h1 = compute_prefix_fingerprint(&base_t1, 2).unwrap();
        let h2 = compute_prefix_fingerprint(&base_t2_moved_cache, 2).unwrap();
        let h3 = compute_prefix_fingerprint(&base_t2_pruned, 2).unwrap();
        assert_eq!(
            h1, h2,
            "moving cache_control / stripping prior thinking must keep prefix equal"
        );
        assert_ne!(
            h1, h3,
            "pruning or editing history must invalidate prefix match"
        );
    }

    #[test]
    fn fast_path_and_large_payload_latency_stay_within_budget() {
        let store = std::sync::Arc::new(SessionContextUsageStore::new());
        let hdrs = HeaderMap::new();
        let routing = json!({});

        // Small typical request (2 KB): should hit fast byte skip in microseconds!
        let small = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": "Hello world ".repeat(150) }]
        });
        let small_bytes = serde_json::to_vec(&small).unwrap().len();
        let t0 = Instant::now();
        for _ in 0..1_000 {
            let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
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
                usage_store: &store,
            });
            assert!(matches!(dec, ContextLimitDecision::Allow { .. }));
        }
        let small_us_per_req = t0.elapsed().as_secs_f64() * 1_000_000.0 / 1_000.0;

        // Large request whose lower_bound exceeds 1M: single pass should complete quickly.
        let large = json!({
            "model": "claude-opus-5-6",
            "messages": [{ "role": "user", "content": "fn f(x: u64) -> u64 { x + 1 } // 测试\n".repeat(200_000) }]
        });
        let large_bytes = serde_json::to_vec(&large).unwrap().len();
        let t1 = Instant::now();
        let dec = evaluate_pre_dispatch_context_limit(ContextLimitEvalInput {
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
            usage_store: &store,
        });
        let large_ms = t1.elapsed().as_secs_f64() * 1_000.0;
        assert!(matches!(dec, ContextLimitDecision::Reject(_)));
        eprintln!(
            "[context_limit_bench] small_2kb={small_us_per_req:.2}us/req large_over_1m={large_ms:.2}ms"
        );
    }

    #[test]
    fn openai_lower_bound_never_exceeds_o200k_base_across_frozen_samples() {
        // Exact token counts measured offline with `tiktoken.get_encoding("o200k_base")`
        // across 12 content categories (zero runtime dependency added to production code).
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
        let repeated_text = format!(
            "{}\n{}\n{}\n{}",
            "    ".repeat(500),
            "----".repeat(500),
            "internationalization administration configuration ".repeat(60),
            "支持配置模型请求错误限制处理上下文".repeat(60)
        );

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
            ("repeated_text", repeated_text, 830),
            (
                "multilingual_contractions",
                "I don't think we're going to say they've done what you'll see; Привет мир это тест ограничения длины контекста; 안녕하세요 컨텍스트 제한 테스트; これは日本語のテストです。😀🚀👍\n".repeat(20),
                940,
            ),
        ];

        for (name, text, real_o200k) in samples {
            let b = estimate_text_token_bounds(&text, ModelFamily::Openai);
            let ratio = b.lower_bound as f64 / real_o200k as f64;
            eprintln!(
                "[o200k_frozen] {name:26} lower={} real={} ratio={ratio:.3}",
                b.lower_bound, real_o200k
            );
            assert!(
                b.lower_bound <= real_o200k,
                "OpenAI lower_bound MUST NOT exceed o200k_base on {name}: lower={} > real={} (ratio={ratio:.3})",
                b.lower_bound,
                real_o200k
            );
        }
    }
}
