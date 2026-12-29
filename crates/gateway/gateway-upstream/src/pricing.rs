//! Three-layer USD pricing engine SSOT (`override > models.dev > builtin`) & quota sync-flush
//! policy aligned 1:1 with `src/lib/admin/{builtin-rates,price-catalog,pricing}.mjs`
//! (`BUILTIN_PRICE_VERSION` identifies the built-in rate table).

use crate::error::parse_rfc3339_ms;
use arc_swap::ArcSwap;
use gateway_proto::CacheTtl;
use gateway_store::{ApiKeyAuthRecord, WindowQuotaState};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const BUILTIN_PRICE_SOURCE: &str = "builtin";
pub const BUILTIN_PRICE_VERSION: &str = "builtin-2026-12-26";
mod image_billing;
pub use image_billing::*;
pub const UNPRICED_MODEL: &str = "unpriced";
pub const SETTINGS_KEY_MODELS_DEV: &str = "price_catalog_modelsdev";
pub const SETTINGS_KEY_OVERRIDES: &str = "model_price_overrides";
/// Default GPT Image pricing model when `image.model` is omitted (`pricing.mjs:483`).
pub const IMAGE_DEFAULT_PRICE_ID: &str = "gpt-image-2.6-flare";
/// `Date.parse('2027-03-01T00:00:00-08:00')` — GPT-6.2 Ultrafast 3× introductory promotion cutoff.
pub const ULTRAFAST_PROMOTION_END_MS: i64 = 1_803_888_000_000;

const WEB_SEARCH_DEFAULT_USD: f64 = 0.01;
const OPENAI_LONG_CONTEXT_TOKENS: u64 = 272_000;
const GEMINI_LONG_CONTEXT_TOKENS: u64 = 200_000;
const PRICE_DIFF_EPS: f64 = 1e-9;
const MODE_NAMES: [&str; 4] = ["fast", "flex", "priority", "ultrafast"];

const WINDOW_5H_MS: u64 = 5 * 3_600_000;
const WINDOW_1D_MS: u64 = 24 * 3_600_000;
const WINDOW_7D_MS: u64 = 7 * 24 * 3_600_000;
/// Trigger synchronous billing flush when an active rolling window reaches >= 95% of its limit.
const WINDOW_SYNC_FLUSH_RATIO: f64 = 0.95;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenRateBand {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_5m: f64,
    pub cache_1h: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TierBand {
    above: u64,
    rates: TokenRateBand,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct AnthropicModelPrice {
    id: &'static str,
    standard: TokenRateBand,
    fast: Option<TokenRateBand>,
    long_tier: Option<TierBand>,
}

const fn band(
    input: f64,
    output: f64,
    cache_read: f64,
    cache_5m: f64,
    cache_1h: f64,
) -> TokenRateBand {
    TokenRateBand {
        input,
        output,
        cache_read,
        cache_5m,
        cache_1h,
    }
}

/// Official Anthropic list-price snapshot (USD / 1M tokens) matching `builtin-rates.mjs`.
const ANTHROPIC_RATES: &[AnthropicModelPrice] = &[
    AnthropicModelPrice {
        id: "claude-fable-5",
        standard: band(10.0, 50.0, 1.0, 12.5, 20.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-fable-5-1",
        standard: band(10.0, 50.0, 0.25, 12.5, 20.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-fable-5-2",
        standard: band(8.0, 40.0, 0.2, 10.0, 16.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-mythos-5",
        standard: band(10.0, 50.0, 1.0, 12.5, 20.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-mythos-5-1",
        standard: band(10.0, 50.0, 0.25, 12.5, 20.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-mythos-5-2",
        standard: band(8.0, 40.0, 0.2, 10.0, 16.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-5-6",
        standard: band(4.0, 20.0, 0.2, 5.0, 8.0),
        // Fast is Google Cloud only. This table has no channel discriminator.
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-5-5",
        standard: band(4.0, 20.0, 0.2, 5.0, 8.0),
        fast: Some(band(8.0, 40.0, 0.4, 10.0, 16.0)),
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-5",
        standard: band(5.0, 25.0, 0.5, 6.25, 10.0),
        fast: Some(band(10.0, 50.0, 1.0, 12.5, 20.0)),
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4-8",
        standard: band(5.0, 25.0, 0.5, 6.25, 10.0),
        fast: Some(band(10.0, 50.0, 1.0, 12.5, 20.0)),
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4-7",
        standard: band(5.0, 25.0, 0.5, 6.25, 10.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4-6",
        standard: band(5.0, 25.0, 0.5, 6.25, 10.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4-5",
        standard: band(5.0, 25.0, 0.5, 6.25, 10.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4-1",
        standard: band(15.0, 75.0, 1.5, 18.75, 30.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-opus-4",
        standard: band(15.0, 75.0, 1.5, 18.75, 30.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-3-opus",
        standard: band(15.0, 75.0, 1.5, 18.75, 30.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-5-6",
        standard: band(2.0, 10.0, 0.1, 2.5, 4.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-5-5",
        standard: band(2.0, 10.0, 0.1, 2.5, 4.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-5",
        standard: band(2.0, 10.0, 0.2, 2.5, 4.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-4-6",
        standard: band(3.0, 15.0, 0.3, 3.75, 6.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-4-5",
        standard: band(3.0, 15.0, 0.3, 3.75, 6.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-sonnet-4",
        standard: band(3.0, 15.0, 0.3, 3.75, 6.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-3-7-sonnet",
        standard: band(3.0, 15.0, 0.3, 3.75, 6.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-3-5-sonnet",
        standard: band(3.0, 15.0, 0.3, 3.75, 6.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-haiku-5-5",
        standard: band(0.1, 0.5, 0.01, 0.125, 0.2),
        fast: None,
        long_tier: Some(TierBand {
            above: 100_000,
            rates: band(0.5, 2.5, 0.05, 0.625, 1.0),
        }),
    },
    AnthropicModelPrice {
        id: "claude-haiku-4-5",
        standard: band(1.0, 5.0, 0.1, 1.25, 2.0),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-3-5-haiku",
        standard: band(0.8, 4.0, 0.08, 1.0, 1.6),
        fast: None,
        long_tier: None,
    },
    AnthropicModelPrice {
        id: "claude-3-haiku",
        standard: band(0.25, 1.25, 0.03, 0.3, 0.5),
        fast: None,
        long_tier: None,
    },
];

/// `BUILTIN_ALIASES` table matching `builtin-rates.mjs`.
const BUILTIN_ALIASES: &[(&str, &str)] = &[
    ("fable", "claude-fable-5"),
    ("mythos", "claude-mythos-5"),
    ("opus", "claude-opus-5"),
    ("sonnet", "claude-sonnet-5-5"),
    ("haiku", "claude-haiku-4-5-20251001"),
    ("claude-fable-5.1", "claude-fable-5-1"),
    ("claude-fable-5.2", "claude-fable-5-2"),
    ("claude-mythos-5.1", "claude-mythos-5-1"),
    ("claude-mythos-5.2", "claude-mythos-5-2"),
    ("claude-opus-5.5", "claude-opus-5-5"),
    ("claude-sonnet-5.5", "claude-sonnet-5-5"),
    ("claude-opus-5.6", "claude-opus-5-6"),
    ("claude-sonnet-5.6", "claude-sonnet-5-6"),
    ("claude-haiku-5.5", "claude-haiku-5-5"),
    ("claude-haiku-3-5", "claude-3-5-haiku"),
    ("gpt-3.5-turbo-0125", "gpt-3.5-turbo"),
    ("gpt-4-0314", "gpt-4"),
    ("gpt-4-0613", "gpt-4"),
    ("gpt-4-turbo-2024-04-09", "gpt-4-turbo"),
    ("gpt-4.1-2025-04-14", "gpt-4.1"),
    ("gpt-4.1-mini-2025-04-14", "gpt-4.1-mini"),
    ("gpt-4.1-nano-2025-04-14", "gpt-4.1-nano"),
    ("gpt-4o-2024-08-06", "gpt-4o"),
    ("gpt-4o-2024-11-20", "gpt-4o"),
    ("gpt-4o-mini-2024-07-18", "gpt-4o-mini"),
    ("gpt-5-2025-08-07", "gpt-5"),
    ("gpt-5-mini-2025-08-07", "gpt-5-mini"),
    ("gpt-5-nano-2025-08-07", "gpt-5-nano"),
    ("gpt-5-pro-2025-10-06", "gpt-5-pro"),
    ("gpt-5.1-2025-11-13", "gpt-5.1"),
    ("gpt-5.2-2025-12-11", "gpt-5.2"),
    ("gpt-5.2-pro-2025-12-11", "gpt-5.2-pro"),
    ("gpt-5.4-2026-03-05", "gpt-5.4"),
    ("gpt-5.4-mini-2026-03-17", "gpt-5.4-mini"),
    ("gpt-5.4-nano-2026-03-17", "gpt-5.4-nano"),
    ("gpt-5.4-pro-2026-03-05", "gpt-5.4-pro"),
    ("gpt-5.5-2026-04-23", "gpt-5.5"),
    ("gpt-5.5-pro-2026-04-23", "gpt-5.5-pro"),
    ("gpt-image-2.5-flare-2026-09-08", "gpt-image-2.5-flare"),
    (
        "gpt-image-2.5-sunburst-2026-09-08",
        "gpt-image-2.5-sunburst",
    ),
    ("gpt-image-2-2026-04-21", "gpt-image-2"),
    ("gpt-daybreak-blue-latest", "gpt-5.6-sol"),
    ("gpt-daybreak-red-latest", "gpt-5.6-cyber"),
    ("o1-2024-12-17", "o1"),
    ("o1-pro-2025-03-19", "o1-pro"),
    ("o3-2025-04-16", "o3"),
    ("o3-mini-2025-01-31", "o3-mini"),
    ("o3-pro-2025-06-10", "o3-pro"),
    ("o4-mini-2025-04-16", "o4-mini"),
    ("gemini-4-helium", "gemini-helium"),
];

pub fn lookup_builtin_alias(id: &str) -> Option<&'static str> {
    BUILTIN_ALIASES
        .iter()
        .find_map(|&(k, v)| (k == id).then_some(v))
}

/// Optional detailed usage breakdown (explicit 5m/1h cache split & speed mode).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnthropicPricingInput {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub cache_ttl: Option<CacheTtl>,
    pub fast_mode: bool,
}

/// Computed USD breakdown for one Anthropic request, aligned with `UsageLogRow` and `BillingDelta`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnthropicCostBreakdown {
    pub known: bool,
    pub pricing_model: Option<&'static str>,
    pub price_source: Option<&'static str>,
    pub price_version: Option<&'static str>,
    pub speed: &'static str,
    pub long_context: bool,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub input_cost: f64,
    pub output_cost: f64,
    pub cache_read_cost: f64,
    pub cache_creation_5m_cost: f64,
    pub cache_creation_1h_cost: f64,
    pub cache_creation_cost: f64,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub effective_rate_multiplier: f64,
}

#[inline]
fn usd(tokens: u64, per_million: f64) -> f64 {
    if tokens == 0 || per_million <= 0.0 || !per_million.is_finite() {
        return 0.0;
    }
    (tokens as f64 / 1_000_000.0) * per_million
}

#[inline]
pub fn round8(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 1e8).round() / 1e8
}

fn has_ag_vendor_prefix_target(rest: &str) -> bool {
    rest.starts_with("claude-")
        || rest.starts_with("gpt-")
        || rest.starts_with("gemini-")
        || rest.starts_with("chatgpt")
        || rest.starts_with("codex-")
        || (rest.starts_with('o')
            && rest
                .as_bytes()
                .get(1)
                .is_some_and(|b| (b'1'..=b'9').contains(b)))
}

/// Strip vendor prefix (`/`), trailing `[...]` bracket tags, `-fast`, and `ag-` prefix
/// (`price-catalog.mjs:82-94`). Also returns whether a `-fast` suffix was stripped.
fn strip_model_decorations(raw: &str) -> (String, bool) {
    let last_seg = raw.split('/').rfind(|s| !s.is_empty()).unwrap_or("");
    let mut no_bracket = last_seg;
    while no_bracket.ends_with(']') {
        if let Some(open_idx) = no_bracket.rfind('[') {
            no_bracket = &no_bracket[..open_idx];
        } else {
            break;
        }
    }
    let trimmed_lower = no_bracket.trim().to_ascii_lowercase();
    let (without_fast, fast_suffix) = if let Some(stripped) = trimmed_lower.strip_suffix("-fast") {
        (stripped.trim().to_owned(), true)
    } else {
        (trimmed_lower, false)
    };
    let clean = if let Some(rest) = without_fast.strip_prefix("anti-") {
        if rest.starts_with("claude-") {
            rest.to_owned()
        } else {
            without_fast
        }
    } else if let Some(rest) = without_fast.strip_prefix("ag-") {
        if has_ag_vendor_prefix_target(rest) {
            rest.to_owned()
        } else {
            without_fast
        }
    } else {
        without_fast
    };
    (clean, fast_suffix)
}

fn strip_preview_suffix(s: &str) -> &str {
    // Match `/-preview(?:-\d{2}-\d{2})?$/`
    let bytes = s.as_bytes();
    if bytes.len() >= 14 {
        let tb = &bytes[bytes.len() - 14..];
        if tb.starts_with(b"-preview-")
            && tb[9].is_ascii_digit()
            && tb[10].is_ascii_digit()
            && tb[11] == b'-'
            && tb[12].is_ascii_digit()
            && tb[13].is_ascii_digit()
        {
            return &s[..bytes.len() - 14];
        }
    }
    if let Some(rest) = s.strip_suffix("-preview") {
        return rest;
    }
    s
}

/// Strip Antigravity thinking/effort variants (dash or parenthesized) and `-preview(-MM-DD)?` up to 3 passes (`price-catalog.mjs:116-124`).
fn strip_antigravity_variants(id: &str) -> String {
    let mut cur = id.to_owned();
    for _ in 0..3 {
        let mut next: &str = &cur;
        if let Some(open) = next.rfind('(')
            && next.ends_with(')')
            && open > 0
        {
            let inner = next[open + 1..next.len() - 1].trim();
            if matches!(
                inner,
                "minimal"
                    | "min"
                    | "low"
                    | "medium"
                    | "med"
                    | "high"
                    | "xhigh"
                    | "extra-high"
                    | "extra_high"
                    | "max"
                    | "ultra"
                    | "auto"
                    | "adaptive"
                    | "none"
                    | "off"
            ) {
                next = next[..open].trim();
            }
        }
        for suf in [
            "-thinking",
            "-minimal",
            "-low",
            "-medium",
            "-high",
            "-xhigh",
        ] {
            if let Some(s) = next.strip_suffix(suf) {
                next = s;
                break;
            }
        }
        next = strip_preview_suffix(next);
        if next.len() == cur.len() {
            break;
        }
        cur = next.to_owned();
    }
    cur
}

/// Apply `.replace(/-\d{8}$/, '').replace(/-latest$/, '')` (`price-catalog.mjs:129-130`).
fn strip_claude_date_and_latest(id: &str) -> &str {
    let bytes = id.as_bytes();
    let after_date = if bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
    {
        &id[..bytes.len() - 9]
    } else {
        id
    };
    if let Some(rest) = after_date.strip_suffix("-latest") {
        rest
    } else {
        after_date
    }
}

fn find_exact_anthropic_price(candidate: &str) -> Option<&'static AnthropicModelPrice> {
    ANTHROPIC_RATES.iter().find(|p| p.id == candidate)
}

fn push_unique(candidates: &mut Vec<String>, s: String) {
    if !s.is_empty() && !candidates.contains(&s) {
        candidates.push(s);
    }
}

fn expand_claude_candidates(out: &mut Vec<String>, id: &str) {
    let dashed = id.replace('.', "-");
    push_unique(out, dashed.clone());
    push_unique(out, strip_claude_date_and_latest(id).to_owned());
    push_unique(out, strip_claude_date_and_latest(&dashed).to_owned());
}

fn resolve_anthropic_price(raw_model: &str) -> Option<(&'static AnthropicModelPrice, bool)> {
    let (_, fast_suffix) = strip_model_decorations(raw_model);
    let candidates = catalog_id_candidates(raw_model, Some(PricingPlatform::Anthropic));
    for cand in &candidates {
        if let Some(price) = find_exact_anthropic_price(cand) {
            return Some((price, fast_suffix));
        }
    }
    None
}

fn split_cache_creation_tokens(
    cache_creation_tokens: u64,
    cache_creation_5m_tokens: u64,
    cache_creation_1h_tokens: u64,
    cache_ttl: Option<CacheTtl>,
) -> (u64, u64) {
    let mut cache_5m = cache_creation_5m_tokens;
    let mut cache_1h = cache_creation_1h_tokens;
    let cache_total = cache_creation_tokens.max(cache_5m.saturating_add(cache_1h));
    let unsplit = cache_total.saturating_sub(cache_5m.saturating_add(cache_1h));
    if unsplit > 0 {
        if cache_ttl == Some(CacheTtl::OneHour) {
            cache_1h = cache_1h.saturating_add(unsplit);
        } else {
            cache_5m = cache_5m.saturating_add(unsplit);
        }
    }
    (cache_5m, cache_1h)
}

/// Calculate official USD list cost and rate-multiplied `actual_cost` for an Anthropic request.
///
/// Matches `src/lib/admin/pricing.mjs:calculateSingleModelCost`:
/// - `input_tokens` is disjoint from cache read / cache creation tokens.
/// - Unsplit `cache_creation_tokens` defaults to `5m` unless `cache_ttl == Some(CacheTtl::OneHour)`.
/// - `effective_rate_multiplier` defaults to `1.0` if non-finite or `<= 0.0`.
pub fn calculate_anthropic_cost(
    model: &str,
    usage: &AnthropicPricingInput,
    rate_multiplier: f64,
) -> AnthropicCostBreakdown {
    let effective_mult = if rate_multiplier.is_finite() && rate_multiplier > 0.0 {
        rate_multiplier
    } else {
        1.0
    };

    let (cache_5m, cache_1h) = split_cache_creation_tokens(
        usage.cache_creation_tokens,
        usage.cache_creation_5m_tokens,
        usage.cache_creation_1h_tokens,
        usage.cache_ttl,
    );

    let Some((price, fast_from_model)) = resolve_anthropic_price(model) else {
        return AnthropicCostBreakdown {
            known: false,
            speed: "standard",
            cache_creation_5m_tokens: cache_5m,
            cache_creation_1h_tokens: cache_1h,
            effective_rate_multiplier: effective_mult,
            ..Default::default()
        };
    };

    let want_fast = usage.fast_mode || fast_from_model;
    let (mut selected_band, speed) = if want_fast {
        if let Some(fast_band) = price.fast {
            (fast_band, "fast")
        } else {
            (price.standard, "standard")
        }
    } else {
        (price.standard, "standard")
    };

    let prompt_tokens = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(cache_5m)
        .saturating_add(cache_1h);

    let mut long_context = false;
    if let Some(tier) = price.long_tier {
        if prompt_tokens > tier.above {
            selected_band = tier.rates;
            long_context = true;
        }
    }

    let input_cost = usd(usage.input_tokens, selected_band.input);
    let output_cost = usd(usage.output_tokens, selected_band.output);
    let cache_read_cost = usd(usage.cache_read_tokens, selected_band.cache_read);
    let cache_5m_cost = usd(cache_5m, selected_band.cache_5m);
    let cache_1h_cost = usd(cache_1h, selected_band.cache_1h);
    let cache_creation_cost = cache_5m_cost + cache_1h_cost;
    let total_cost = input_cost + output_cost + cache_read_cost + cache_creation_cost;
    let actual_cost = total_cost * effective_mult;

    AnthropicCostBreakdown {
        known: true,
        pricing_model: Some(price.id),
        price_source: Some(BUILTIN_PRICE_SOURCE),
        price_version: Some(BUILTIN_PRICE_VERSION),
        speed,
        long_context,
        cache_creation_5m_tokens: cache_5m,
        cache_creation_1h_tokens: cache_1h,
        input_cost: round8(input_cost),
        output_cost: round8(output_cost),
        cache_read_cost: round8(cache_read_cost),
        cache_creation_5m_cost: round8(cache_5m_cost),
        cache_creation_1h_cost: round8(cache_1h_cost),
        cache_creation_cost: round8(cache_creation_cost),
        total_cost: round8(total_cost),
        actual_cost: round8(actual_cost),
        effective_rate_multiplier: effective_mult,
    }
}

fn active_window_used(win: &WindowQuotaState, duration_ms: u64, now_ms: u64) -> f64 {
    if !win.used.is_finite() || win.used <= 0.0 {
        return 0.0;
    }
    if let Some(start_str) = win.window_start.as_deref() {
        if let Some(start_ms) = parse_rfc3339_ms(start_str) {
            if now_ms.saturating_sub(start_ms) >= duration_ms {
                return 0.0;
            }
        }
    }
    win.used
}

/// Determine whether `BillingDelta::force_sync_flush` must be set to prevent quota oversell:
/// - Total `quota_limit > 0 && quota_used + cost_usd >= quota_limit`;
/// - Request-count quota `quota_requests > 0 && quota_requests_used + requests >= quota_requests`; OR
/// - Any active rolling spend window (`5h`, `1d`, `7d`) with `limit > 0` reaches >= 95% of `limit`.
pub fn should_force_sync_flush(api_key: &ApiKeyAuthRecord, cost_usd: f64, now_ms: u64) -> bool {
    should_force_sync_flush_for_request(api_key, cost_usd, 1, now_ms)
}

/// Request-aware variant of [`should_force_sync_flush`] accounting for `quota_requests` caps.
pub fn should_force_sync_flush_for_request(
    api_key: &ApiKeyAuthRecord,
    cost_usd: f64,
    requests: u64,
    now_ms: u64,
) -> bool {
    let req_limit = api_key.effective_quota_requests();
    let req_delta = i64::try_from(requests).unwrap_or(i64::MAX);
    if req_limit > 0
        && req_delta > 0
        && api_key
            .effective_quota_requests_used()
            .saturating_add(req_delta)
            >= req_limit
    {
        return true;
    }
    if !cost_usd.is_finite() || cost_usd <= 0.0 {
        return false;
    }
    if api_key
        .quota_limit
        .is_some_and(|lim| lim.is_finite() && lim > 0.0 && (api_key.quota_used + cost_usd) >= lim)
    {
        return true;
    }
    for (win, dur_ms) in [
        (&api_key.window_5h, WINDOW_5H_MS),
        (&api_key.window_1d, WINDOW_1D_MS),
        (&api_key.window_7d, WINDOW_7D_MS),
    ] {
        let Some(lim) = win.limit.filter(|&l| l.is_finite() && l > 0.0) else {
            continue;
        };
        let active_used = active_window_used(win, dur_ms, now_ms);
        if (active_used + cost_usd) >= lim * WINDOW_SYNC_FLUSH_RATIO {
            return true;
        }
    }
    false
}

// ============================================================================
// Three-layer pricing engine SSOT (override > models.dev > builtin)
// Aligned with `src/lib/admin/{builtin-rates,price-catalog,pricing}.mjs`.
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PricingPlatform {
    Anthropic,
    OpenAi,
    Google,
}

impl PricingPlatform {
    pub const ALL: [Self; 3] = [Self::Anthropic, Self::OpenAi, Self::Google];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Google => "google",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s {
            "anthropic" => Some(Self::Anthropic),
            "openai" => Some(Self::OpenAi),
            "google" => Some(Self::Google),
            _ => None,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Anthropic => 0,
            Self::OpenAi => 1,
            Self::Google => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TierRateBand {
    pub above: u64,
    #[serde(default)]
    pub unpriced: bool,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_5m: f64,
    pub cache_1h: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageRateBand {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PerCallRates {
    pub web_search: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_request: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_output: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPriceSpec {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_5m: f64,
    pub cache_1h: f64,
    #[serde(default)]
    pub tiers: Vec<TierRateBand>,
    #[serde(default)]
    pub modes: BTreeMap<String, Box<ModelPriceSpec>>,
    #[serde(default)]
    pub per_call: Option<PerCallRates>,
    #[serde(default)]
    pub image: Option<ImageRateBand>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedModelPrice {
    pub id: String,
    pub platform: PricingPlatform,
    pub price: ModelPriceSpec,
    /// `"override" | "models.dev" | "builtin"`
    pub source: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AdvisorIterationUsage {
    pub model: Option<String>,
    pub iterations: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub cache_ttl: Option<CacheTtl>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ImageUsageInput {
    pub model: Option<String>,
    /// True for dedicated Images endpoint rows (no text-model token cost).
    pub only: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: Option<u64>,
    pub text_input_tokens: Option<u64>,
    pub image_input_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_split: Option<(u64, u64)>,
    pub output_text_tokens: Option<u64>,
    pub output_image_tokens: Option<u64>,
}

impl ImageUsageInput {
    /// An omitted cache count keeps the historical full input price, but is
    /// different evidence from an upstream-confirmed zero. A complete split
    /// can also establish the count without a separate total.
    pub fn cache_count_omitted(usage: &Value) -> bool {
        let details = &usage["input_tokens_details"];
        usage["input_tokens"].as_u64().is_some_and(|n| n > 0)
            && ["cached_tokens", "cached_tokens_details"]
                .iter()
                .all(|key| usage[*key].is_null() && details[*key].is_null())
    }

    pub(crate) fn checked_inputs(&self) -> Option<(u64, u64, u64, u64)> {
        let split = self.cached_split;
        let input = self.input_tokens;
        let output = self.output_tokens;
        let text = self.text_input_tokens?;
        let img_in = self.image_input_tokens?;
        let cached = self.cached_input_tokens?;

        if text.checked_add(img_in) != Some(input) || cached > input {
            return None;
        }
        if let Some(total) = self.total_tokens {
            if input.checked_add(output) != Some(total) {
                return None;
            }
        }
        if (self.output_image_tokens.is_some() || self.output_text_tokens.is_some())
            && (self.output_image_tokens != Some(output) || self.output_text_tokens != Some(0))
        {
            return None;
        }

        let (cached_text, cached_image) = if let Some((ct, ci)) = split {
            if ct > text || ci > img_in || ct.checked_add(ci)? != cached {
                return None;
            }
            (ct, ci)
        } else if cached > 0 {
            if img_in == 0 {
                (cached, 0)
            } else if text == 0 {
                (0, cached)
            } else if cached == input {
                (text, img_in)
            } else {
                return None;
            }
        } else {
            (0, 0)
        };

        Some((text, img_in, cached_text, cached_image))
    }

    /// Parse an OpenAI `tool_usage.image_gen` or Images endpoint `usage` JSON object
    /// (`pricing.mjs:494-520`). Returns an unpriceable sentinel (`text_input_tokens: None`)
    /// when required fields are non-integer or negative so `image_cost_from_usage` fails closed.
    pub fn from_usage_json(usage: &Value, model: Option<String>, only: bool) -> Self {
        let Some(obj) = usage.as_object() else {
            return Self {
                model,
                only,
                ..Default::default()
            };
        };
        let Some(input_tokens) = json_safe_u64(obj.get("input_tokens")) else {
            return Self {
                model,
                only,
                ..Default::default()
            };
        };
        let Some(output_tokens) = json_safe_u64(obj.get("output_tokens")) else {
            return Self {
                model,
                only,
                input_tokens,
                ..Default::default()
            };
        };

        let total_tokens = match obj.get("total_tokens") {
            None | Some(Value::Null) => None,
            Some(v) => match json_safe_u64(Some(v)) {
                Some(t) => Some(t),
                None => {
                    return Self {
                        model,
                        only,
                        input_tokens,
                        output_tokens,
                        ..Default::default()
                    };
                }
            },
        };

        let in_details = obj.get("input_tokens_details").and_then(Value::as_object);
        let text_input_tokens = in_details.and_then(|d| json_safe_u64(d.get("text_tokens")));
        let image_input_tokens = in_details.and_then(|d| json_safe_u64(d.get("image_tokens")));
        // Responses reports the cache alongside input_tokens_details. Accept the
        // historical nested shape as a fallback, never add the two together.
        let cache = obj
            .get("cached_tokens")
            .filter(|v| !v.is_null())
            .or_else(|| in_details?.get("cached_tokens"));
        let parts = obj
            .get("cached_tokens_details")
            .filter(|v| !v.is_null())
            .or_else(|| in_details?.get("cached_tokens_details"))
            .filter(|v| !v.is_null());
        let cached_split = parts.and_then(|v| {
            Some((
                json_safe_u64(v.get("cached_text_tokens").or_else(|| v.get("text_tokens")))?,
                json_safe_u64(
                    v.get("cached_image_tokens")
                        .or_else(|| v.get("image_tokens")),
                )?,
            ))
        });
        let cached_input_tokens = match cache {
            _ if parts.is_some() && cached_split.is_none() => None,
            Some(v) if !v.is_null() => json_safe_u64(Some(v)),
            _ if cached_split.is_some() => cached_split.and_then(|(a, b)| a.checked_add(b)),
            // No cache evidence. Price both modalities as uncached and mark
            // the omission separately in the usage log.
            _ => Some(0),
        };
        if cached_input_tokens.is_none() {
            return Self {
                model,
                only,
                input_tokens,
                output_tokens,
                ..Default::default()
            };
        }

        let (output_image_tokens, output_text_tokens) = match obj.get("output_tokens_details") {
            None | Some(Value::Null) => (None, None),
            Some(v) => {
                if let Some(od) = v.as_object() {
                    let img_tok = json_safe_u64(od.get("image_tokens"));
                    // Codex omits the zero text split when image tokens exhaust the output.
                    let txt_tok = match od.get("text_tokens") {
                        None if img_tok == Some(output_tokens) => Some(0),
                        value => json_safe_u64(value),
                    };
                    if img_tok.is_none() || txt_tok.is_none() {
                        // Force fail-closed output modality mismatch.
                        (Some(output_tokens.saturating_add(1)), Some(1))
                    } else {
                        (img_tok, txt_tok)
                    }
                } else {
                    (Some(output_tokens.saturating_add(1)), Some(1))
                }
            }
        };

        Self {
            model,
            only,
            input_tokens,
            output_tokens,
            total_tokens,
            text_input_tokens,
            image_input_tokens,
            cached_input_tokens,
            cached_split,
            output_text_tokens,
            output_image_tokens,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PricingChannelContext {
    pub via: Option<String>,
    pub auth_method: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnifiedPricingInput {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub cache_ttl: Option<CacheTtl>,
    pub web_search_requests: u32,
    pub speed: Option<String>,
    pub service_tier: Option<String>,
    pub advisor_usage: Vec<AdvisorIterationUsage>,
    pub image: Option<ImageUsageInput>,
    pub channel: PricingChannelContext,
    pub openai_write: Option<gateway_ir::OpenAiCacheWrite>,
}

impl UnifiedPricingInput {
    /// Normalize a wire `usage` JSON object (Anthropic disjoint OR OpenAI inclusive `prompt_tokens` /
    /// `input_tokens_details`) into disjoint `UnifiedPricingInput` (`pricing.mjs:136-183`).
    pub fn from_wire_usage_json(usage: &Value) -> Self {
        let Some(obj) = usage
            .get("usage")
            .and_then(Value::as_object)
            .or_else(|| usage.as_object())
        else {
            return Self::default();
        };

        let details = obj
            .get("input_tokens_details")
            .and_then(Value::as_object)
            .or_else(|| obj.get("prompt_tokens_details").and_then(Value::as_object));

        let raw_input = json_positive_u64(obj.get("input_tokens"))
            .or_else(|| json_positive_u64(obj.get("tokens_in")))
            .or_else(|| json_positive_u64(obj.get("prompt_tokens")))
            .unwrap_or(0);
        let output_tokens = json_positive_u64(obj.get("output_tokens"))
            .or_else(|| json_positive_u64(obj.get("tokens_out")))
            .or_else(|| json_positive_u64(obj.get("completion_tokens")))
            .unwrap_or(0);

        let cache_read_opt = json_positive_u64(obj.get("cache_read_tokens"))
            .or_else(|| json_positive_u64(obj.get("cache_read_input_tokens")))
            .or_else(|| details.and_then(|d| json_positive_u64(d.get("cached_tokens"))))
            .or_else(|| json_positive_u64(obj.get("cached_tokens")));

        let cache_create_opt = json_positive_u64(obj.get("cache_creation_tokens"))
            .or_else(|| json_positive_u64(obj.get("cache_creation_input_tokens")))
            .or_else(|| details.and_then(|d| json_positive_u64(d.get("cache_creation_tokens"))))
            .or_else(|| details.and_then(|d| json_positive_u64(d.get("cache_write_tokens"))))
            .or_else(|| {
                if obj.get("cache_creation_input_tokens").is_some() {
                    None
                } else {
                    json_positive_u64(obj.get("cache_write_tokens"))
                }
            });

        let cache_creation_obj = obj.get("cache_creation").and_then(Value::as_object);
        let cache_creation_5m_tokens = json_positive_u64(obj.get("cache_creation_5m_tokens"))
            .or_else(|| {
                cache_creation_obj
                    .and_then(|cc| json_positive_u64(cc.get("ephemeral_5m_input_tokens")))
            })
            .unwrap_or(0);
        let cache_creation_1h_tokens = json_positive_u64(obj.get("cache_creation_1h_tokens"))
            .or_else(|| {
                cache_creation_obj
                    .and_then(|cc| json_positive_u64(cc.get("ephemeral_1h_input_tokens")))
            })
            .unwrap_or(0);

        let is_openai_wire = is_openai_wire_usage_map(obj);
        let cache_read_tokens = cache_read_opt.unwrap_or(0);
        let openai_write = is_openai_wire
            .then(|| gateway_ir::OpenAiCacheWrite::from_details(details, cache_create_opt))
            .flatten();
        let cache_creation_tokens = cache_create_opt
            .or_else(|| openai_write.and_then(|w| w.sum()))
            .unwrap_or(0);
        let input_tokens = if is_openai_wire {
            raw_input
                .saturating_sub(cache_read_tokens)
                .saturating_sub(cache_creation_tokens)
        } else {
            raw_input
        };

        let cache_ttl = parse_cache_ttl_value(obj.get("cache_ttl"));
        let web_search_u64 = obj
            .get("server_tool_use")
            .and_then(Value::as_object)
            .and_then(|stu| json_positive_u64(stu.get("web_search_requests")))
            .or_else(|| json_positive_u64(obj.get("web_search_requests")))
            .unwrap_or(0);
        let web_search_requests = u32::try_from(web_search_u64).unwrap_or(u32::MAX);

        let speed = obj
            .get("speed")
            .and_then(Value::as_str)
            .or_else(|| obj.get("requested_speed").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let service_tier = obj
            .get("service_tier")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let advisor_usage = advisor_usage_from_iterations_json(&Value::Object(obj.clone()));

        Self {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_creation_5m_tokens,
            cache_creation_1h_tokens,
            cache_ttl,
            web_search_requests,
            speed,
            service_tier,
            advisor_usage,
            image: None,
            channel: PricingChannelContext::default(),
            openai_write,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnifiedCostBreakdown {
    pub known: bool,
    pub pricing_model: Option<String>,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
    pub mode: String,
    pub service_tier: Option<String>,
    pub speed: String,
    pub long_context: bool,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
    pub web_search_requests: u32,
    pub input_cost: f64,
    pub output_cost: f64,
    pub cache_read_cost: f64,
    pub cache_creation_5m_cost: f64,
    pub cache_creation_1h_cost: f64,
    pub cache_creation_cost: f64,
    pub web_search_cost: f64,
    pub image_cost: Option<f64>,
    pub advisor_cost: Option<f64>,
    pub total_cost: f64,
    pub actual_cost: f64,
    pub effective_rate_multiplier: f64,
}

impl UnifiedCostBreakdown {
    /// Returns the persisted `usage_logs.pricing_model` value (`UNPRICED_MODEL` when `!known`).
    pub fn db_pricing_model(&self) -> &str {
        if self.known {
            self.pricing_model.as_deref().unwrap_or(UNPRICED_MODEL)
        } else {
            UNPRICED_MODEL
        }
    }
}

/// Result of `PriceCatalog::image_cost_from_usage`, aligned with `pricing.mjs:imageCostFromUsage`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageCostResult {
    pub known: bool,
    pub image_cost: Option<f64>,
    pub image_input_tokens: u64,
    pub image_output_tokens: u64,
    pub pricing_key: Option<String>,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
}

/// Persisted `usage_logs` cost columns aligned 1:1 with `pricing.mjs:costColumnsFromUsage`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersistedCostColumns {
    pub input_cost: Option<f64>,
    pub output_cost: Option<f64>,
    pub cache_read_cost: Option<f64>,
    pub cache_creation_cost: Option<f64>,
    pub web_search_cost: Option<f64>,
    pub image_cost: Option<f64>,
    pub advisor_cost: Option<f64>,
    pub total_cost: Option<f64>,
    pub pricing_model: String,
    pub price_source: Option<String>,
    pub price_version: Option<String>,
    pub service_tier: Option<String>,
    pub speed: Option<String>,
    pub long_context: Option<u8>,
}

/// Admin catalog entry aligned with `price-catalog.mjs:makeEntry`.
#[derive(Clone, Debug, PartialEq)]
pub struct PriceCatalogEntry {
    pub platform: PricingPlatform,
    pub id: String,
    pub name: Option<String>,
    pub context: Option<u64>,
    pub effective: Option<ModelPriceSpec>,
    pub source: Option<String>,
    pub version: Option<String>,
    pub mode_sources: BTreeMap<String, String>,
    pub builtin: Option<ModelPriceSpec>,
    pub models_dev: Option<ModelPriceSpec>,
    pub override_raw: Option<Value>,
    pub override_key: Option<String>,
    pub diff: bool,
}

/// Parsed model row from `models.dev` snapshot (`price-catalog.mjs:parseModelsDev`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelsDevModelRow {
    pub name: Option<String>,
    pub context: Option<u64>,
    pub price: Option<ModelPriceSpec>,
}

/// Parsed `settings['price_catalog_modelsdev']` or raw `models.dev/api.json` payload.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParsedModelsDevSnapshot {
    pub fetched_at: Option<String>,
    pub status: Option<String>,
    pub error: Option<String>,
    pub by_platform: [BTreeMap<String, ModelsDevModelRow>; 3],
}

impl ParsedModelsDevSnapshot {
    pub fn get(&self, platform: PricingPlatform, id: &str) -> Option<&ModelsDevModelRow> {
        self.by_platform[platform.index()].get(id)
    }
}

/// Hot-swappable DB snapshot of `settings['model_price_overrides']` and
/// `settings['price_catalog_modelsdev']`.
#[derive(Clone, Debug, Default)]
pub struct PriceCatalogSnapshot {
    pub overrides_raw: BTreeMap<String, serde_json::Value>,
    pub models_dev_raw: Option<serde_json::Value>,
}

#[derive(Clone, Debug)]
struct StoredOverride {
    key: String,
    raw: Value,
    price: ModelPriceSpec,
    updated_at: Option<String>,
}

#[derive(Clone, Debug)]
struct CompiledCatalog {
    raw: Arc<PriceCatalogSnapshot>,
    models_dev: ParsedModelsDevSnapshot,
    /// Pre-validated overrides per resolved target `PricingPlatform`.
    overrides_by_target: [BTreeMap<String, StoredOverride>; 3],
}

impl CompiledCatalog {
    fn from_snapshot(snapshot: PriceCatalogSnapshot) -> Self {
        let models_dev = snapshot
            .models_dev_raw
            .as_ref()
            .map(parse_models_dev_json)
            .unwrap_or_default();

        let overrides_by_target = std::array::from_fn(|idx| {
            let target_plat = PricingPlatform::ALL[idx];
            let mut map = BTreeMap::new();
            for (k, raw_val) in &snapshot.overrides_raw {
                let effective_plat = override_key_platform(k).unwrap_or(target_plat);
                if let Some(ov) = parse_stored_override(k, raw_val, effective_plat) {
                    map.insert(k.clone(), ov);
                }
            }
            map
        });

        Self {
            raw: Arc::new(snapshot),
            models_dev,
            overrides_by_target,
        }
    }

    fn pick_exact_override(&self, platform: PricingPlatform, id: &str) -> Option<&StoredOverride> {
        let map = &self.overrides_by_target[platform.index()];
        let exact_key = format!("{}/{id}", platform.as_str());
        if let Some(ov) = map.get(&exact_key) {
            return Some(ov);
        }
        let wildcard_plat_key = format!("*/{id}");
        map.get(&wildcard_plat_key)
    }

    fn pick_override(&self, platform: PricingPlatform, id: &str) -> Option<&StoredOverride> {
        let map = &self.overrides_by_target[platform.index()];
        let exact_key = format!("{}/{id}", platform.as_str());
        if let Some(ov) = map.get(&exact_key) {
            return Some(ov);
        }
        let wildcard_model_key = format!("{}/*", platform.as_str());
        if let Some(ov) = map.get(&wildcard_model_key) {
            return Some(ov);
        }
        let wildcard_plat_key = format!("*/{id}");
        map.get(&wildcard_plat_key)
    }

    fn has_exact_layer(&self, platform: PricingPlatform, id: &str) -> bool {
        self.pick_exact_override(platform, id).is_some()
            || self.models_dev.get(platform, id).is_some()
            || has_builtin_model(platform, id)
    }
}

// ============================================================================
// Builtin 3-Platform Rate Tables (Anthropic 28 + OpenAI 59 + Google 20)
// ============================================================================

#[derive(Clone, Copy, Default)]
struct OpenAiExtra {
    flex: Option<(f64, f64, f64)>,
    fast: Option<(f64, f64, f64)>,
    long_standard: Option<(f64, f64, f64)>,
    long_flex: Option<(f64, f64, f64)>,
    long_fast: Option<(f64, f64, f64)>,
    unpriced_long_context: bool,
}

fn unpriced_tier(above: u64) -> TierRateBand {
    TierRateBand {
        above,
        unpriced: true,
        input: 0.0,
        output: 0.0,
        cache_read: 0.0,
        cache_5m: 0.0,
        cache_1h: 0.0,
    }
}

fn openai_from(
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    extra: OpenAiExtra,
) -> ModelPriceSpec {
    let write_ratio = if input > 0.0 {
        cache_write / input
    } else {
        0.0
    };
    let make_spec = |inp: f64, out: f64, cr: f64| -> ModelPriceSpec {
        let w = if write_ratio > 0.0 {
            inp * write_ratio
        } else {
            0.0
        };
        ModelPriceSpec {
            input: inp,
            output: out,
            cache_read: cr,
            cache_5m: w,
            cache_1h: w,
            ..Default::default()
        }
    };
    let make_tier = |inp: f64, out: f64, cr: f64| -> TierRateBand {
        let w = if write_ratio > 0.0 {
            inp * write_ratio
        } else {
            0.0
        };
        TierRateBand {
            above: OPENAI_LONG_CONTEXT_TOKENS,
            unpriced: false,
            input: inp,
            output: out,
            cache_read: cr,
            cache_5m: w,
            cache_1h: w,
        }
    };

    let mut base = make_spec(input, output, cache_read);
    if extra.unpriced_long_context {
        base.tiers = vec![unpriced_tier(OPENAI_LONG_CONTEXT_TOKENS)];
        if let Some((fi, fo, fcr)) = extra.flex {
            let mut m = make_spec(fi, fo, fcr);
            m.tiers = vec![unpriced_tier(OPENAI_LONG_CONTEXT_TOKENS)];
            base.modes.insert("flex".to_owned(), Box::new(m));
        }
        if let Some((pi, po, pcr)) = extra.fast {
            let mut m = make_spec(pi, po, pcr);
            m.tiers = vec![unpriced_tier(OPENAI_LONG_CONTEXT_TOKENS)];
            base.modes.insert("priority".to_owned(), Box::new(m));
        }
        return base;
    }

    if let Some((li, lo, lcr)) = extra.long_standard {
        base.tiers = vec![make_tier(li, lo, lcr)];
    }

    if let Some((fi, fo, fcr)) = extra.flex {
        let mut m = make_spec(fi, fo, fcr);
        if let Some((lfi, lfo, lfcr)) = extra.long_flex {
            m.tiers = vec![make_tier(lfi, lfo, lfcr)];
        } else if extra.long_standard.is_some() {
            m.tiers = vec![unpriced_tier(OPENAI_LONG_CONTEXT_TOKENS)];
        }
        base.modes.insert("flex".to_owned(), Box::new(m));
    }

    if let Some((pi, po, pcr)) = extra.fast {
        let mut m = make_spec(pi, po, pcr);
        if let Some((lpi, lpo, lpcr)) = extra.long_fast {
            m.tiers = vec![make_tier(lpi, lpo, lpcr)];
        } else if extra.long_standard.is_some() {
            m.tiers = vec![unpriced_tier(OPENAI_LONG_CONTEXT_TOKENS)];
        }
        base.modes.insert("priority".to_owned(), Box::new(m));
    }

    base
}

// https://developers.openai.com/api/docs/pricing.md (2026-12-26)
// Fast doubles each context band. Only models in the Flex table get the half-rate band.
fn openai_gpt6(input: f64, output: f64, cache_read: f64, flex: bool) -> ModelPriceSpec {
    openai_from(
        input,
        output,
        cache_read,
        input * 1.25,
        OpenAiExtra {
            flex: flex.then_some((input * 0.5, output * 0.5, cache_read * 0.5)),
            fast: Some((input * 2.0, output * 2.0, cache_read * 2.0)),
            long_standard: Some((input * 2.0, output * 1.5, cache_read * 2.0)),
            long_flex: flex.then_some((input, output * 0.75, cache_read)),
            long_fast: Some((input * 4.0, output * 3.0, cache_read * 4.0)),
            ..Default::default()
        },
    )
}

fn gpt_image_spec() -> ModelPriceSpec {
    ModelPriceSpec {
        input: 5.0,
        output: 0.0,
        cache_read: 1.25,
        cache_5m: 0.0,
        cache_1h: 0.0,
        tiers: Vec::new(),
        modes: BTreeMap::new(),
        per_call: None,
        image: Some(ImageRateBand {
            input: 8.0,
            output: 30.0,
            cache_read: 2.0,
        }),
    }
}

fn gemini_spec(
    input: f64,
    output: f64,
    cache_read: f64,
    long_tier: Option<(f64, f64, f64)>,
) -> ModelPriceSpec {
    let tiers = long_tier
        .map(|(li, lo, lcr)| {
            vec![TierRateBand {
                above: GEMINI_LONG_CONTEXT_TOKENS,
                unpriced: false,
                input: li,
                output: lo,
                cache_read: lcr,
                cache_5m: li,
                cache_1h: li,
            }]
        })
        .unwrap_or_default();
    ModelPriceSpec {
        input,
        output,
        cache_read,
        cache_5m: input,
        cache_1h: input,
        tiers,
        modes: BTreeMap::new(),
        per_call: None,
        image: None,
    }
}

fn anthropic_builtin_map() -> &'static BTreeMap<&'static str, ModelPriceSpec> {
    static MAP: OnceLock<BTreeMap<&'static str, ModelPriceSpec>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = BTreeMap::new();
        for p in ANTHROPIC_RATES {
            let mut modes = BTreeMap::new();
            if let Some(fast) = p.fast {
                modes.insert(
                    "fast".to_owned(),
                    Box::new(ModelPriceSpec {
                        input: fast.input,
                        output: fast.output,
                        cache_read: fast.cache_read,
                        cache_5m: fast.cache_5m,
                        cache_1h: fast.cache_1h,
                        ..Default::default()
                    }),
                );
            }
            let tiers = p
                .long_tier
                .map(|t| {
                    vec![TierRateBand {
                        above: t.above,
                        unpriced: false,
                        input: t.rates.input,
                        output: t.rates.output,
                        cache_read: t.rates.cache_read,
                        cache_5m: t.rates.cache_5m,
                        cache_1h: t.rates.cache_1h,
                    }]
                })
                .unwrap_or_default();
            m.insert(
                p.id,
                ModelPriceSpec {
                    input: p.standard.input,
                    output: p.standard.output,
                    cache_read: p.standard.cache_read,
                    cache_5m: p.standard.cache_5m,
                    cache_1h: p.standard.cache_1h,
                    tiers,
                    modes,
                    per_call: Some(PerCallRates {
                        web_search: Some(WEB_SEARCH_DEFAULT_USD),
                        ..Default::default()
                    }),
                    image: None,
                },
            );
        }
        m
    })
}

fn openai_builtin_map() -> &'static BTreeMap<&'static str, ModelPriceSpec> {
    static MAP: OnceLock<BTreeMap<&'static str, ModelPriceSpec>> = OnceLock::new();
    MAP.get_or_init(|| {
        let rows: &[(&str, ModelPriceSpec)] = &[
            ("gpt-6.3-astra", openai_gpt6(8.0, 40.0, 0.4, false)),
            ("gpt-6.2-astra", openai_gpt6(8.0, 40.0, 0.4, false)),
            ("gpt-6.2-sol", openai_gpt6(2.0, 10.0, 0.1, false)),
            ("gpt-6-astra", openai_gpt6(10.0, 50.0, 1.0, true)),
            ("gpt-6.1-sol", openai_gpt6(2.0, 10.0, 0.1, true)),
            ("gpt-6.1-terra", openai_gpt6(1.0, 5.0, 0.05, true)),
            ("gpt-6-sol", openai_gpt6(2.0, 10.0, 0.2, true)),
            ("gpt-6-luna", openai_gpt6(0.1, 0.5, 0.01, true)),
            (
                "gpt-5.6-sol",
                openai_from(
                    5.0,
                    30.0,
                    0.5,
                    6.25,
                    OpenAiExtra {
                        flex: Some((2.5, 15.0, 0.25)),
                        fast: Some((10.0, 60.0, 1.0)),
                        long_standard: Some((10.0, 45.0, 1.0)),
                        long_flex: Some((5.0, 22.5, 0.5)),
                        long_fast: Some((20.0, 90.0, 2.0)),
                        unpriced_long_context: false,
                    },
                ),
            ),
            (
                "gpt-5.6-terra",
                openai_from(
                    2.0,
                    12.0,
                    0.2,
                    2.5,
                    OpenAiExtra {
                        flex: Some((1.0, 6.0, 0.1)),
                        fast: Some((4.0, 24.0, 0.4)),
                        long_standard: Some((4.0, 18.0, 0.4)),
                        long_flex: Some((2.0, 9.0, 0.2)),
                        long_fast: Some((8.0, 36.0, 0.8)),
                        unpriced_long_context: false,
                    },
                ),
            ),
            (
                "gpt-5.6-luna",
                openai_from(
                    0.2,
                    1.2,
                    0.02,
                    0.25,
                    OpenAiExtra {
                        flex: Some((0.1, 0.6, 0.01)),
                        fast: Some((0.4, 2.4, 0.04)),
                        long_standard: Some((0.4, 1.8, 0.04)),
                        long_flex: Some((0.2, 0.9, 0.02)),
                        long_fast: Some((0.8, 3.6, 0.08)),
                        unpriced_long_context: false,
                    },
                ),
            ),
            (
                "gpt-5.6",
                openai_from(
                    5.0,
                    30.0,
                    0.5,
                    6.25,
                    OpenAiExtra {
                        flex: Some((2.5, 15.0, 0.25)),
                        fast: Some((10.0, 60.0, 1.0)),
                        long_standard: Some((10.0, 45.0, 1.0)),
                        long_flex: Some((5.0, 22.5, 0.5)),
                        long_fast: Some((20.0, 90.0, 2.0)),
                        unpriced_long_context: false,
                    },
                ),
            ),
            (
                "gpt-5.5-pro",
                openai_from(
                    30.0,
                    180.0,
                    0.0,
                    0.0,
                    OpenAiExtra {
                        flex: Some((15.0, 90.0, 0.0)),
                        long_standard: Some((60.0, 270.0, 0.0)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.5",
                openai_from(
                    5.0,
                    30.0,
                    0.5,
                    0.0,
                    OpenAiExtra {
                        flex: Some((2.5, 15.0, 0.25)),
                        fast: Some((12.5, 75.0, 1.25)),
                        long_standard: Some((10.0, 45.0, 1.0)),
                        long_flex: Some((5.0, 22.5, 0.5)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.4-mini",
                openai_from(
                    0.75,
                    4.5,
                    0.075,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.375, 2.25, 0.0375)),
                        fast: Some((1.5, 9.0, 0.15)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.4-nano",
                openai_from(
                    0.2,
                    1.25,
                    0.02,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.1, 0.625, 0.01)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.4-pro",
                openai_from(
                    30.0,
                    180.0,
                    0.0,
                    0.0,
                    OpenAiExtra {
                        flex: Some((15.0, 90.0, 0.0)),
                        long_standard: Some((60.0, 270.0, 0.0)),
                        long_flex: Some((30.0, 135.0, 0.0)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.4",
                openai_from(
                    2.5,
                    15.0,
                    0.25,
                    0.0,
                    OpenAiExtra {
                        flex: Some((1.25, 7.5, 0.13)),
                        fast: Some((5.0, 30.0, 0.5)),
                        long_standard: Some((5.0, 22.5, 0.5)),
                        long_flex: Some((2.5, 11.25, 0.25)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.3-codex",
                openai_from(
                    1.75,
                    14.0,
                    0.175,
                    0.0,
                    OpenAiExtra {
                        fast: Some((3.5, 28.0, 0.35)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.2-pro",
                openai_from(21.0, 168.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.2",
                openai_from(
                    1.75,
                    14.0,
                    0.175,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.875, 7.0, 0.0875)),
                        fast: Some((3.5, 28.0, 0.35)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.1",
                openai_from(
                    1.25,
                    10.0,
                    0.125,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.625, 5.0, 0.0625)),
                        fast: Some((2.5, 20.0, 0.25)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5-mini",
                openai_from(
                    0.25,
                    2.0,
                    0.025,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.125, 1.0, 0.0125)),
                        fast: Some((0.45, 3.6, 0.045)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5-nano",
                openai_from(
                    0.05,
                    0.4,
                    0.005,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.025, 0.2, 0.0025)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5-pro",
                openai_from(15.0, 120.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5",
                openai_from(
                    1.25,
                    10.0,
                    0.125,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.625, 5.0, 0.0625)),
                        fast: Some((2.5, 20.0, 0.25)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4.1-mini",
                openai_from(
                    0.4,
                    1.6,
                    0.1,
                    0.0,
                    OpenAiExtra {
                        fast: Some((0.7, 2.8, 0.175)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4.1-nano",
                openai_from(
                    0.1,
                    0.4,
                    0.025,
                    0.0,
                    OpenAiExtra {
                        fast: Some((0.2, 0.8, 0.05)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4.1",
                openai_from(
                    2.0,
                    8.0,
                    0.5,
                    0.0,
                    OpenAiExtra {
                        fast: Some((3.5, 14.0, 0.875)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4o-2024-05-13",
                openai_from(
                    5.0,
                    15.0,
                    0.0,
                    0.0,
                    OpenAiExtra {
                        fast: Some((8.75, 26.25, 0.0)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4o-mini",
                openai_from(
                    0.15,
                    0.6,
                    0.075,
                    0.0,
                    OpenAiExtra {
                        fast: Some((0.25, 1.0, 0.125)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4o",
                openai_from(
                    2.5,
                    10.0,
                    1.25,
                    0.0,
                    OpenAiExtra {
                        fast: Some((4.25, 17.0, 2.125)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "o1-pro",
                openai_from(150.0, 600.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "o1",
                openai_from(15.0, 60.0, 7.5, 0.0, OpenAiExtra::default()),
            ),
            (
                "o3-pro",
                openai_from(20.0, 80.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "o3-mini",
                openai_from(1.1, 4.4, 0.55, 0.0, OpenAiExtra::default()),
            ),
            (
                "o3",
                openai_from(
                    2.0,
                    8.0,
                    0.5,
                    0.0,
                    OpenAiExtra {
                        flex: Some((1.0, 4.0, 0.25)),
                        fast: Some((3.5, 14.0, 0.875)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "o4-mini",
                openai_from(
                    1.1,
                    4.4,
                    0.275,
                    0.0,
                    OpenAiExtra {
                        flex: Some((0.55, 2.2, 0.138)),
                        fast: Some((2.0, 8.0, 0.5)),
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-4-turbo",
                openai_from(10.0, 30.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-4",
                openai_from(30.0, 60.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-3.5-turbo-instruct",
                openai_from(1.5, 2.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-3.5-turbo-1106",
                openai_from(1.0, 2.0, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-3.5-turbo",
                openai_from(0.5, 1.5, 0.0, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.1-codex-mini",
                openai_from(0.25, 2.0, 0.025, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.3-chat-latest",
                openai_from(1.75, 14.0, 0.175, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.6-cyber",
                openai_from(
                    12.5,
                    75.0,
                    1.25,
                    15.625,
                    OpenAiExtra {
                        unpriced_long_context: true,
                        ..Default::default()
                    },
                ),
            ),
            (
                "gpt-5.5-cyber",
                openai_from(
                    12.5,
                    75.0,
                    1.25,
                    0.0,
                    OpenAiExtra {
                        unpriced_long_context: true,
                        ..Default::default()
                    },
                ),
            ),
            (
                "chat-latest",
                openai_from(5.0, 30.0, 0.5, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5-codex",
                openai_from(1.25, 10.0, 0.125, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.1-codex",
                openai_from(1.25, 10.0, 0.125, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.1-codex-max",
                openai_from(1.25, 10.0, 0.125, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5-chat-latest",
                openai_from(1.25, 10.0, 0.125, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.1-chat-latest",
                openai_from(1.25, 10.0, 0.125, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.2-codex",
                openai_from(1.75, 14.0, 0.175, 0.0, OpenAiExtra::default()),
            ),
            (
                "gpt-5.2-chat-latest",
                openai_from(1.75, 14.0, 0.175, 0.0, OpenAiExtra::default()),
            ),
            ("gpt-image-2.6-flare", gpt_image_spec()),
            ("gpt-image-2.6-sunburst", gpt_image_spec()),
            ("gpt-image-2.5-flare", gpt_image_spec()),
            ("gpt-image-2.5-sunburst", gpt_image_spec()),
            ("gpt-image-2", gpt_image_spec()),
            (
                "gpt-oss-120b",
                openai_from(0.15, 0.6, 0.075, 0.0, OpenAiExtra::default()),
            ),
        ];
        rows.iter().cloned().collect()
    })
}

fn google_builtin_map() -> &'static BTreeMap<&'static str, ModelPriceSpec> {
    static MAP: OnceLock<BTreeMap<&'static str, ModelPriceSpec>> = OnceLock::new();
    MAP.get_or_init(|| {
        // Google Standard, 2026-12-19. No published cache rate for these image models.
        let banana = |input, output, image_output| ModelPriceSpec {
            image: Some(ImageRateBand {
                input,
                output: image_output,
                cache_read: 0.0,
            }),
            ..gemini_spec(input, output, 0.0, None)
        };
        let rows: &[(&str, ModelPriceSpec)] = &[
            ("gemini-3.1-flash-image", banana(0.50, 3.0, 60.0)),
            ("gemini-nano-banana-3", banana(1.50, 7.50, 30.0)),
            (
                "gemini-2.5-pro",
                gemini_spec(1.25, 10.0, 0.125, Some((2.5, 15.0, 0.25))),
            ),
            ("gemini-2.5-flash", gemini_spec(0.3, 2.5, 0.03, None)),
            ("gemini-2.5-flash-lite", gemini_spec(0.1, 0.4, 0.01, None)),
            ("gemini-2.0-flash", gemini_spec(0.1, 0.4, 0.025, None)),
            (
                "gemini-2.0-flash-lite",
                gemini_spec(0.075, 0.3, 0.01875, None),
            ),
            (
                "gemini-3-pro",
                gemini_spec(2.0, 12.0, 0.2, Some((4.0, 18.0, 0.4))),
            ),
            (
                "gemini-3.1-pro",
                gemini_spec(2.0, 12.0, 0.2, Some((4.0, 18.0, 0.4))),
            ),
            ("gemini-3-flash", gemini_spec(0.5, 3.0, 0.05, None)),
            ("gemini-3.1-flash-lite", gemini_spec(0.25, 1.5, 0.025, None)),
            ("gemini-3.5-flash-lite", gemini_spec(0.25, 1.5, 0.025, None)),
            ("gemini-3.6-flash", gemini_spec(0.5, 3.0, 0.05, None)),
            ("gemini-3.7-flash", gemini_spec(0.5, 3.0, 0.05, None)),
            ("gemini-3.8-flash", gemini_spec(0.5, 3.0, 0.05, None)),
            ("gemini-4-neon", gemini_spec(3.0, 15.0, 0.15, None)),
            ("gemini-4-argon", gemini_spec(4.0, 20.0, 0.2, None)),
            ("gemini-4-carbon", gemini_spec(4.0, 20.0, 0.2, None)),
            ("gemini-4-hydrogen", gemini_spec(1.5, 7.5, 0.075, None)),
            ("gemini-helium", gemini_spec(1.5, 7.5, 0.075, None)),
        ];
        rows.iter().cloned().collect()
    })
}

fn builtin_map_for(platform: PricingPlatform) -> &'static BTreeMap<&'static str, ModelPriceSpec> {
    match platform {
        PricingPlatform::Anthropic => anthropic_builtin_map(),
        PricingPlatform::OpenAi => openai_builtin_map(),
        PricingPlatform::Google => google_builtin_map(),
    }
}

fn has_builtin_model(platform: PricingPlatform, id: &str) -> bool {
    builtin_map_for(platform).contains_key(id)
}

fn is_ultrafast_model(id: &str) -> bool {
    matches!(
        id,
        "gpt-6.2-astra" | "gpt-6.2-sol" | "gpt-6-astra" | "gpt-6.1-sol"
    )
}

/// Resolve the builtin price spec for `(platform, id)` at `at_ms`, synthesizing the `ultrafast`
/// mode band (`3×` promotional rate on `gpt-6.2-*` before `ULTRAFAST_PROMOTION_END_MS`, `6×` otherwise)
/// matching `builtin-rates.mjs:425-434`.
pub fn builtin_rate(platform: PricingPlatform, id: &str, at_ms: i64) -> Option<ModelPriceSpec> {
    let mut price = builtin_map_for(platform).get(id)?.clone();
    if platform == PricingPlatform::OpenAi && is_ultrafast_model(id) {
        let mult = if id.starts_with("gpt-6.2-") && at_ms < ULTRAFAST_PROMOTION_END_MS {
            3.0
        } else {
            6.0
        };
        let tiers = price
            .tiers
            .iter()
            .map(|tier| TierRateBand {
                above: tier.above,
                unpriced: tier.unpriced,
                input: tier.input * mult,
                output: tier.output * mult,
                cache_read: tier.cache_read * mult,
                cache_5m: tier.cache_5m * mult,
                cache_1h: tier.cache_1h * mult,
            })
            .collect();
        let ultrafast = ModelPriceSpec {
            input: price.input * mult,
            output: price.output * mult,
            cache_read: price.cache_read * mult,
            cache_5m: price.cache_5m * mult,
            cache_1h: price.cache_1h * mult,
            tiers,
            modes: BTreeMap::new(),
            per_call: None,
            image: None,
        };
        price
            .modes
            .insert("ultrafast".to_owned(), Box::new(ultrafast));
    }
    Some(price)
}

/// Detect model platform matching `price-catalog.mjs:platformOfModel`.
pub fn platform_of_model(raw: &str) -> Option<PricingPlatform> {
    let (id, _) = strip_model_decorations(raw);
    if id.is_empty() {
        return None;
    }
    if matches!(
        id.as_str(),
        "fable" | "mythos" | "opus" | "sonnet" | "haiku"
    ) || id.starts_with("claude-")
    {
        return Some(PricingPlatform::Anthropic);
    }
    if has_builtin_model(PricingPlatform::Anthropic, &id) {
        return Some(PricingPlatform::Anthropic);
    }
    let aliased = lookup_builtin_alias(&id);
    if aliased.is_some_and(|a| has_builtin_model(PricingPlatform::Anthropic, a)) {
        return Some(PricingPlatform::Anthropic);
    }
    if has_builtin_model(PricingPlatform::Google, &id) {
        return Some(PricingPlatform::Google);
    }
    if aliased.is_some_and(|a| has_builtin_model(PricingPlatform::Google, a)) {
        return Some(PricingPlatform::Google);
    }
    if id.starts_with("gemini-") {
        return Some(PricingPlatform::Google);
    }
    if has_builtin_model(PricingPlatform::OpenAi, &id) {
        return Some(PricingPlatform::OpenAi);
    }
    if aliased.is_some_and(|a| has_builtin_model(PricingPlatform::OpenAi, a)) {
        return Some(PricingPlatform::OpenAi);
    }
    if id.starts_with("gpt-")
        || id.starts_with("chatgpt")
        || id.starts_with("codex-")
        || id == "chat-latest"
        || (id.starts_with('o')
            && id
                .as_bytes()
                .get(1)
                .is_some_and(|b| (b'1'..=b'9').contains(b)))
    {
        return Some(PricingPlatform::OpenAi);
    }
    None
}

/// Build ordered canonical ID candidates matching `price-catalog.mjs:catalogIdCandidates`.
pub fn catalog_id_candidates(raw: &str, platform: Option<PricingPlatform>) -> Vec<String> {
    let (id, _) = strip_model_decorations(raw);
    if id.is_empty() {
        return Vec::new();
    }
    let plat = platform.or_else(|| platform_of_model(&id));
    let mut out = Vec::with_capacity(8);
    push_unique(&mut out, id.clone());
    let stripped_variant = strip_antigravity_variants(&id);
    if stripped_variant != id {
        push_unique(&mut out, stripped_variant.clone());
    }
    if plat == Some(PricingPlatform::Anthropic) || plat.is_none() {
        expand_claude_candidates(&mut out, &id);
        if stripped_variant != id {
            expand_claude_candidates(&mut out, &stripped_variant);
        }
    }
    let extras: Vec<&'static str> = out.iter().filter_map(|c| lookup_builtin_alias(c)).collect();
    for alias in extras {
        push_unique(&mut out, alias.to_owned());
        if plat == Some(PricingPlatform::Anthropic) || plat.is_none() {
            expand_claude_candidates(&mut out, alias);
        }
        if let Some(nested) = lookup_builtin_alias(alias) {
            push_unique(&mut out, nested.to_owned());
        }
    }
    out
}

// ============================================================================
// Validation, FillLeaf, FillPrice, Models.dev & Override Parsing
// ============================================================================

#[inline]
fn is_rate(v: Option<&Value>) -> Option<f64> {
    let n = v?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

#[inline]
fn json_positive_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(u) = v.as_u64() {
        return (u > 0).then_some(u);
    }
    let f = v.as_f64()?;
    (f.is_finite() && f > 0.0).then_some(f as u64)
}

#[inline]
fn json_safe_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(u) = v.as_u64() {
        return (u <= 9_007_199_254_740_991).then_some(u);
    }
    let f = v.as_f64()?;
    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= 9_007_199_254_740_991.0 {
        Some(f as u64)
    } else {
        None
    }
}

fn is_openai_wire_usage_map(obj: &Map<String, Value>) -> bool {
    let has_anthropic = obj
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || obj.get("cache_read_tokens").is_some_and(|v| !v.is_null())
        || obj
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null())
        || obj.get("cache_creation").is_some_and(Value::is_object);
    if has_anthropic {
        return false;
    }
    obj.get("prompt_tokens").is_some_and(|v| !v.is_null())
        || obj
            .get("input_tokens_details")
            .is_some_and(|v| !v.is_null())
        || obj
            .get("prompt_tokens_details")
            .is_some_and(|v| !v.is_null())
        || obj
            .get("output_tokens_details")
            .is_some_and(|v| !v.is_null())
        || obj
            .get("completion_tokens_details")
            .is_some_and(|v| !v.is_null())
        || obj.get("cached_tokens").is_some_and(|v| !v.is_null())
        || obj.get("cache_write_tokens").is_some_and(|v| !v.is_null())
        || obj.get("reasoning_tokens").is_some_and(|v| !v.is_null())
}

fn parse_cache_ttl_value(v: Option<&Value>) -> Option<CacheTtl> {
    match v.and_then(Value::as_str)?.trim() {
        "1h" => Some(CacheTtl::OneHour),
        "5m" => Some(CacheTtl::FiveMin),
        _ => None,
    }
}

/// Extract per-model `advisor_message` usage from `usage.iterations` or persisted `usage.advisor_usage`
/// (`pricing.mjs:70-130`).
pub fn advisor_usage_from_iterations_json(usage: &Value) -> Vec<AdvisorIterationUsage> {
    let Some(obj) = usage
        .get("usage")
        .and_then(Value::as_object)
        .or_else(|| usage.as_object())
    else {
        return Vec::new();
    };

    if let Some(iterations) = obj.get("iterations").and_then(Value::as_array) {
        if !iterations.is_empty() {
            let mut order: Vec<String> = Vec::new();
            let mut by_model: BTreeMap<String, AdvisorIterationUsage> = BTreeMap::new();
            for entry in iterations {
                let Some(eobj) = entry.as_object() else {
                    continue;
                };
                if eobj.get("type").and_then(Value::as_str) != Some("advisor_message") {
                    continue;
                }
                let model = eobj
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let key = model.clone().unwrap_or_default();
                let cc_obj = eobj.get("cache_creation").and_then(Value::as_object);
                let raw_5m = json_positive_u64(eobj.get("cache_creation_5m_tokens"))
                    .or_else(|| {
                        cc_obj.and_then(|cc| json_positive_u64(cc.get("ephemeral_5m_input_tokens")))
                    })
                    .unwrap_or(0);
                let raw_1h = json_positive_u64(eobj.get("cache_creation_1h_tokens"))
                    .or_else(|| {
                        cc_obj.and_then(|cc| json_positive_u64(cc.get("ephemeral_1h_input_tokens")))
                    })
                    .unwrap_or(0);
                let raw_create = json_positive_u64(eobj.get("cache_creation_tokens"))
                    .or_else(|| json_positive_u64(eobj.get("cache_creation_input_tokens")))
                    .unwrap_or(0);
                let ttl = parse_cache_ttl_value(eobj.get("cache_ttl"));
                let (c5m, c1h) = split_cache_creation_tokens(raw_create, raw_5m, raw_1h, ttl);
                let cache_create = raw_create.max(raw_5m.saturating_add(raw_1h));

                if !by_model.contains_key(&key) {
                    order.push(key.clone());
                    by_model.insert(
                        key.clone(),
                        AdvisorIterationUsage {
                            model,
                            ..Default::default()
                        },
                    );
                }
                if let Some(acc) = by_model.get_mut(&key) {
                    acc.iterations = acc.iterations.saturating_add(1);
                    acc.input_tokens = acc
                        .input_tokens
                        .saturating_add(json_positive_u64(eobj.get("input_tokens")).unwrap_or(0));
                    acc.output_tokens = acc
                        .output_tokens
                        .saturating_add(json_positive_u64(eobj.get("output_tokens")).unwrap_or(0));
                    let cr = json_positive_u64(eobj.get("cache_read_tokens"))
                        .or_else(|| json_positive_u64(eobj.get("cache_read_input_tokens")))
                        .unwrap_or(0);
                    acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(cr);
                    acc.cache_creation_tokens =
                        acc.cache_creation_tokens.saturating_add(cache_create);
                    acc.cache_creation_5m_tokens = acc.cache_creation_5m_tokens.saturating_add(c5m);
                    acc.cache_creation_1h_tokens = acc.cache_creation_1h_tokens.saturating_add(c1h);
                }
            }
            return order
                .into_iter()
                .filter_map(|k| by_model.remove(&k))
                .collect();
        }
    }

    let Some(stored) = obj.get("advisor_usage").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(stored.len());
    for entry in stored {
        let Some(eobj) = entry.as_object() else {
            continue;
        };
        let model = eobj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let cc_obj = eobj.get("cache_creation").and_then(Value::as_object);
        let raw_5m = json_positive_u64(eobj.get("cache_creation_5m_tokens"))
            .or_else(|| {
                cc_obj.and_then(|cc| json_positive_u64(cc.get("ephemeral_5m_input_tokens")))
            })
            .unwrap_or(0);
        let raw_1h = json_positive_u64(eobj.get("cache_creation_1h_tokens"))
            .or_else(|| {
                cc_obj.and_then(|cc| json_positive_u64(cc.get("ephemeral_1h_input_tokens")))
            })
            .unwrap_or(0);
        let raw_create = json_positive_u64(eobj.get("cache_creation_tokens"))
            .or_else(|| json_positive_u64(eobj.get("cache_creation_input_tokens")))
            .unwrap_or(0);
        let ttl = parse_cache_ttl_value(eobj.get("cache_ttl"));
        let (c5m, c1h) = split_cache_creation_tokens(raw_create, raw_5m, raw_1h, ttl);
        let cache_create = raw_create.max(raw_5m.saturating_add(raw_1h));
        let iter_count = json_positive_u64(eobj.get("iterations"))
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1)
            .max(1);
        let cr = json_positive_u64(eobj.get("cache_read_tokens"))
            .or_else(|| json_positive_u64(eobj.get("cache_read_input_tokens")))
            .unwrap_or(0);
        out.push(AdvisorIterationUsage {
            model,
            iterations: iter_count,
            input_tokens: json_positive_u64(eobj.get("input_tokens")).unwrap_or(0),
            output_tokens: json_positive_u64(eobj.get("output_tokens")).unwrap_or(0),
            cache_read_tokens: cr,
            cache_creation_tokens: cache_create,
            cache_creation_5m_tokens: c5m,
            cache_creation_1h_tokens: c1h,
            cache_ttl: ttl,
        });
    }
    out
}

fn fill_leaf(
    obj: &Map<String, Value>,
    platform: Option<PricingPlatform>,
    parent: Option<&TokenRateBand>,
) -> TokenRateBand {
    let input = is_rate(obj.get("input"))
        .or_else(|| parent.map(|p| p.input))
        .unwrap_or(0.0);
    let output = is_rate(obj.get("output"))
        .or_else(|| parent.map(|p| p.output))
        .unwrap_or(0.0);
    let cache_read = is_rate(obj.get("cache_read"))
        .or_else(|| parent.map(|p| p.cache_read))
        .unwrap_or(0.0);

    let (cache_5m, cache_1h) = match platform {
        Some(PricingPlatform::Anthropic) => {
            let c5 = is_rate(obj.get("cache_5m")).unwrap_or(input * 1.25);
            let c1 = is_rate(obj.get("cache_1h")).unwrap_or(input * 2.0);
            (c5, c1)
        }
        Some(PricingPlatform::Google) => {
            let c5 = is_rate(obj.get("cache_5m")).unwrap_or(input);
            let c1 = is_rate(obj.get("cache_1h")).unwrap_or(c5);
            (c5, c1)
        }
        Some(PricingPlatform::OpenAi) | None => {
            let c5 = is_rate(obj.get("cache_5m")).unwrap_or(0.0);
            let c1 = is_rate(obj.get("cache_1h")).unwrap_or(c5);
            (c5, c1)
        }
    };

    TokenRateBand {
        input,
        output,
        cache_read,
        cache_5m,
        cache_1h,
    }
}

fn fill_price_map(obj: &Map<String, Value>, platform: Option<PricingPlatform>) -> ModelPriceSpec {
    let base_leaf = fill_leaf(obj, platform, None);
    let mut tiers = Vec::new();
    if let Some(arr) = obj.get("tiers").and_then(Value::as_array) {
        for item in arr {
            let Some(tobj) = item.as_object() else {
                continue;
            };
            let Some(above_f) = tobj.get("above").and_then(Value::as_f64) else {
                continue;
            };
            if !above_f.is_finite() || above_f <= 0.0 {
                continue;
            }
            let above = above_f as u64;
            if above == 0 {
                continue;
            }
            if tobj.get("unpriced") == Some(&Value::Bool(true)) {
                tiers.push(unpriced_tier(above));
            } else {
                let leaf = fill_leaf(tobj, platform, Some(&base_leaf));
                tiers.push(TierRateBand {
                    above,
                    unpriced: false,
                    input: leaf.input,
                    output: leaf.output,
                    cache_read: leaf.cache_read,
                    cache_5m: leaf.cache_5m,
                    cache_1h: leaf.cache_1h,
                });
            }
        }
        tiers.sort_by_key(|t| t.above);
    }

    let mut modes = BTreeMap::new();
    if let Some(mobj) = obj.get("modes").and_then(Value::as_object) {
        for m in MODE_NAMES {
            if let Some(sub) = mobj.get(m).and_then(Value::as_object) {
                modes.insert(m.to_owned(), Box::new(fill_price_map(sub, platform)));
            }
        }
    }

    let per_call = obj
        .get("per_call")
        .and_then(Value::as_object)
        .map(|pc| PerCallRates {
            web_search: is_rate(pc.get("web_search")),
            image_request: is_rate(pc.get("image_request")),
            image_output: is_rate(pc.get("image_output")),
        });

    let image = obj.get("image").and_then(Value::as_object).and_then(|img| {
        let inp = is_rate(img.get("input"))?;
        let out = is_rate(img.get("output"))?;
        let cr = is_rate(img.get("cache_read"))?;
        Some(ImageRateBand {
            input: inp,
            output: out,
            cache_read: cr,
        })
    });

    ModelPriceSpec {
        input: base_leaf.input,
        output: base_leaf.output,
        cache_read: base_leaf.cache_read,
        cache_5m: base_leaf.cache_5m,
        cache_1h: base_leaf.cache_1h,
        tiers,
        modes,
        per_call,
        image,
    }
}

/// Validate and normalize a raw JSON price specification (`price-catalog.mjs:validatePrice`).
pub fn validate_price_json(
    price: &Value,
    platform: Option<PricingPlatform>,
) -> Result<ModelPriceSpec, String> {
    let Some(obj) = price.as_object() else {
        return Err("price must be an object".to_owned());
    };
    for field in ["input", "output", "cache_read"] {
        if is_rate(obj.get(field)).is_none() {
            return Err(format!("missing or invalid {field}"));
        }
    }
    for field in ["cache_5m", "cache_1h"] {
        if let Some(v) = obj.get(field) {
            if !v.is_null() && is_rate(Some(v)).is_none() {
                return Err(format!("invalid {field}"));
            }
        }
    }
    if let Some(tiers_val) = obj.get("tiers") {
        if !tiers_val.is_null() {
            let Some(arr) = tiers_val.as_array() else {
                return Err("tiers must be an array".to_owned());
            };
            for (idx, t) in arr.iter().enumerate() {
                let Some(tobj) = t.as_object() else {
                    return Err(format!("invalid tier {}", idx + 1));
                };
                let valid_above = tobj
                    .get("above")
                    .and_then(Value::as_f64)
                    .is_some_and(|a| a.is_finite() && a >= 1.0);
                if !valid_above {
                    return Err(format!("invalid tier {} above", idx + 1));
                }
                if tobj.get("unpriced") == Some(&Value::Bool(true)) {
                    continue;
                }
                if let Err(inner_err) = validate_price_json(t, platform) {
                    return Err(format!("tier {}: {inner_err}", idx + 1));
                }
            }
        }
    }
    if let Some(modes_val) = obj.get("modes") {
        if !modes_val.is_null() {
            let Some(mobj) = modes_val.as_object() else {
                return Err("modes must be an object".to_owned());
            };
            for m in MODE_NAMES {
                if let Some(mv) = mobj.get(m) {
                    if !mv.is_null() {
                        if let Err(inner_err) = validate_price_json(mv, platform) {
                            return Err(format!("modes.{m}: {inner_err}"));
                        }
                    }
                }
            }
        }
    }
    if let Some(img_val) = obj.get("image") {
        if !img_val.is_null() {
            let Some(img_obj) = img_val.as_object() else {
                return Err("image must be an object".to_owned());
            };
            for field in ["input", "output", "cache_read"] {
                if is_rate(img_obj.get(field)).is_none() {
                    return Err(format!("missing or invalid image.{field}"));
                }
            }
        }
    }
    if let Some(pc_val) = obj.get("per_call") {
        if !pc_val.is_null() {
            let Some(pc_obj) = pc_val.as_object() else {
                return Err("per_call must be an object".to_owned());
            };
            if let Some(ws) = pc_obj.get("web_search") {
                if !ws.is_null() && is_rate(Some(ws)).is_none() {
                    return Err("invalid per_call.web_search".to_owned());
                }
            }
            for field in ["image_request", "image_output"] {
                if let Some(value) = pc_obj.get(field).filter(|v| !v.is_null())
                    && value.as_f64().and_then(positive_price).is_none()
                {
                    return Err(format!("invalid per_call.{field}"));
                }
            }
        }
    }

    Ok(fill_price_map(obj, platform))
}

fn override_key_platform(key: &str) -> Option<PricingPlatform> {
    let prefix = key.split('/').next()?;
    PricingPlatform::from_key(prefix)
}

pub fn is_valid_override_key(key: &str) -> bool {
    if key == "*/*" {
        return false;
    }
    let Some((plat, model)) = key.split_once('/') else {
        return false;
    };
    if model.contains('/') || model.is_empty() {
        return false;
    }
    let plat_ok = matches!(plat, "anthropic" | "openai" | "google" | "*");
    let model_ok = model == "*"
        || model.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    plat_ok && model_ok
}

fn parse_stored_override(
    key: &str,
    entry: &Value,
    platform: PricingPlatform,
) -> Option<StoredOverride> {
    let obj = entry.as_object()?;
    let updated_at = obj
        .get("updated_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut cleaned = obj.clone();
    cleaned.remove("updated_at");
    let price = validate_price_json(&Value::Object(cleaned), Some(platform)).ok()?;
    Some(StoredOverride {
        key: key.to_owned(),
        raw: entry.clone(),
        price,
        updated_at,
    })
}

fn map_models_dev_tier(t: &Value) -> Option<Value> {
    let tobj = t.as_object()?;
    let mut above = tobj.get("above").and_then(Value::as_f64);
    if let Some(tier_meta) = tobj.get("tier").and_then(Value::as_object) {
        if let Some(ttype) = tier_meta.get("type").and_then(Value::as_str) {
            if ttype != "context" {
                return None;
            }
        }
        if let Some(sz) = tier_meta.get("size").and_then(Value::as_f64) {
            if sz.is_finite() {
                above = Some(sz);
            }
        }
    }
    let above_val = above.filter(|&a| a.is_finite() && a >= 1.0)?;
    if tobj.get("unpriced") == Some(&Value::Bool(true)) {
        return Some(serde_json::json!({ "above": above_val, "unpriced": true }));
    }
    let mut row = Map::new();
    row.insert("above".to_owned(), Value::from(above_val));
    for field in ["input", "output", "cache_read"] {
        if let Some(v) = tobj.get(field) {
            if !v.is_null() {
                row.insert(field.to_owned(), v.clone());
            }
        }
    }
    if let Some(c5) = tobj.get("cache_5m").filter(|v| !v.is_null()) {
        row.insert("cache_5m".to_owned(), c5.clone());
    } else if let Some(cw) = tobj.get("cache_write").filter(|v| !v.is_null()) {
        row.insert("cache_5m".to_owned(), cw.clone());
    }
    if let Some(c1) = tobj.get("cache_1h").filter(|v| !v.is_null()) {
        row.insert("cache_1h".to_owned(), c1.clone());
    }
    Some(Value::Object(row))
}

fn parse_models_dev_cost(cost: &Value, platform: PricingPlatform) -> Option<ModelPriceSpec> {
    let cobj = cost.as_object()?;
    let inp = is_rate(cobj.get("input"))?;
    let out = is_rate(cobj.get("output"))?;
    let cr = is_rate(cobj.get("cache_read")).unwrap_or(0.0);

    let mut raw = Map::new();
    raw.insert("input".to_owned(), Value::from(inp));
    raw.insert("output".to_owned(), Value::from(out));
    raw.insert("cache_read".to_owned(), Value::from(cr));
    if let Some(c5) = is_rate(cobj.get("cache_5m")) {
        raw.insert("cache_5m".to_owned(), Value::from(c5));
    } else if let Some(cw) = is_rate(cobj.get("cache_write")) {
        raw.insert("cache_5m".to_owned(), Value::from(cw));
    }
    if let Some(c1) = is_rate(cobj.get("cache_1h")) {
        raw.insert("cache_1h".to_owned(), Value::from(c1));
    }
    if let Some(arr) = cobj.get("tiers").and_then(Value::as_array) {
        let mapped: Vec<Value> = arr.iter().filter_map(map_models_dev_tier).collect();
        if !mapped.is_empty() {
            raw.insert("tiers".to_owned(), Value::Array(mapped));
        }
    }

    validate_price_json(&Value::Object(raw), Some(platform)).ok()
}

/// Parse either a persisted `settings['price_catalog_modelsdev']` snapshot OR a raw
/// `https://models.dev/api.json` payload (`price-catalog.mjs:parseModelsDev`).
pub fn parse_models_dev_json(json: &Value) -> ParsedModelsDevSnapshot {
    let mut out = ParsedModelsDevSnapshot::default();
    let Some(root) = json.as_object() else {
        return out;
    };
    out.fetched_at = root
        .get("fetched_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    out.status = root
        .get("status")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    out.error = root.get("error").and_then(Value::as_str).map(str::to_owned);

    for plat in PricingPlatform::ALL {
        let Some(plat_obj) = root.get(plat.as_str()).and_then(Value::as_object) else {
            continue;
        };
        // Raw `models.dev/api.json` nests models under `plat_obj["models"]`, whereas
        // persisted `settings['price_catalog_modelsdev']` stores `{ "<id>": { name, context, price } }`.
        let is_raw_api_shape = plat_obj.get("models").is_some_and(Value::is_object)
            && !plat_obj
                .get("models")
                .and_then(Value::as_object)
                .is_some_and(|m| m.contains_key("price") && m.get("input").is_some());

        let models_map = if is_raw_api_shape {
            match plat_obj.get("models").and_then(Value::as_object) {
                Some(m) => m,
                None => continue,
            }
        } else {
            plat_obj
        };

        let dest = &mut out.by_platform[plat.index()];
        for (id, row_val) in models_map {
            if id.is_empty() {
                continue;
            }
            let Some(row) = row_val.as_object() else {
                continue;
            };
            let name = row.get("name").and_then(Value::as_str).map(str::to_owned);
            let context = row.get("context").and_then(json_positive_opt).or_else(|| {
                row.get("limit")
                    .and_then(Value::as_object)
                    .and_then(|lim| lim.get("context"))
                    .and_then(json_positive_opt)
            });
            let price = if let Some(price_val) = row.get("price") {
                if price_val.is_null() {
                    None
                } else {
                    validate_price_json(price_val, Some(plat)).ok()
                }
            } else if let Some(cost_val) = row.get("cost") {
                parse_models_dev_cost(cost_val, plat)
            } else {
                None
            };
            dest.insert(
                id.clone(),
                ModelsDevModelRow {
                    name,
                    context,
                    price,
                },
            );
        }
    }

    out
}

fn json_positive_opt(v: &Value) -> Option<u64> {
    json_positive_u64(Some(v))
}

fn fill_gaps(
    mut price: ModelPriceSpec,
    builtin: Option<&ModelPriceSpec>,
    source: &str,
) -> (ModelPriceSpec, BTreeMap<String, String>) {
    let mut mode_sources = BTreeMap::new();
    if let Some(b) = builtin {
        if let Some(defaults) = b.per_call {
            let rates = price.per_call.get_or_insert_default();
            rates.web_search = rates.web_search.or(defaults.web_search);
            rates.image_request = rates.image_request.or(defaults.image_request);
            rates.image_output = rates.image_output.or(defaults.image_output);
        }
        if price.image.is_none() && b.image.is_some() {
            price.image = b.image;
        }
        // Do not backfill builtin.tiers onto models.dev or admin overrides:
        // omitting tiers in those layers represents flat pricing (`price-catalog.mjs:470-471`).
    }
    for m in MODE_NAMES {
        if price.modes.contains_key(m) {
            mode_sources.insert(m.to_owned(), source.to_owned());
        } else if let Some(bm) = builtin.and_then(|b| b.modes.get(m)) {
            price.modes.insert(m.to_owned(), bm.clone());
            mode_sources.insert(m.to_owned(), BUILTIN_PRICE_SOURCE.to_owned());
        }
    }
    (price, mode_sources)
}

fn prices_differ(a: Option<&ModelPriceSpec>, b: Option<&ModelPriceSpec>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    if (a.input - b.input).abs() > PRICE_DIFF_EPS
        || (a.output - b.output).abs() > PRICE_DIFF_EPS
        || (a.cache_read - b.cache_read).abs() > PRICE_DIFF_EPS
        || (a.cache_5m - b.cache_5m).abs() > PRICE_DIFF_EPS
        || (a.cache_1h - b.cache_1h).abs() > PRICE_DIFF_EPS
    {
        return true;
    }
    if a.tiers.len() != b.tiers.len() {
        return true;
    }
    for (ta, tb) in a.tiers.iter().zip(b.tiers.iter()) {
        if ta.above != tb.above || ta.unpriced != tb.unpriced {
            return true;
        }
        if ta.unpriced {
            continue;
        }
        if (ta.input - tb.input).abs() > PRICE_DIFF_EPS
            || (ta.output - tb.output).abs() > PRICE_DIFF_EPS
        {
            return true;
        }
    }
    false
}

/// Request/response `service_tier` -> canonical OpenAI tier (`pricing.mjs:normalizeOpenaiServiceTier`).
/// Unknown tiers return `None` (unpriced).
pub fn normalize_openai_service_tier(raw: Option<&str>) -> Option<&'static str> {
    let t = raw.unwrap_or("").trim().to_ascii_lowercase();
    match t.as_str() {
        "" | "default" | "standard" | "auto" => Some("standard"),
        "flex" => Some("flex"),
        "ultrafast" => Some("ultrafast"),
        "fast" | "priority" => Some("fast"),
        _ => None,
    }
}

/// Channel-specific billing multiplier (`pricing.mjs:channelBillingMultiplier`).
/// Gemini OAuth (`via == "craggemini" || via == "gemini-images" || auth_method == "oauth"`)
/// bills `gemini-4-carbon` at `3×`.
pub fn channel_billing_multiplier(pricing_key: &str, channel: &PricingChannelContext) -> f64 {
    let via = channel.via.as_deref().unwrap_or("").trim();
    let auth = channel.auth_method.as_deref().unwrap_or("").trim();
    let is_gemini_oauth = via.eq_ignore_ascii_case("craggemini")
        || via.eq_ignore_ascii_case("gemini-images")
        || auth.eq_ignore_ascii_case("oauth");
    if is_gemini_oauth && pricing_key == "gemini-4-carbon" {
        3.0
    } else {
        1.0
    }
}

#[derive(Clone, Copy)]
struct SelectedBand {
    rates: TokenRateBand,
    mode: &'static str,
    long_context: bool,
    unpriced: bool,
}

fn select_band(price: &ModelPriceSpec, mode: &'static str, prompt_tokens: u64) -> SelectedBand {
    let mut target_spec = price;
    let mut selected_mode = "standard";
    if mode != "standard" {
        let Some(mode_spec) = price.modes.get(mode) else {
            return SelectedBand {
                rates: band(0.0, 0.0, 0.0, 0.0, 0.0),
                mode,
                long_context: false,
                unpriced: true,
            };
        };
        target_spec = mode_spec;
        selected_mode = mode;
    }

    let mut chosen_tier: Option<&TierRateBand> = None;
    for t in &target_spec.tiers {
        if prompt_tokens > t.above {
            chosen_tier = Some(t);
        }
    }

    if let Some(t) = chosen_tier {
        if t.unpriced {
            return SelectedBand {
                rates: band(0.0, 0.0, 0.0, 0.0, 0.0),
                mode: selected_mode,
                long_context: true,
                unpriced: true,
            };
        }
        return SelectedBand {
            rates: band(t.input, t.output, t.cache_read, t.cache_5m, t.cache_1h),
            mode: selected_mode,
            long_context: true,
            unpriced: false,
        };
    }

    SelectedBand {
        rates: band(
            target_spec.input,
            target_spec.output,
            target_spec.cache_read,
            target_spec.cache_5m,
            target_spec.cache_1h,
        ),
        mode: selected_mode,
        long_context: false,
        unpriced: false,
    }
}

fn billed_speed_str(speed: Option<&str>) -> &'static str {
    if speed.is_some_and(|s| s.trim().eq_ignore_ascii_case("fast")) {
        "fast"
    } else {
        "standard"
    }
}

fn group_advisor_usage(entries: &[AdvisorIterationUsage]) -> Vec<AdvisorIterationUsage> {
    let mut order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, AdvisorIterationUsage> = BTreeMap::new();
    for entry in entries {
        let norm_model = entry
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let key = norm_model.clone().unwrap_or_default();
        let (c5m, c1h) = split_cache_creation_tokens(
            entry.cache_creation_tokens,
            entry.cache_creation_5m_tokens,
            entry.cache_creation_1h_tokens,
            entry.cache_ttl,
        );
        let cache_create = entry.cache_creation_tokens.max(c5m.saturating_add(c1h));

        if !grouped.contains_key(&key) {
            order.push(key.clone());
            grouped.insert(
                key.clone(),
                AdvisorIterationUsage {
                    model: norm_model,
                    ..Default::default()
                },
            );
        }
        if let Some(acc) = grouped.get_mut(&key) {
            acc.iterations = acc.iterations.saturating_add(entry.iterations.max(1));
            acc.input_tokens = acc.input_tokens.saturating_add(entry.input_tokens);
            acc.output_tokens = acc.output_tokens.saturating_add(entry.output_tokens);
            acc.cache_read_tokens = acc
                .cache_read_tokens
                .saturating_add(entry.cache_read_tokens);
            acc.cache_creation_tokens = acc.cache_creation_tokens.saturating_add(cache_create);
            acc.cache_creation_5m_tokens = acc.cache_creation_5m_tokens.saturating_add(c5m);
            acc.cache_creation_1h_tokens = acc.cache_creation_1h_tokens.saturating_add(c1h);
        }
    }
    order
        .into_iter()
        .filter_map(|k| grouped.remove(&k))
        .collect()
}

fn snapshot_from_settings_json(
    overrides_json: Option<&serde_json::Value>,
    models_dev_json: Option<&serde_json::Value>,
) -> PriceCatalogSnapshot {
    let overrides_raw = overrides_json
        .and_then(|v| v.as_object())
        .map(|obj| obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    PriceCatalogSnapshot {
        overrides_raw,
        models_dev_raw: models_dev_json.cloned(),
    }
}

/// Thread-safe three-layer price catalog (`override > models.dev > builtin`).
pub struct PriceCatalog {
    compiled: ArcSwap<CompiledCatalog>,
    refresh_seq: AtomicU64,
    commit_lock: Mutex<()>,
    settings_writer: tokio::sync::Mutex<()>,
}

impl Default for PriceCatalog {
    fn default() -> Self {
        Self::new()
    }
}

impl PriceCatalog {
    pub fn new() -> Self {
        Self {
            compiled: ArcSwap::from_pointee(CompiledCatalog::from_snapshot(
                PriceCatalogSnapshot::default(),
            )),
            refresh_seq: AtomicU64::new(0),
            commit_lock: Mutex::new(()),
            settings_writer: tokio::sync::Mutex::new(()),
        }
    }

    /// Serialize panel and models.dev read-modify-write operations across the PG await.
    /// Readers still use the last committed catalog without waiting for the writer.
    pub async fn lock_settings_writer(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.settings_writer.lock().await
    }

    pub fn update_snapshot(&self, snapshot: PriceCatalogSnapshot) {
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.refresh_seq.fetch_add(1, Ordering::SeqCst);
        self.compiled
            .store(Arc::new(CompiledCatalog::from_snapshot(snapshot)));
    }

    pub fn snapshot(&self) -> Arc<PriceCatalogSnapshot> {
        Arc::clone(&self.compiled.load().raw)
    }

    /// Reserve a monotonic refresh sequence token before an async DB read so an older
    /// overlapping refresh cannot clobber a newer `PriceCatalog` snapshot.
    pub fn begin_refresh(&self) -> u64 {
        self.refresh_seq.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Commit settings JSON read for `seq` if no newer refresh or manual update superseded it.
    pub fn commit_settings_json(
        &self,
        seq: u64,
        overrides_json: Option<&serde_json::Value>,
        models_dev_json: Option<&serde_json::Value>,
    ) -> bool {
        let _guard = self.commit_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.refresh_seq.load(Ordering::SeqCst) != seq {
            return false;
        }
        let snapshot = snapshot_from_settings_json(overrides_json, models_dev_json);
        self.compiled
            .store(Arc::new(CompiledCatalog::from_snapshot(snapshot)));
        true
    }

    pub fn update_from_settings_json(
        &self,
        overrides_json: Option<&serde_json::Value>,
        models_dev_json: Option<&serde_json::Value>,
    ) {
        self.update_snapshot(snapshot_from_settings_json(overrides_json, models_dev_json));
    }

    fn resolve_layers_in(
        compiled: &CompiledCatalog,
        platform: PricingPlatform,
        id: &str,
        at_ms: i64,
    ) -> Option<(ResolvedModelPrice, BTreeMap<String, String>)> {
        if id.is_empty() {
            return None;
        }
        let ov = compiled.pick_override(platform, id);
        let md_price = compiled
            .models_dev
            .get(platform, id)
            .and_then(|r| r.price.as_ref());
        // Ordinary keys retain the original Google text price layers.
        let builtin = builtin_rate(platform, id, at_ms)
            .filter(|p| platform != PricingPlatform::Google || p.image.is_none());

        let (base, source, version) = if let Some(ov) = ov {
            (ov.price.clone(), "override", ov.updated_at.clone())
        } else if let Some(md) = md_price {
            (
                md.clone(),
                "models.dev",
                compiled.models_dev.fetched_at.clone(),
            )
        } else if let Some(b) = builtin.clone() {
            (
                b,
                BUILTIN_PRICE_SOURCE,
                Some(BUILTIN_PRICE_VERSION.to_owned()),
            )
        } else {
            return None;
        };

        let (filled_price, mode_sources) = fill_gaps(base, builtin.as_ref(), source);
        Some((
            ResolvedModelPrice {
                id: id.to_owned(),
                platform,
                price: filled_price,
                source: source.to_owned(),
                version,
            },
            mode_sources,
        ))
    }

    /// Resolve effective three-layer model price together with per-mode source attribution
    /// (`"override" | "models.dev" | "builtin"`).
    pub fn resolve_price_with_mode_sources(
        &self,
        raw_model: &str,
        at_ms: i64,
    ) -> Option<(ResolvedModelPrice, BTreeMap<String, String>)> {
        let platform = platform_of_model(raw_model);
        let candidates = catalog_id_candidates(raw_model, platform);
        if candidates.is_empty() {
            return None;
        }
        let compiled = self.compiled.load();
        let plats: &[PricingPlatform] = match platform {
            Some(ref p) => std::slice::from_ref(p),
            None => &PricingPlatform::ALL,
        };

        // Settle canonical ID before layering so `provider/*` does not bind to a dated alias and
        // lose canonical builtin modes/tiers, while an exact override on any candidate wins first.
        for &p in plats {
            let picked = candidates
                .iter()
                .find(|c| compiled.pick_exact_override(p, c).is_some())
                .or_else(|| candidates.iter().find(|c| compiled.has_exact_layer(p, c)));
            if let Some(id) = picked {
                return Self::resolve_layers_in(&compiled, p, id, at_ms);
            }
        }
        for &p in plats {
            if let Some(got) = Self::resolve_layers_in(&compiled, p, &candidates[0], at_ms) {
                return Some(got);
            }
        }
        None
    }

    /// Resolve the effective three-layer model price (`override > models.dev > builtin`)
    /// with gap-filling from builtin `per_call`, `image`, `tiers`, and `modes`.
    pub fn resolve_price(&self, raw_model: &str, at_ms: i64) -> Option<ResolvedModelPrice> {
        self.resolve_price_with_mode_sources(raw_model, at_ms)
            .map(|(resolved, _)| resolved)
    }

    /// List all catalog entries sorted by `(platform.as_str(), id)` (`price-catalog.mjs:listPriceCatalog`).
    pub fn list_catalog(&self, at_ms: i64) -> Vec<PriceCatalogEntry> {
        let compiled = self.compiled.load();
        let mut seen: BTreeSet<(PricingPlatform, String)> = BTreeSet::new();
        let mut entries = Vec::new();

        let mut add = |platform: PricingPlatform, id: &str| {
            if id.is_empty() || id == "*" {
                return;
            }
            if !seen.insert((platform, id.to_owned())) {
                return;
            }
            let mut resolved = Self::resolve_layers_in(&compiled, platform, id, at_ms);
            let builtin = builtin_rate(platform, id, at_ms);
            if platform == PricingPlatform::Google
                && builtin.as_ref().is_some_and(|p| p.image.is_some())
            {
                resolved =
                    image_price(&compiled, platform, id, at_ms).map(|p| (p, BTreeMap::new()));
            }
            let md_row = compiled.models_dev.get(platform, id);
            let md_price = md_row.and_then(|r| r.price.clone());
            let ov = compiled.pick_override(platform, id);
            let diff = prices_differ(builtin.as_ref(), md_price.as_ref());
            let (effective, source, version, mode_sources) = match resolved {
                Some((r, ms)) => (Some(r.price), Some(r.source), r.version, ms),
                None => (None, None, None, BTreeMap::new()),
            };
            entries.push(PriceCatalogEntry {
                platform,
                id: id.to_owned(),
                name: md_row.and_then(|r| r.name.clone()),
                context: md_row.and_then(|r| r.context),
                effective,
                source,
                version,
                mode_sources,
                builtin,
                models_dev: md_price,
                override_raw: ov.map(|o| o.raw.clone()),
                override_key: ov.map(|o| o.key.clone()),
                diff,
            });
        };

        for plat in PricingPlatform::ALL {
            for &id in builtin_map_for(plat).keys() {
                add(plat, id);
            }
            for id in compiled.models_dev.by_platform[plat.index()].keys() {
                add(plat, id);
            }
        }
        for key in compiled.raw.overrides_raw.keys() {
            if !is_valid_override_key(key) {
                continue;
            }
            if let Some((p_str, id)) = key.split_once('/') {
                if id != "*" {
                    if let Some(plat) = PricingPlatform::from_key(p_str) {
                        add(plat, id);
                    }
                }
            }
        }

        entries.sort_by(|a, b| {
            a.platform
                .as_str()
                .cmp(b.platform.as_str())
                .then_with(|| a.id.cmp(&b.id))
        });
        entries
    }

    /// Compute image generation usage cost (`pricing.mjs:imageCostFromUsage`).
    /// Fail-closed: inconsistent or incomplete splits stay unpriced (`known: false`).
    pub fn image_cost_from_usage(&self, image: &ImageUsageInput, at_ms: i64) -> ImageCostResult {
        let unknown = ImageCostResult {
            known: false,
            image_cost: None,
            image_input_tokens: image.input_tokens,
            image_output_tokens: image.output_tokens,
            pricing_key: None,
            price_source: None,
            price_version: None,
        };

        let target_model = image
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(IMAGE_DEFAULT_PRICE_ID);
        let Some(resolved) = self.resolve_price(target_model, at_ms) else {
            return unknown;
        };
        let Some(img_rates) = resolved.price.image else {
            return unknown;
        };

        let Some((text, img_in, cached_text, cached_image)) = image.checked_inputs() else {
            return unknown;
        };
        let input = image.input_tokens;
        let output = image.output_tokens;
        let cost = usd(text - cached_text, resolved.price.input)
            + usd(cached_text, resolved.price.cache_read)
            + usd(img_in - cached_image, img_rates.input)
            + usd(cached_image, img_rates.cache_read)
            + usd(output, img_rates.output);

        ImageCostResult {
            known: true,
            image_cost: Some(round8(cost)),
            image_input_tokens: input,
            image_output_tokens: output,
            pricing_key: Some(resolved.id),
            price_source: Some(resolved.source),
            price_version: resolved.version,
        }
    }

    fn calculate_single_model_cost(
        &self,
        model: &str,
        input: &UnifiedPricingInput,
        effective_mult: f64,
        apply_channel_mult: bool,
        at_ms: i64,
    ) -> UnifiedCostBreakdown {
        let (cache_5m, cache_1h) = split_cache_creation_tokens(
            input.cache_creation_tokens,
            input.cache_creation_5m_tokens,
            input.cache_creation_1h_tokens,
            input.cache_ttl,
        );

        let Some(resolved) = self.resolve_price(model, at_ms) else {
            return UnifiedCostBreakdown {
                known: false,
                mode: "standard".to_owned(),
                speed: "standard".to_owned(),
                cache_creation_5m_tokens: cache_5m,
                cache_creation_1h_tokens: cache_1h,
                web_search_requests: input.web_search_requests,
                effective_rate_multiplier: effective_mult,
                ..Default::default()
            };
        };

        let openai_write = input
            .openai_write
            .filter(|_| resolved.platform == PricingPlatform::OpenAi);
        let (cache_5m, cache_1h) = if openai_write.is_some() {
            (0, 0)
        } else {
            (cache_5m, cache_1h)
        };
        let req_speed = billed_speed_str(input.speed.as_deref());
        let (mode, service_tier): (&'static str, Option<String>) =
            if resolved.platform == PricingPlatform::OpenAi {
                let effective_tier_raw = input
                    .service_tier
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| strip_model_decorations(model).1.then_some("priority"));
                let Some(norm_tier) = normalize_openai_service_tier(effective_tier_raw) else {
                    return UnifiedCostBreakdown {
                        known: false,
                        pricing_model: Some(resolved.id),
                        price_source: Some(resolved.source),
                        price_version: resolved.version,
                        mode: "standard".to_owned(),
                        service_tier: None,
                        speed: "standard".to_owned(),
                        cache_creation_5m_tokens: cache_5m,
                        cache_creation_1h_tokens: cache_1h,
                        web_search_requests: input.web_search_requests,
                        effective_rate_multiplier: effective_mult,
                        ..Default::default()
                    };
                };
                let mapped_mode = if norm_tier == "fast" {
                    "priority"
                } else {
                    norm_tier
                };
                (mapped_mode, Some(norm_tier.to_owned()))
            } else if req_speed == "fast" && resolved.price.modes.contains_key("fast") {
                ("fast", None)
            } else {
                ("standard", None)
            };

        let prompt_tokens = input
            .input_tokens
            .saturating_add(input.cache_read_tokens)
            .saturating_add(cache_5m)
            .saturating_add(if openai_write.is_some() {
                input.cache_creation_tokens
            } else {
                0
            })
            .saturating_add(cache_1h);

        let selected = select_band(&resolved.price, mode, prompt_tokens);
        if selected.unpriced {
            let unpriced_speed = if selected.mode == "fast" {
                "fast"
            } else if resolved.platform == PricingPlatform::Anthropic {
                "standard"
            } else {
                req_speed
            };
            return UnifiedCostBreakdown {
                known: false,
                pricing_model: Some(resolved.id),
                price_source: Some(resolved.source),
                price_version: resolved.version,
                mode: selected.mode.to_owned(),
                service_tier,
                speed: unpriced_speed.to_owned(),
                long_context: selected.long_context,
                cache_creation_5m_tokens: cache_5m,
                cache_creation_1h_tokens: cache_1h,
                web_search_requests: input.web_search_requests,
                effective_rate_multiplier: effective_mult,
                ..Default::default()
            };
        }

        let ch_mult = if apply_channel_mult {
            channel_billing_multiplier(&resolved.id, &input.channel)
        } else {
            1.0
        };
        let rates = if (ch_mult - 1.0).abs() < f64::EPSILON {
            selected.rates
        } else {
            band(
                selected.rates.input * ch_mult,
                selected.rates.output * ch_mult,
                selected.rates.cache_read * ch_mult,
                selected.rates.cache_5m * ch_mult,
                selected.rates.cache_1h * ch_mult,
            )
        };

        let input_cost = usd(input.input_tokens, rates.input);
        let output_cost = usd(input.output_tokens, rates.output);
        let cache_read_cost = usd(input.cache_read_tokens, rates.cache_read);
        let cache_5m_cost = usd(cache_5m, rates.cache_5m);
        let cache_1h_cost = usd(cache_1h, rates.cache_1h);
        let cache_creation_cost = if let Some(w) = openai_write {
            let (short, long, unsplit) = w.split(input.cache_creation_tokens);
            // Only the unclassified remainder keeps the catalog's legacy single write price.
            usd(short, rates.input * 1.25)
                + usd(long, rates.input * 2.5)
                + usd(unsplit, rates.cache_5m)
        } else {
            cache_5m_cost + cache_1h_cost
        };
        let web_search_rate = resolved
            .price
            .per_call
            .and_then(|pc| pc.web_search)
            .unwrap_or(0.0);
        let web_search_cost = f64::from(input.web_search_requests) * web_search_rate;
        let total_cost = round8(
            input_cost + output_cost + cache_read_cost + cache_creation_cost + web_search_cost,
        );
        let speed = if selected.mode == "fast" {
            "fast"
        } else {
            "standard"
        };

        UnifiedCostBreakdown {
            known: true,
            pricing_model: Some(resolved.id),
            price_source: Some(resolved.source),
            price_version: resolved.version,
            mode: selected.mode.to_owned(),
            service_tier,
            speed: speed.to_owned(),
            long_context: selected.long_context,
            cache_creation_5m_tokens: cache_5m,
            cache_creation_1h_tokens: cache_1h,
            web_search_requests: input.web_search_requests,
            input_cost: round8(input_cost),
            output_cost: round8(output_cost),
            cache_read_cost: round8(cache_read_cost),
            cache_creation_5m_cost: round8(cache_5m_cost),
            cache_creation_1h_cost: round8(cache_1h_cost),
            cache_creation_cost: round8(cache_creation_cost),
            web_search_cost: round8(web_search_cost),
            image_cost: None,
            advisor_cost: None,
            total_cost,
            actual_cost: round8(total_cost * effective_mult),
            effective_rate_multiplier: effective_mult,
        }
    }

    /// Compute full USD cost breakdown across Anthropic / OpenAI / Gemini + `web_search` / `advisor` / `image`.
    pub fn calculate_cost(
        &self,
        model: &str,
        input: &UnifiedPricingInput,
        rate_multiplier: f64,
        at_ms: i64,
    ) -> UnifiedCostBreakdown {
        let effective_mult = if rate_multiplier.is_finite() && rate_multiplier > 0.0 {
            rate_multiplier
        } else {
            1.0
        };

        // Dedicated Images endpoint row (`image.only == true`, `pricing.mjs:556-573`):
        if let Some(ref img_in) = input.image {
            if img_in.only {
                let img = self.image_cost_from_usage(img_in, at_ms);
                let raw_tier = input
                    .service_tier
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_ascii_lowercase);
                let speed = billed_speed_str(input.speed.as_deref()).to_owned();
                if !img.known {
                    return UnifiedCostBreakdown {
                        known: false,
                        pricing_model: None,
                        mode: "standard".to_owned(),
                        service_tier: raw_tier,
                        speed,
                        effective_rate_multiplier: effective_mult,
                        ..Default::default()
                    };
                }
                let ic = img.image_cost.unwrap_or(0.0);
                return UnifiedCostBreakdown {
                    known: true,
                    pricing_model: img.pricing_key,
                    price_source: img.price_source,
                    price_version: img.price_version,
                    mode: "standard".to_owned(),
                    service_tier: raw_tier,
                    speed,
                    long_context: false,
                    image_cost: Some(ic),
                    advisor_cost: None,
                    total_cost: ic,
                    actual_cost: round8(ic * effective_mult),
                    effective_rate_multiplier: effective_mult,
                    ..Default::default()
                };
            }
        }

        let mut base = self.calculate_single_model_cost(model, input, effective_mult, true, at_ms);

        let unprice_row = |b: UnifiedCostBreakdown| UnifiedCostBreakdown {
            known: false,
            pricing_model: b.pricing_model,
            price_source: b.price_source,
            price_version: b.price_version,
            mode: b.mode,
            service_tier: b.service_tier,
            speed: b.speed,
            long_context: b.long_context,
            cache_creation_5m_tokens: b.cache_creation_5m_tokens,
            cache_creation_1h_tokens: b.cache_creation_1h_tokens,
            web_search_requests: b.web_search_requests,
            effective_rate_multiplier: effective_mult,
            ..Default::default()
        };

        // Advisor per-model iterations (`pricing.mjs:395-469`):
        if !input.advisor_usage.is_empty() {
            let grouped = group_advisor_usage(&input.advisor_usage);
            let mut adv_known = true;
            let mut adv_sum = 0.0;
            for item in &grouped {
                let Some(ref adv_model) = item.model else {
                    adv_known = false;
                    continue;
                };
                let adv_in = UnifiedPricingInput {
                    input_tokens: item.input_tokens,
                    output_tokens: item.output_tokens,
                    cache_read_tokens: item.cache_read_tokens,
                    cache_creation_tokens: item.cache_creation_tokens,
                    cache_creation_5m_tokens: item.cache_creation_5m_tokens,
                    cache_creation_1h_tokens: item.cache_creation_1h_tokens,
                    cache_ttl: None,
                    ..Default::default()
                };
                let priced =
                    self.calculate_single_model_cost(adv_model, &adv_in, 1.0, false, at_ms);
                if !priced.known {
                    adv_known = false;
                } else {
                    adv_sum += priced.total_cost;
                }
            }
            if !base.known || !adv_known {
                return unprice_row(base);
            }
            let adv_cost = round8(adv_sum);
            base.advisor_cost = Some(adv_cost);
            base.total_cost = round8(base.total_cost + adv_cost);
        }

        // Mixed Responses image generation tool usage (`image.only == false`, `pricing.mjs:574-591`):
        if let Some(ref img_in) = input.image {
            let img = self.image_cost_from_usage(img_in, at_ms);
            if !base.known || !img.known {
                return unprice_row(base);
            }
            let ic = img.image_cost.unwrap_or(0.0);
            base.image_cost = Some(ic);
            base.total_cost = round8(base.total_cost + ic);
        }

        if base.known {
            base.actual_cost = round8(base.total_cost * effective_mult);
        }
        base
    }

    /// Compute nullable DB persistence columns matching `pricing.mjs:costColumnsFromUsage`.
    pub fn cost_columns_from_usage(
        &self,
        model: &str,
        input: &UnifiedPricingInput,
        at_ms: i64,
    ) -> PersistedCostColumns {
        let raw_band_tier = input
            .service_tier
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let raw_band_speed = input
            .speed
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);

        let breakdown = self.calculate_cost(model, input, 1.0, at_ms);
        if input.image.as_ref().is_some_and(|img| img.only) {
            if !breakdown.known {
                return PersistedCostColumns {
                    pricing_model: UNPRICED_MODEL.to_owned(),
                    service_tier: raw_band_tier,
                    speed: raw_band_speed,
                    ..Default::default()
                };
            }
            return PersistedCostColumns {
                input_cost: Some(0.0),
                output_cost: Some(0.0),
                cache_read_cost: Some(0.0),
                cache_creation_cost: Some(0.0),
                web_search_cost: Some(0.0),
                image_cost: breakdown.image_cost,
                advisor_cost: None,
                total_cost: Some(breakdown.total_cost),
                pricing_model: breakdown
                    .pricing_model
                    .unwrap_or_else(|| UNPRICED_MODEL.to_owned()),
                price_source: breakdown.price_source,
                price_version: breakdown.price_version,
                service_tier: raw_band_tier,
                speed: raw_band_speed,
                long_context: Some(0),
            };
        }

        if !breakdown.known {
            return PersistedCostColumns {
                pricing_model: UNPRICED_MODEL.to_owned(),
                service_tier: raw_band_tier,
                speed: raw_band_speed,
                ..Default::default()
            };
        }

        PersistedCostColumns {
            input_cost: Some(breakdown.input_cost),
            output_cost: Some(breakdown.output_cost),
            cache_read_cost: Some(breakdown.cache_read_cost),
            cache_creation_cost: Some(breakdown.cache_creation_cost),
            web_search_cost: Some(breakdown.web_search_cost),
            image_cost: breakdown.image_cost,
            advisor_cost: breakdown.advisor_cost,
            total_cost: Some(breakdown.total_cost),
            pricing_model: breakdown
                .pricing_model
                .unwrap_or_else(|| UNPRICED_MODEL.to_owned()),
            price_source: breakdown.price_source,
            price_version: breakdown.price_version,
            service_tier: raw_band_tier,
            speed: raw_band_speed,
            long_context: Some(u8::from(breakdown.long_context)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-9, "expected {a} == {b}");
    }

    fn sample_image_usage() -> ImageUsageInput {
        ImageUsageInput {
            model: None,
            only: false,
            input_tokens: 300,
            output_tokens: 1000,
            total_tokens: Some(1300),
            text_input_tokens: Some(100),
            image_input_tokens: Some(200),
            cached_input_tokens: Some(0),
            cached_split: None,
            output_text_tokens: Some(0),
            output_image_tokens: Some(1000),
        }
    }

    #[test]
    fn pricing_builtin_counts_aliases_and_decorations_match_node_ssot() {
        assert_eq!(anthropic_builtin_map().len(), 28);
        assert_eq!(openai_builtin_map().len(), 61);
        assert_eq!(google_builtin_map().len(), 20);
        assert_eq!(BUILTIN_ALIASES.len(), 50);

        let cat = PriceCatalog::new();
        assert_eq!(cat.list_catalog(0).len(), 28 + 61 + 20);
        for (family, input) in [("opus", 4.0), ("sonnet", 2.0)] {
            let id = format!("claude-{family}-5-6");
            let alias = format!("claude-{family}-5.6");
            assert_eq!(cat.resolve_price(&alias, 0).unwrap().id, id);
            let usage = UnifiedPricingInput {
                input_tokens: 1_000_000,
                output_tokens: 1_000_000,
                cache_read_tokens: 1_000_000,
                cache_creation_tokens: 2_000_000,
                cache_creation_5m_tokens: 1_000_000,
                cache_creation_1h_tokens: 1_000_000,
                ..Default::default()
            };
            let cost = cat.calculate_cost(&id, &usage, 1.0, 0);
            assert_eq!(cost.db_pricing_model(), id);
            close(cost.input_cost, input);
            close(cost.output_cost, input * 5.0);
            close(cost.cache_read_cost, input * 0.05);
            close(cost.cache_creation_5m_cost, input * 1.25);
            close(cost.cache_creation_1h_cost, input * 2.0);
        }
        assert!(cat.resolve_price("gemini-3.1-flash-image", 0).is_none());

        // Family & dated aliases + vendor/bracket/ag-/variant/preview decorations
        assert_eq!(cat.resolve_price("fable", 0).unwrap().id, "claude-fable-5");
        assert_eq!(
            cat.resolve_price("mythos", 0).unwrap().id,
            "claude-mythos-5"
        );
        assert_eq!(cat.resolve_price("opus", 0).unwrap().id, "claude-opus-5");
        assert_eq!(
            cat.resolve_price("sonnet", 0).unwrap().id,
            "claude-sonnet-5-5"
        );
        assert_eq!(
            cat.resolve_price("haiku", 0).unwrap().id,
            "claude-haiku-4-5"
        );
        assert_eq!(
            cat.resolve_price("anthropic/claude-mythos-5.2[1m]", 0)
                .unwrap()
                .id,
            "claude-mythos-5-2"
        );
        assert_eq!(
            cat.resolve_price("ag-claude-opus-4-1-20250805-thinking", 0)
                .unwrap()
                .id,
            "claude-opus-4-1"
        );
        assert_eq!(
            cat.resolve_price("anti-claude-opus-4-6-high", 0)
                .unwrap()
                .id,
            "claude-opus-4-6"
        );
        assert_eq!(
            cat.resolve_price("ag-gemini-2.5-pro-preview-05-06-high", 0)
                .unwrap()
                .id,
            "gemini-2.5-pro"
        );
        assert_eq!(cat.resolve_price("ag-o3-2025-04-16", 0).unwrap().id, "o3");
        assert_eq!(
            cat.resolve_price("gpt-daybreak-blue-latest", 0).unwrap().id,
            "gpt-5.6-sol"
        );
        assert_eq!(
            cat.resolve_price("gpt-daybreak-red-latest", 0).unwrap().id,
            "gpt-5.6-cyber"
        );
        assert_eq!(
            cat.resolve_price("gpt-image-2.5-sunburst-2026-09-08", 0)
                .unwrap()
                .id,
            "gpt-image-2.5-sunburst"
        );
    }

    #[test]
    fn pricing_three_layer_precedence_gap_fill_and_dated_override_rules() {
        let cat = PriceCatalog::new();
        let id = "claude-sonnet-5-5";
        let b = cat.resolve_price(id, 0).unwrap();
        assert_eq!(b.source, "builtin");
        assert_eq!(b.version.as_deref(), Some(BUILTIN_PRICE_VERSION));
        close(b.price.cache_read, 0.1);

        // Layer 2: models.dev (both raw API shape and persisted DB snapshot shape)
        let md_raw_api = json!({
            "fetched_at": "2026-12-07T00:00:00.000Z",
            "anthropic": {
                "models": {
                    "claude-sonnet-5-5": {
                        "name": "Sonnet 5.5",
                        "limit": { "context": 200000 },
                        "cost": { "input": 2.0, "output": 10.0, "cache_read": 9.0 }
                    },
                    "claude-opus-5-5": {
                        "name": "Opus 5.5",
                        "cost": { "input": 4.0, "output": 20.0, "cache_read": 0.2, "cache_write": 5.0 }
                    },
                    "claude-haiku-5-5": {
                        "name": "Haiku 5.5",
                        "cost": {
                            "input": 0.1,
                            "output": 0.5,
                            "cache_read": 0.01,
                            "cache_write": 0.125,
                            "tiers": [{
                                "input": 0.5,
                                "output": 2.5,
                                "cache_read": 0.05,
                                "cache_write": 0.625,
                                "tier": { "type": "context", "size": 100000 }
                            }]
                        }
                    },
                    "claude-haiku-4-5-20251001": {
                        "cost": { "input": 1.0, "output": 5.0, "cache_read": 0.1 }
                    }
                }
            }
        });
        cat.update_from_settings_json(None, Some(&md_raw_api));
        let from_dev = cat.resolve_price(id, 0).unwrap();
        assert_eq!(from_dev.source, "models.dev");
        assert_eq!(
            from_dev.version.as_deref(),
            Some("2026-12-07T00:00:00.000Z")
        );
        close(from_dev.price.cache_read, 9.0);
        // Missing 5m/1h filled as 1.25× / 2× input on Anthropic; per_call filled from builtin
        close(from_dev.price.cache_5m, 2.5);
        close(from_dev.price.cache_1h, 4.0);
        assert_eq!(
            from_dev.price.per_call,
            Some(PerCallRates {
                web_search: Some(0.01),
                ..Default::default()
            })
        );

        // Gap-filling: models.dev Opus 5.5 without `fast` mode inherits builtin `fast`
        let (opus_dev, opus_modes) = cat
            .resolve_price_with_mode_sources("claude-opus-5-5", 0)
            .unwrap();
        assert_eq!(opus_dev.source, "models.dev");
        assert_eq!(opus_modes.get("fast").map(String::as_str), Some("builtin"));
        close(opus_dev.price.modes["fast"].input, 8.0);
        close(opus_dev.price.modes["fast"].output, 40.0);

        // Context tier parsed from models.dev `tier: { type: "context", size: 100000 }`
        let haiku_dev = cat.resolve_price("claude-haiku-5-5", 0).unwrap();
        assert_eq!(haiku_dev.price.tiers.len(), 1);
        assert_eq!(haiku_dev.price.tiers[0].above, 100_000);
        close(haiku_dev.price.tiers[0].cache_5m, 0.625);
        close(haiku_dev.price.tiers[0].cache_1h, 1.0);

        // Layer 1 override precedence: `anthropic/<id>` > `anthropic/*` > `*/<id>` > `models.dev` > `builtin`
        let full = |cr: f64| {
            json!({
                "input": 9.0,
                "output": 11.0,
                "cache_read": cr,
                "cache_5m": 11.25,
                "cache_1h": 18.0,
                "updated_at": "2026-12-07T01:00:00.000Z"
            })
        };
        cat.update_from_settings_json(
            Some(&json!({ "*/claude-sonnet-5-5": full(3.0) })),
            Some(&md_raw_api),
        );
        close(cat.resolve_price(id, 0).unwrap().price.cache_read, 3.0);

        cat.update_from_settings_json(
            Some(&json!({
                "*/claude-sonnet-5-5": full(3.0),
                "anthropic/*": full(2.0),
            })),
            Some(&md_raw_api),
        );
        close(cat.resolve_price(id, 0).unwrap().price.cache_read, 2.0);
        // `anthropic/*` on dated `claude-opus-5-5-20261001` resolves canonical `claude-opus-5-5` & keeps builtin `fast`!
        let (dated_opus, dated_modes) = cat
            .resolve_price_with_mode_sources("claude-opus-5-5-20261001", 0)
            .unwrap();
        assert_eq!(dated_opus.id, "claude-opus-5-5");
        assert_eq!(dated_opus.source, "override");
        assert_eq!(dated_modes.get("fast").map(String::as_str), Some("builtin"));
        close(dated_opus.price.modes["fast"].input, 8.0);

        cat.update_from_settings_json(
            Some(&json!({
                "*/claude-sonnet-5-5": full(3.0),
                "anthropic/*": full(2.0),
                "anthropic/claude-sonnet-5-5": full(1.0),
                "anthropic/claude-haiku-4-5": full(4.5),
                // Partial invalid override is ignored (falls back cleanly)
                "openai/gpt-5.5": { "output": 1.0, "cache_read": 0.0 }
            })),
            Some(&md_raw_api),
        );
        close(cat.resolve_price(id, 0).unwrap().price.cache_read, 1.0);
        // Canonical override `anthropic/claude-haiku-4-5` wins over dated `models.dev` snapshot!
        let dated_haiku = cat.resolve_price("claude-haiku-4-5-20251001", 0).unwrap();
        assert_eq!(dated_haiku.source, "override");
        close(dated_haiku.price.input, 9.0);
        assert_eq!(cat.resolve_price("gpt-5.5", 0).unwrap().source, "builtin");

        // Persisted DB `settings['price_catalog_modelsdev']` shape (`{ platform: { id: { price } } }`)
        let persisted_md = json!({
            "fetched_at": "2026-12-07T02:00:00.000Z",
            "status": "ok",
            "google": {
                "gemini-4-hydrogen": {
                    "name": "Hydrogen",
                    "context": 1000000,
                    "price": {
                        "input": 2.0,
                        "output": 8.0,
                        "cache_read": 0.1,
                        "cache_5m": 2.0,
                        "cache_1h": 2.0
                    }
                }
            }
        });
        cat.update_from_settings_json(None, Some(&persisted_md));
        let hydro = cat.resolve_price("gemini-4-hydrogen", 0).unwrap();
        assert_eq!(hydro.source, "models.dev");
        close(hydro.price.cache_5m, 2.0);
        close(hydro.price.cache_1h, 2.0);
        let entry = cat
            .list_catalog(0)
            .into_iter()
            .find(|e| e.platform == PricingPlatform::Google && e.id == "gemini-4-hydrogen")
            .unwrap();
        assert!(entry.diff);
    }

    #[test]
    fn gpt6_modes_fill_catalog_gaps_across_the_272k_boundary() {
        // Standard USD at 272000 and 272001 prompt tokens, including 100k cache reads.
        for (model, short, long, flex) in [
            ("gpt-6.3-astra", 1.456, 2.892016, false),
            ("gpt-6-sol", 0.374, 0.743004, true),
            ("gpt-6-luna", 0.0187, 0.0371502, true),
            ("gpt-6.1-terra", 0.182, 0.361502, true),
        ] {
            let cat = PriceCatalog::new();
            let charge = |tier: &str, prompt: u64| {
                let input = UnifiedPricingInput::from_wire_usage_json(&json!({
                    "input_tokens":prompt, "input_tokens_details":{"cached_tokens":100_000},
                    "output_tokens":1_000, "service_tier":tier
                }));
                cat.calculate_cost(model, &input, 1.5, 0)
            };
            close(charge("standard", 272_000).total_cost, short);
            close(charge("standard", 272_001).total_cost, long);
            let snapshot = json!({"openai": {(model): {"price": {
                "input":8,"output":40,"cache_read":0.4,"modes":{}
            }}}});
            cat.update_from_settings_json(None, Some(&snapshot));
            let (base, sources) = cat.resolve_price_with_mode_sources(model, 0).unwrap();
            assert_eq!(base.source, "models.dev");
            assert_eq!(sources["priority"], BUILTIN_PRICE_SOURCE);
            for (tier, factor) in [("fast", 2.0), ("priority", 2.0), ("flex", 0.5)] {
                if tier == "flex" && !flex {
                    assert!(!charge(tier, 272_000).known);
                    continue;
                }
                for (prompt, usd) in [(272_000, short), (272_001, long)] {
                    let cost = charge(tier, prompt);
                    assert!(cost.known, "{model} {tier}");
                    assert_eq!(cost.long_context, prompt > 272_000);
                    close(cost.total_cost, usd * factor);
                    close(cost.actual_cost, round8(usd * factor * 1.5));
                }
            }
            assert!(!charge("ultrafast", 272_000).known);
            let manual = json!({(format!("openai/{model}")): {
                "input":9,"output":44,"cache_read":0.5,
                "modes":{"priority":{"input":20,"output":90,"cache_read":1}}
            }});
            cat.update_from_settings_json(Some(&manual), Some(&snapshot));
            close(charge("fast", 272_001).total_cost, 3.63002);
        }
    }

    #[test]
    fn pricing_openai_tiers_272k_unpriced_and_ultrafast_promotion_parity() {
        let cat = PriceCatalog::new();
        let during_promo = ULTRAFAST_PROMOTION_END_MS - 1;
        let after_promo = ULTRAFAST_PROMOTION_END_MS;

        // Ultrafast 3× promo vs 6× post-promo on `gpt-6.2-sol`, always 6× on `gpt-6.1-sol`, unpriced on `gpt-6-luna`
        let uf_in = UnifiedPricingInput {
            input_tokens: 100_000,
            output_tokens: 100_000,
            service_tier: Some("ultrafast".to_owned()),
            ..Default::default()
        };
        let promo = cat.calculate_cost("gpt-6.2-sol", &uf_in, 1.0, during_promo);
        assert!(promo.known);
        assert_eq!(promo.mode, "ultrafast");
        assert_eq!(promo.service_tier.as_deref(), Some("ultrafast"));
        close(promo.total_cost, 3.6);

        let post = cat.calculate_cost("gpt-6.2-sol", &uf_in, 1.0, after_promo);
        close(post.total_cost, 7.2);

        let g61 = cat.calculate_cost("gpt-6.1-sol", &uf_in, 1.0, during_promo);
        close(g61.total_cost, 7.2);

        assert!(
            !cat.calculate_cost("gpt-6-luna", &uf_in, 1.0, during_promo)
                .known
        );

        // Ultrafast >272K long-context selection (prompt = uncached + cached)
        let uf_at_272k = UnifiedPricingInput::from_wire_usage_json(&json!({
            "input_tokens": 272_000,
            "output_tokens": 100_000,
            "input_tokens_details": { "cached_tokens": 100_000 },
            "service_tier": "ultrafast"
        }));
        assert!(
            !cat.calculate_cost("gpt-6.2-sol", &uf_at_272k, 1.0, during_promo)
                .long_context
        );
        let uf_above_272k = UnifiedPricingInput::from_wire_usage_json(&json!({
            "input_tokens": 300_000,
            "output_tokens": 100_000,
            "input_tokens_details": { "cached_tokens": 100_000 },
            "service_tier": "ultrafast"
        }));
        let long_uf = cat.calculate_cost("gpt-6.2-sol", &uf_above_272k, 1.0, during_promo);
        assert!(long_uf.long_context);
        close(long_uf.input_cost, 2.4);
        close(long_uf.cache_read_cost, 0.06);
        close(long_uf.output_cost, 4.5);

        // `service_tier: "priority"` maps `service_tier="fast"`, `mode="priority"`;
        // `gpt-5.5` above 272K on `priority` is unpriced; `gpt-5.6-cyber` above 272K is unpriced;
        // `gpt-6.2-sol` on `flex` has no published band -> unpriced!
        let prio_100k = UnifiedPricingInput {
            input_tokens: 100_000,
            output_tokens: 100_000,
            service_tier: Some("priority".to_owned()),
            ..Default::default()
        };
        let g55_fast = cat.calculate_cost("gpt-5.5", &prio_100k, 1.0, 0);
        assert!(g55_fast.known);
        assert_eq!(g55_fast.service_tier.as_deref(), Some("fast"));
        assert_eq!(g55_fast.mode, "priority");
        close(g55_fast.total_cost, 8.75);

        let g55_long_prio = UnifiedPricingInput {
            input_tokens: 300_000,
            service_tier: Some("priority".to_owned()),
            ..Default::default()
        };
        assert!(!cat.calculate_cost("gpt-5.5", &g55_long_prio, 1.0, 0).known);
        assert!(
            !cat.calculate_cost(
                "gpt-5.6-cyber",
                &UnifiedPricingInput {
                    input_tokens: 300_000,
                    ..Default::default()
                },
                1.0,
                0,
            )
            .known
        );
        assert!(
            !cat.calculate_cost(
                "gpt-6.2-sol",
                &UnifiedPricingInput {
                    input_tokens: 10,
                    service_tier: Some("flex".to_owned()),
                    ..Default::default()
                },
                1.0,
                0,
            )
            .known
        );
        assert!(
            !cat.calculate_cost(
                "gpt-5.5",
                &UnifiedPricingInput {
                    input_tokens: 10,
                    service_tier: Some("scale".to_owned()),
                    ..Default::default()
                },
                1.0,
                0,
            )
            .known
        );

        // GPT-5.6-sol fast long context keeps 1.25× cache write on long-fast input
        let g56_long_fast = UnifiedPricingInput::from_wire_usage_json(&json!({
            "input_tokens": 400_000,
            "output_tokens": 0,
            "input_tokens_details": { "cached_tokens": 100_000, "cache_write_tokens": 100_000 },
            "service_tier": "priority"
        }));
        let c56 = cat.calculate_cost("gpt-5.6-sol", &g56_long_fast, 1.0, 0);
        assert!(c56.long_context);
        close(c56.input_cost, 4.0);
        close(c56.cache_read_cost, 0.2);
        close(c56.cache_creation_cost, 2.5);
    }

    #[test]
    fn openai_write_ttls_are_disjoint_and_use_the_inclusive_context_band() {
        let cat = PriceCatalog::new();
        for n in [271999, 272000, 272001] {
            for (tier, boost) in [("default", 1.), ("priority", 2.)] {
                let mut u = json!({"input_tokens":n,"output_tokens":100,"service_tier":tier,
                    "input_tokens_details":{"cached_tokens":4000,"cache_write_tokens":7000,
                    "cache_write_tokens_details":{"ttl_30m_tokens":3000,"ttl_12h_tokens":4000}}});
                for detailed in [true, false] {
                    let usage = UnifiedPricingInput::from_wire_usage_json(&u);
                    let c = cat.calculate_cost("gpt-6.3-astra", &usage, 1.5, 0);
                    assert!(c.known);
                    assert_eq!(c.long_context, n > 272000);
                    let (p, out, r) = if n > 272000 {
                        (16., 60., 0.8)
                    } else {
                        (8., 40., 0.4)
                    };
                    let write = if detailed { 13750. } else { 8750. };
                    close(c.cache_creation_cost, write * p * boost / 1e6);
                    close(
                        c.actual_cost,
                        ((n as f64 - 11000. + write) * p + out * 100. + r * 4000.) * boost * 1.5
                            / 1e6,
                    );
                    assert_eq!(
                        (c.cache_creation_5m_tokens, c.cache_creation_1h_tokens),
                        (0, 0)
                    );
                    u["input_tokens_details"]
                        .as_object_mut()
                        .unwrap()
                        .remove("cache_write_tokens_details");
                }
            }
        }
    }

    #[test]
    fn pricing_gemini_200k_and_carbon_3x_oauth_multiplier() {
        let cat = PriceCatalog::new();
        let base_in = UnifiedPricingInput {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            cache_creation_tokens: 1_000_000,
            channel: PricingChannelContext {
                via: Some("gemini_api_key".to_owned()),
                auth_method: None,
            },
            ..Default::default()
        };
        let api_direct = cat.calculate_cost("gemini-4-carbon", &base_in, 1.0, 0);
        assert!(api_direct.known);
        close(api_direct.input_cost, 4.0);
        close(api_direct.output_cost, 20.0);
        close(api_direct.cache_read_cost, 0.2);
        close(api_direct.cache_creation_cost, 4.0);
        close(api_direct.total_cost, 28.2);

        let mut oauth_in = base_in.clone();
        oauth_in.channel.via = Some("craggemini".to_owned());
        let carbon_oauth = cat.calculate_cost("gemini-4-carbon-high", &oauth_in, 1.5, 0);
        assert!(carbon_oauth.known);
        assert_eq!(
            carbon_oauth.pricing_model.as_deref(),
            Some("gemini-4-carbon")
        );
        close(carbon_oauth.input_cost, 12.0);
        close(carbon_oauth.output_cost, 60.0);
        close(carbon_oauth.cache_read_cost, 0.6);
        close(carbon_oauth.cache_creation_cost, 12.0);
        close(carbon_oauth.total_cost, 84.6);
        close(carbon_oauth.actual_cost, round8(84.6 * 1.5));

        // Non-carbon Gemini stays 1× on OAuth; `gemini-3-pro` >200K activates long tier
        let long_g3 = cat.calculate_cost(
            "gemini-3-pro",
            &UnifiedPricingInput {
                input_tokens: 300_000,
                cache_creation_tokens: 100_000,
                channel: PricingChannelContext {
                    via: None,
                    auth_method: Some("oauth".to_owned()),
                },
                ..Default::default()
            },
            1.0,
            0,
        );
        assert!(long_g3.long_context);
        close(long_g3.input_cost, 1.2);
        close(long_g3.cache_creation_cost, 0.4);

        // Gemini 4 Neon/Argon/Hydrogen are flat-priced (no >200K tiers) and stay 1× on OAuth
        let flat_neon = cat.calculate_cost(
            "gemini-4-neon",
            &UnifiedPricingInput {
                input_tokens: 300_000,
                cache_creation_tokens: 100_000,
                channel: PricingChannelContext {
                    via: None,
                    auth_method: Some("oauth".to_owned()),
                },
                ..Default::default()
            },
            1.0,
            0,
        );
        assert!(!flat_neon.long_context);
        close(flat_neon.input_cost, 0.9);
        close(flat_neon.cache_creation_cost, 0.3);
    }

    #[test]
    fn pricing_web_search_advisor_and_image_surcharges_and_fail_closed() {
        let cat = PriceCatalog::new();

        // 1. Anthropic web_search ($0.01/call) + advisor_message per-model iterations
        let wire_adv = json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "server_tool_use": { "web_search_requests": 3 },
            "iterations": [
                { "type": "message", "model": "claude-sonnet-5", "input_tokens": 1000, "output_tokens": 200 },
                { "type": "advisor_message", "model": "claude-opus-5-5", "input_tokens": 300, "output_tokens": 40 },
                { "type": "advisor_message", "model": "claude-opus-5-5", "input_tokens": 120, "output_tokens": 10 },
                { "type": "advisor_message", "model": "claude-haiku-5-5", "input_tokens": 50, "output_tokens": 5 }
            ]
        });
        let parsed_adv = UnifiedPricingInput::from_wire_usage_json(&wire_adv);
        assert_eq!(parsed_adv.web_search_requests, 3);
        assert_eq!(parsed_adv.advisor_usage.len(), 2);
        assert_eq!(parsed_adv.advisor_usage[0].input_tokens, 420);
        assert_eq!(parsed_adv.advisor_usage[0].output_tokens, 50);

        let with_adv = cat.calculate_cost("claude-sonnet-5", &parsed_adv, 2.0, 0);
        let opus_only = cat.calculate_cost(
            "claude-opus-5-5",
            &UnifiedPricingInput {
                input_tokens: 420,
                output_tokens: 50,
                ..Default::default()
            },
            1.0,
            0,
        );
        let haiku_only = cat.calculate_cost(
            "claude-haiku-5-5",
            &UnifiedPricingInput {
                input_tokens: 50,
                output_tokens: 5,
                ..Default::default()
            },
            1.0,
            0,
        );
        let expected_adv = round8(opus_only.total_cost + haiku_only.total_cost);
        assert!(with_adv.known);
        close(with_adv.web_search_cost, 0.03);
        assert_eq!(with_adv.advisor_cost, Some(expected_adv));
        let plain_sonnet = round8(usd(1000, 2.0) + usd(200, 10.0) + 0.03);
        close(with_adv.total_cost, round8(plain_sonnet + expected_adv));
        close(with_adv.actual_cost, round8(with_adv.total_cost * 2.0));

        // Advisor fail-closed on unknown/missing advisor model
        let bad_adv = UnifiedPricingInput::from_wire_usage_json(&json!({
            "input_tokens": 1000,
            "output_tokens": 200,
            "iterations": [
                { "type": "advisor_message", "model": "claude-unknown-advisor-99", "input_tokens": 100, "output_tokens": 10 }
            ]
        }));
        let bad_res = cat.calculate_cost("claude-sonnet-5", &bad_adv, 1.0, 0);
        assert!(!bad_res.known);
        assert_eq!(bad_res.total_cost, 0.0);
        assert_eq!(bad_res.db_pricing_model(), UNPRICED_MODEL);
        let bad_cols = cat.cost_columns_from_usage("claude-sonnet-5", &bad_adv, 0);
        assert_eq!(bad_cols.total_cost, None);
        assert_eq!(bad_cols.pricing_model, UNPRICED_MODEL);

        // 2. Image pricing: mixed Responses row, dedicated `only: true` row, cached split, and fail-closed
        let img = sample_image_usage();
        let img_res = cat.image_cost_from_usage(&img, 0);
        assert!(img_res.known);
        assert_eq!(img_res.pricing_key.as_deref(), Some("gpt-image-2.6-flare"));
        close(img_res.image_cost.unwrap(), 0.0321);

        // Mixed Responses row (`gpt-6-luna` + `gpt-image-2.5-flare`)
        let mixed_in = UnifiedPricingInput {
            input_tokens: 1000,
            output_tokens: 100,
            image: Some(ImageUsageInput {
                model: Some("gpt-image-2.5-flare".to_owned()),
                ..sample_image_usage()
            }),
            ..Default::default()
        };
        let mixed_cols = cat.cost_columns_from_usage("gpt-6-luna", &mixed_in, 0);
        assert_eq!(mixed_cols.pricing_model, "gpt-6-luna");
        close(mixed_cols.image_cost.unwrap(), 0.0321);
        close(
            mixed_cols.total_cost.unwrap(),
            round8(usd(1000, 0.1) + usd(100, 0.5) + 0.0321),
        );

        // Ambiguous mixed text+image partial cache -> fail-closed across whole row!
        let mut ambiguous_img = sample_image_usage();
        ambiguous_img.cached_input_tokens = Some(50);
        assert!(!cat.image_cost_from_usage(&ambiguous_img, 0).known);
        let bad_mixed_cols = cat.cost_columns_from_usage(
            "gpt-6-luna",
            &UnifiedPricingInput {
                input_tokens: 1000,
                output_tokens: 100,
                image: Some(ambiguous_img),
                ..Default::default()
            },
            0,
        );
        assert_eq!(bad_mixed_cols.pricing_model, UNPRICED_MODEL);
        assert_eq!(bad_mixed_cols.total_cost, None);

        // Unambiguous all-cached mixed input (`cached == input`) succeeds
        let mut all_cached_img = sample_image_usage();
        all_cached_img.cached_input_tokens = Some(300);
        close(
            cat.image_cost_from_usage(&all_cached_img, 0)
                .image_cost
                .unwrap(),
            (100.0 * 1.25 + 200.0 * 2.0 + 1000.0 * 30.0) / 1e6,
        );

        // Dedicated Images endpoint (`only: true`)
        let mut only_img = sample_image_usage();
        only_img.only = true;
        only_img.model = Some("gpt-image-2.5-sunburst".to_owned());
        let only_cols = cat.cost_columns_from_usage(
            "gpt-image-2.5-sunburst",
            &UnifiedPricingInput {
                image: Some(only_img),
                ..Default::default()
            },
            0,
        );
        assert_eq!(only_cols.pricing_model, "gpt-image-2.5-sunburst");
        assert_eq!(only_cols.input_cost, Some(0.0));
        close(only_cols.image_cost.unwrap(), 0.0321);
        close(only_cols.total_cost.unwrap(), 0.0321);
    }

    #[test]
    fn pricing_validate_price_and_legacy_exports_stay_intact() {
        let v_ant = validate_price_json(
            &json!({"input": 2.0, "output": 10.0, "cache_read": 0.1}),
            Some(PricingPlatform::Anthropic),
        )
        .unwrap();
        close(v_ant.cache_5m, 2.5);
        close(v_ant.cache_1h, 4.0);

        let v_goo = validate_price_json(
            &json!({"input": 2.0, "output": 12.0, "cache_read": 0.2, "cache_5m": 0.5}),
            Some(PricingPlatform::Google),
        )
        .unwrap();
        close(v_goo.cache_5m, 0.5);
        close(v_goo.cache_1h, 0.5);

        assert!(
            validate_price_json(
                &json!({"input": 5.0, "output": 0.0, "cache_read": 1.25, "image": {"input": 8.0, "output": 30.0}}),
                Some(PricingPlatform::OpenAi),
            )
            .is_err()
        );

        let legacy = calculate_anthropic_cost(
            "claude-opus-5",
            &AnthropicPricingInput {
                input_tokens: 10_000,
                output_tokens: 15_000,
                ..Default::default()
            },
            1.0,
        );
        assert!(legacy.known);
        close(legacy.total_cost, 0.425);
    }

    #[test]
    fn force_sync_flush_on_request_quota_cap_and_gemini_images_channel_multiplier() {
        assert_eq!(
            channel_billing_multiplier(
                "gemini-4-carbon",
                &PricingChannelContext {
                    via: Some("gemini-images".to_owned()),
                    auth_method: None,
                },
            ),
            3.0
        );
        assert_eq!(
            channel_billing_multiplier(
                "gemini-4-carbon",
                &PricingChannelContext {
                    via: Some("gemini_api_key".to_owned()),
                    auth_method: None,
                },
            ),
            1.0
        );

        let mut rec = ApiKeyAuthRecord {
            id: "key_req_cap".into(),
            key_hash: "h".into(),
            owner_id: None,
            role: "user".into(),
            status: "active".into(),
            allowed_vms: Vec::new(),
            allowed_pool_ids: Vec::new(),
            allowed_models: Vec::new(),
            tier_policy: Some(json!({
                "quota_requests": 3,
                "quota_requests_used": 1,
            })),
            rate_multiplier: 1.0,
            quota_limit: None,
            quota_used: 0.0,
            window_5h: WindowQuotaState::default(),
            window_1d: WindowQuotaState::default(),
            window_7d: WindowQuotaState::default(),
            max_concurrency: None,
            ..Default::default()
        };
        assert!(!should_force_sync_flush(&rec, 0.0, 1_700_000_000_000));
        rec.tier_policy = Some(json!({
            "quota_requests": 3,
            "quota_requests_used": 2,
        }));
        // Even on $0.00 / unpriced requests, hitting `quota_requests` must force a synchronous flush.
        assert!(should_force_sync_flush(&rec, 0.0, 1_700_000_000_000));
    }

    #[test]
    fn stale_refresh_sequence_does_not_clobber_newer_override_snapshot() {
        let cat = PriceCatalog::new();
        let stale_seq = cat.begin_refresh();
        let newer_seq = cat.begin_refresh();
        let overrides = json!({
            "anthropic/claude-sonnet-4-6": {"input": 10.0, "output": 40.0, "cache_read": 1.0}
        });
        assert!(cat.commit_settings_json(newer_seq, Some(&overrides), None));
        assert!(!cat.commit_settings_json(stale_seq, None, None));
        let resolved = cat.resolve_price("claude-sonnet-4-6", 0).unwrap();
        assert_eq!(resolved.source, "override");
    }

    #[test]
    fn p2_should_force_sync_flush_on_quota_requests_cap() {
        let mut key = ApiKeyAuthRecord {
            quota_requests: 10,
            quota_requests_used: 8,
            ..Default::default()
        };
        assert!(!should_force_sync_flush_for_request(&key, 0.0, 1, 1000));
        key.quota_requests_used = 9;
        assert!(should_force_sync_flush_for_request(&key, 0.0, 1, 1000));
    }

    #[test]
    fn strip_preview_suffix_handles_multibyte_utf8() {
        assert_eq!(
            strip_preview_suffix("DE.md — 全局配置（公共层）"),
            "DE.md — 全局配置（公共层）"
        );
        assert_eq!(
            strip_preview_suffix("中文模型🎉-preview-05-06"),
            "中文模型🎉"
        );
    }

    #[test]
    fn pricing_gemini_4_builtin_rates_match_node_and_stay_flat_above_200k() {
        let cat = PriceCatalog::new();
        for (model, exp_in, exp_out, exp_cr) in [
            ("gemini-4-neon", 3.0, 15.0, 0.15),
            ("gemini-4-argon", 4.0, 20.0, 0.2),
            ("gemini-4-hydrogen", 1.5, 7.5, 0.075),
            ("gemini-helium", 1.5, 7.5, 0.075),
            ("gemini-Helium", 1.5, 7.5, 0.075),
            ("gemini-4-helium", 1.5, 7.5, 0.075),
            ("gemini-4-Helium-high", 1.5, 7.5, 0.075),
            ("gemini-4-helium(xhigh)", 1.5, 7.5, 0.075),
        ] {
            let resolved = cat.resolve_price(model, 0).expect(model);
            assert_eq!(resolved.source, "builtin");
            assert!(
                resolved.price.tiers.is_empty(),
                "{model} must have flat pricing (no tiers)"
            );
            close(resolved.price.input, exp_in);
            close(resolved.price.output, exp_out);
            close(resolved.price.cache_read, exp_cr);
            close(resolved.price.cache_5m, exp_in);
            close(resolved.price.cache_1h, exp_in);

            let res = cat.calculate_cost(
                model,
                &UnifiedPricingInput {
                    input_tokens: 300_000,
                    output_tokens: 100_000,
                    cache_read_tokens: 100_000,
                    ..Default::default()
                },
                1.0,
                0,
            );
            assert!(res.known);
            assert!(!res.long_context, "{model} must not activate long_context");
            close(res.input_cost, round8(usd(300_000, exp_in)));
            close(res.output_cost, round8(usd(100_000, exp_out)));
            close(res.cache_read_cost, round8(usd(100_000, exp_cr)));
        }
    }

    #[test]
    fn pricing_fill_gaps_never_backfills_builtin_tiers_onto_models_dev_or_override() {
        let cat = PriceCatalog::new();

        // 1. models.dev flat entry for a model that has builtin tiers (`gemini-3-pro` >200K)
        let md_flat = json!({
            "fetched_at": "2026-12-17T00:00:00.000Z",
            "status": "ok",
            "google": {
                "gemini-3-pro": {
                    "price": {
                        "input": 2.5,
                        "output": 12.5,
                        "cache_read": 0.25,
                        "cache_5m": 2.5,
                        "cache_1h": 2.5
                    }
                }
            }
        });
        cat.update_from_settings_json(None, Some(&md_flat));
        let md_res = cat.resolve_price("gemini-3-pro", 0).unwrap();
        assert_eq!(md_res.source, "models.dev");
        assert!(
            md_res.price.tiers.is_empty(),
            "models.dev flat price must not inherit builtin.tiers"
        );
        let md_cost = cat.calculate_cost(
            "gemini-3-pro",
            &UnifiedPricingInput {
                input_tokens: 300_000,
                output_tokens: 100_000,
                ..Default::default()
            },
            1.0,
            0,
        );
        assert!(!md_cost.long_context);
        close(md_cost.input_cost, round8(usd(300_000, 2.5)));
        close(md_cost.output_cost, round8(usd(100_000, 12.5)));

        // 2. Admin flat override on `claude-haiku-5-5` (builtin has >100K tier + web_search per_call)
        // must stay flat (no tiers backfilled) while STILL inheriting `per_call`.
        cat.update_from_settings_json(
            Some(&json!({
                "anthropic/claude-haiku-5-5": {
                    "input": 0.2,
                    "output": 1.0,
                    "cache_read": 0.02
                }
            })),
            None,
        );
        let ov_res = cat.resolve_price("claude-haiku-5-5", 0).unwrap();
        assert_eq!(ov_res.source, "override");
        assert!(
            ov_res.price.tiers.is_empty(),
            "flat override must not inherit builtin.tiers"
        );
        assert_eq!(
            ov_res.price.per_call,
            Some(PerCallRates {
                web_search: Some(0.01),
                ..Default::default()
            }),
            "fill_gaps must still backfill per_call from builtin"
        );
        let ov_cost = cat.calculate_cost(
            "claude-haiku-5-5",
            &UnifiedPricingInput {
                input_tokens: 150_000,
                output_tokens: 10_000,
                web_search_requests: 2,
                ..Default::default()
            },
            1.0,
            0,
        );
        assert!(!ov_cost.long_context);
        close(ov_cost.input_cost, round8(usd(150_000, 0.2)));
        close(ov_cost.web_search_cost, 0.02);
    }

    #[test]
    fn openai_fast_alias_bills_priority_when_service_tier_omitted() {
        let cat = PriceCatalog::new();
        let usage = UnifiedPricingInput {
            input_tokens: 100_000,
            output_tokens: 10_000,
            cache_read_tokens: 20_000,
            ..Default::default()
        };
        let std_cost = cat.calculate_cost("gpt-5.5", &usage, 1.0, 0);
        assert!(std_cost.known);
        assert_eq!(std_cost.mode, "standard");
        assert_eq!(std_cost.service_tier.as_deref(), Some("standard"));
        close(std_cost.total_cost, round8(0.81));

        // `-fast` suffix with omitted service_tier bills at OpenAI priority (2.5x on gpt-5.5).
        for alias in ["gpt-5.5-fast", "openai/gpt-5.5-fast"] {
            let fast_cost = cat.calculate_cost(alias, &usage, 1.0, 0);
            assert!(fast_cost.known, "{alias} must be known");
            assert_eq!(fast_cost.pricing_model.as_deref(), Some("gpt-5.5"));
            assert_eq!(fast_cost.mode, "priority");
            assert_eq!(fast_cost.service_tier.as_deref(), Some("fast"));
            close(fast_cost.input_cost, round8(1.25));
            close(fast_cost.output_cost, round8(0.75));
            close(fast_cost.cache_read_cost, round8(0.025));
            close(fast_cost.total_cost, round8(2.025));
        }

        // Explicit service_tier (e.g. flex) is still respected when provided directly.
        let flex_usage = UnifiedPricingInput {
            service_tier: Some("flex".to_owned()),
            ..usage
        };
        let flex_cost = cat.calculate_cost("gpt-5.5-fast", &flex_usage, 1.0, 0);
        assert!(flex_cost.known);
        assert_eq!(flex_cost.mode, "flex");
    }
}
