//! Anthropic USD pricing & quota sync-flush policy aligned 1:1 with
//! `src/lib/admin/builtin-rates.mjs` (`BUILTIN_SOURCE = "builtin-2026-10-14"`)
//! and `src/lib/admin/pricing.mjs`.

use crate::error::parse_rfc3339_ms;
use gateway_proto::{CacheTtl, TokenUsage};
use gateway_store::{ApiKeyAuthRecord, WindowQuotaState};

pub const BUILTIN_PRICE_SOURCE: &str = "builtin";
pub const BUILTIN_PRICE_VERSION: &str = "builtin-2026-10-14";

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

/// Official Anthropic list-price snapshot (USD / 1M tokens) matching `builtin-rates.mjs:65-100`.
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

/// Anthropic aliases matching `BUILTIN_ALIASES` in `builtin-rates.mjs:360-374`.
fn lookup_anthropic_alias(id: &str) -> Option<&'static str> {
    match id {
        "fable" => Some("claude-fable-5"),
        "mythos" => Some("claude-mythos-5"),
        "opus" => Some("claude-opus-5"),
        "sonnet" => Some("claude-sonnet-5-5"),
        "haiku" => Some("claude-haiku-4-5"),
        "claude-fable-5.1" => Some("claude-fable-5-1"),
        "claude-fable-5.2" => Some("claude-fable-5-2"),
        "claude-mythos-5.1" => Some("claude-mythos-5-1"),
        "claude-mythos-5.2" => Some("claude-mythos-5-2"),
        "claude-opus-5.5" => Some("claude-opus-5-5"),
        "claude-sonnet-5.5" => Some("claude-sonnet-5-5"),
        "claude-haiku-5.5" => Some("claude-haiku-5-5"),
        "claude-haiku-3-5" => Some("claude-3-5-haiku"),
        _ => None,
    }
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

impl AnthropicPricingInput {
    pub fn from_token_usage(
        usage: &TokenUsage,
        cache_ttl: Option<CacheTtl>,
        fast_mode: bool,
    ) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_input_tokens,
            cache_creation_tokens: usage.cache_creation_input_tokens,
            cache_creation_5m_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_ttl,
            fast_mode,
        }
    }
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

/// Strip vendor prefix, `[1m]` bracket suffix, `-fast`, and `ag-` prefix (matching `price-catalog.mjs`).
fn strip_model_decorations(raw: &str) -> (String, bool) {
    let last_seg = raw.trim().split('/').rfind(|s| !s.is_empty()).unwrap_or("");
    let no_bracket = if let Some(idx) = last_seg.rfind('[') {
        if last_seg.ends_with(']') {
            &last_seg[..idx]
        } else {
            last_seg
        }
    } else {
        last_seg
    };
    let lower = no_bracket.trim().to_ascii_lowercase();
    let (without_fast, fast_suffix) = if let Some(stripped) = lower.strip_suffix("-fast") {
        (stripped.to_owned(), true)
    } else {
        (lower, false)
    };
    let clean = if let Some(rest) = without_fast.strip_prefix("ag-") {
        if rest.starts_with("claude-") {
            rest.to_owned()
        } else {
            without_fast
        }
    } else {
        without_fast
    };
    (clean, fast_suffix)
}

fn strip_variant_suffixes(id: &str) -> String {
    let mut cur = id.to_owned();
    for _ in 0..3 {
        let prev = cur.clone();
        for suf in [
            "-thinking",
            "-minimal",
            "-low",
            "-medium",
            "-high",
            "-xhigh",
            "-preview",
        ] {
            if let Some(s) = cur.strip_suffix(suf) {
                cur = s.to_owned();
                break;
            }
        }
        if cur == prev {
            break;
        }
    }
    cur
}

fn strip_date_or_latest(id: &str) -> &str {
    if let Some(rest) = id.strip_suffix("-latest") {
        return rest;
    }
    let bytes = id.as_bytes();
    if bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
    {
        return &id[..bytes.len() - 9];
    }
    id
}

fn find_exact_price(candidate: &str) -> Option<&'static AnthropicModelPrice> {
    ANTHROPIC_RATES.iter().find(|p| p.id == candidate)
}

fn push_unique(candidates: &mut Vec<String>, s: String) {
    if !s.is_empty() && !candidates.contains(&s) {
        candidates.push(s);
    }
}

fn resolve_anthropic_price(raw_model: &str) -> Option<(&'static AnthropicModelPrice, bool)> {
    let (clean, fast_suffix) = strip_model_decorations(raw_model);
    if clean.is_empty() {
        return None;
    }

    let mut candidates: Vec<String> = Vec::with_capacity(8);

    let variant = strip_variant_suffixes(&clean);
    for base in [clean, variant] {
        let dashed = base.replace('.', "-");
        let base_nodate = strip_date_or_latest(&base).to_owned();
        let dashed_nodate = strip_date_or_latest(&dashed).to_owned();
        push_unique(&mut candidates, base);
        push_unique(&mut candidates, dashed);
        push_unique(&mut candidates, base_nodate);
        push_unique(&mut candidates, dashed_nodate);
    }

    // Expand builtin aliases (matching `catalogIdCandidates`).
    let snapshot = candidates.clone();
    for c in snapshot {
        if let Some(alias) = lookup_anthropic_alias(&c) {
            push_unique(&mut candidates, alias.to_owned());
            push_unique(&mut candidates, strip_date_or_latest(alias).to_owned());
        }
    }

    for cand in &candidates {
        if let Some(price) = find_exact_price(cand) {
            return Some((price, fast_suffix));
        }
    }
    None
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

    // Split cache creation tokens into 5m and 1h buckets (matches pricing.mjs:cacheSplit).
    let mut cache_5m = usage.cache_creation_5m_tokens;
    let mut cache_1h = usage.cache_creation_1h_tokens;
    let cache_total = usage
        .cache_creation_tokens
        .max(cache_5m.saturating_add(cache_1h));
    let unsplit = cache_total.saturating_sub(cache_5m.saturating_add(cache_1h));
    if unsplit > 0 {
        if usage.cache_ttl == Some(CacheTtl::OneHour) {
            cache_1h = cache_1h.saturating_add(unsplit);
        } else {
            cache_5m = cache_5m.saturating_add(unsplit);
        }
    }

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
/// - Total `quota_limit > 0 && quota_used + cost_usd >= quota_limit`; OR
/// - Any active rolling spend window (`5h`, `1d`, `7d`) with `limit > 0` reaches >= 95% of `limit`.
pub fn should_force_sync_flush(api_key: &ApiKeyAuthRecord, cost_usd: f64, now_ms: u64) -> bool {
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
