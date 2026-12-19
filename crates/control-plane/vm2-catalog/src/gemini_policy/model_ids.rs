//! Model-id helpers the inbound path needs (pure, no policy store).
//!
//! Ports from protocol/gemini-model-policy.mjs: `bareModelId` (:311), `isBlockedUpstreamId`
//! (:323), `isGeminiSeriesId` (:330), `extractImpliedModelEffort` (:280); from
//! gemini/model-catalog.mjs: `normalizeGeminiEffortToken` (:36), `effortFromThinkingBudget`
//! (:58), `thinkingBudgetFromEffort` (:70), `normalizeInboundEffortSignal` (:110),
//! `sortEfforts` (:145), `clampEffortToSupported` (:190), `abstractGeminiModelId` (:283),
//! `stripAntigravityPrefix` (:421), `isBlockedUpstreamGeminiModel` (:432),
//! `resolveGeminiModelAlias` (:444), `isAntigravityRoutedModel` (:463); from
//! protocol/gemini-convert.mjs: `parseInboundModelSpec` (:793), `normalizeEffort` (:777),
//! `effortFromBudget` (:824), `isGeminiCompactModel` (:6153); from gemini/pre-dispatch-bypass.mjs:
//! `geminiSkipsPreDispatch` (:18).

use super::js;
use super::jsre::LazyJsRegex;
use crate::js_re;

pub const ANTIGRAVITY_PREFIX: &str = "ag-";
pub const ANTIGRAVITY_CLAUDE_PREFIX: &str = "anti-";
pub const GEMINI_EFFORT_ORDER: [&str; 5] = ["minimal", "low", "medium", "high", "xhigh"];

// Verbatim Node patterns (vm2_jscompat engine: JS `\d` is ASCII-only, `/i` is ASCII-plus-simple
// case folding without `u`).
static GEMINI_MODEL_RE: LazyJsRegex = js_re!(r"^gemini-[a-z0-9][a-z0-9._-]{0,95}$", "i");
static BLOCKED_RE: LazyJsRegex = js_re!(r"(?:^tab_|(?:-disabled)$)", "i");
static PAREN_EFFORT_RE: LazyJsRegex = js_re!(r"\(([^()]+)\)$", "");
static TIER_SUFFIX_RE: LazyJsRegex = js_re!(
    r"-(minimal|low|medium|high|xhigh|extra-high|max|ultra)$",
    "i"
);
static CATALOG_EFFORT_SUFFIX_RE: LazyJsRegex = js_re!(
    r"-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$",
    "i"
);
static CATALOG_PAREN_TIER_RE: LazyJsRegex = js_re!(
    r"\((minimal|min|low|medium|med|high|xhigh|extra-high|extra_high|max|ultra)\)$",
    "i"
);
static MODEL_RE: LazyJsRegex = js_re!(r"^[a-z0-9][a-z0-9._-]{0,99}$", "");
static DIGITS_RE: LazyJsRegex = js_re!(r"^\d+$", "");
static SIGNED_DIGITS_RE: LazyJsRegex = js_re!(r"^-?\d+$", "");
static REAL_NS_RE: LazyJsRegex = js_re!(
    r"^(?:gemini-|ag-|claude-|gpt-|chatgpt-|codex|o[134](?:-|$))",
    "i"
);

/// `s.split('/').filter(Boolean).pop() || s`
fn last_path_segment(s: &str) -> &str {
    s.split('/').rfind(|p| !p.is_empty()).unwrap_or(s)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let cut = s.len().checked_sub(suffix.len())?;
    if s.is_char_boundary(cut) && s[cut..].eq_ignore_ascii_case(suffix) {
        Some(&s[..cut])
    } else {
        None
    }
}

/// JS `String#toLowerCase` for the ASCII-dominated ids here (full Unicode lowering).
fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// gemini-model-policy.mjs:257 `normalizeImpliedEffortToken`.
fn normalize_implied_effort_token(raw: &str) -> Option<&'static str> {
    let s = lower(js::trim(raw));
    if s.is_empty() {
        return None;
    }
    match s.as_str() {
        "none" | "off" | "disabled" | "0" => return Some("none"),
        "minimal" => return Some("minimal"),
        "low" => return Some("low"),
        "medium" | "med" | "auto" | "adaptive" => return Some("medium"),
        "high" => return Some("high"),
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => return Some("xhigh"),
        _ => {}
    }
    if DIGITS_RE.test(&s) {
        let budget: f64 = s.parse().unwrap_or(f64::NAN);
        return Some(if budget == 0.0 {
            "none"
        } else if budget <= 1024.0 {
            "minimal"
        } else if budget <= 4096.0 {
            "low"
        } else if budget <= 12288.0 {
            "medium"
        } else if budget <= 24576.0 {
            "high"
        } else {
            "xhigh"
        });
    }
    None
}

/// gemini-model-policy.mjs:280 `extractImpliedModelEffort`.
pub fn extract_implied_model_effort(raw: &str) -> Option<&'static str> {
    let s0 = js::trim(raw);
    if s0.is_empty() {
        return None;
    }
    let seg = last_path_segment(s0);
    let seg = strip_prefix_ci(seg, "models/").unwrap_or(seg);
    let mut s = js::trim(seg).to_owned();
    if let Some(cut) = strip_suffix_ci(&s, "[1m]") {
        s = cut.to_owned();
    }
    if let Some(c) = PAREN_EFFORT_RE.exec(&s) {
        if let Some(parsed) = normalize_implied_effort_token(c.group(1).unwrap_or("")) {
            return Some(parsed);
        }
        let start = c.start;
        s.truncate(start);
    }
    let s = strip_suffix_ci(&s, "-latest").unwrap_or(&s).to_owned();
    let s = strip_suffix_ci(&s, "-thinking").unwrap_or(&s).to_owned();
    if let Some(c) = TIER_SUFFIX_RE.exec(&s) {
        return normalize_implied_effort_token(c.group(1).unwrap_or(""));
    }
    None
}

/// gemini-model-policy.mjs:311 `bareModelId`.
pub fn bare_model_id(raw: &str) -> String {
    let s = js::trim(raw);
    if s.is_empty() {
        return String::new();
    }
    let seg = last_path_segment(s);
    let seg = strip_prefix_ci(seg, "models/").unwrap_or(seg);
    let mut bare = js::trim(seg).to_owned();
    if let Some(cut) = strip_suffix_ci(&bare, "[1m]") {
        bare = cut.to_owned();
    }
    if let Some(c) = PAREN_EFFORT_RE.exec(&bare)
        && normalize_implied_effort_token(c.group(1).unwrap_or("")).is_some()
    {
        let start = c.start;
        bare.truncate(start);
    }
    js::trim(&bare).to_owned()
}

/// gemini-model-policy.mjs:323 `isBlockedUpstreamId`.
pub fn is_blocked_upstream_id(raw: &str) -> bool {
    let bare = bare_model_id(raw);
    if bare.is_empty() {
        return false;
    }
    let stripped = strip_prefix_ci(&bare, "ag-").unwrap_or(&bare);
    BLOCKED_RE.test(&bare) || BLOCKED_RE.test(stripped)
}

/// gemini-model-policy.mjs:330 `isGeminiSeriesId`.
pub fn is_gemini_series_id(id: &str) -> bool {
    let bare = bare_model_id(id);
    if bare.is_empty() || bare.ends_with('-') || bare.ends_with('.') {
        return false;
    }
    GEMINI_MODEL_RE.test(&bare)
}

/// gemini/pre-dispatch-bypass.mjs:18 `geminiSkipsPreDispatch` (fork 1.4.238.5): Google Gemini
/// series ids skip the unified pre-dispatch gate (JEV review); `ag-*` third-party models keep it.
pub fn gemini_skips_pre_dispatch(model: &str) -> bool {
    is_gemini_series_id(model)
}

/// model-catalog.mjs:36 `normalizeGeminiEffortToken`.
pub fn normalize_gemini_effort_token(raw: &str) -> &'static str {
    let s = lower(js::trim(raw));
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s);
    match s {
        "minimal" | "min" => "minimal",
        "low" => "low",
        "medium" | "med" => "medium",
        "high" => "high",
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => "xhigh",
        _ => "",
    }
}

/// model-catalog.mjs:50 `isDisabledEffortToken`.
pub fn is_disabled_effort_token(raw: &str) -> bool {
    let s = lower(js::trim(raw));
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s);
    matches!(s, "off" | "none" | "disabled" | "0")
}

/// model-catalog.mjs:58 `effortFromThinkingBudget`.
pub fn effort_from_thinking_budget(n: f64) -> &'static str {
    if !n.is_finite() {
        return "";
    }
    if n == 0.0 {
        "none"
    } else if n < 0.0 {
        "medium"
    } else if n <= 1024.0 {
        "minimal"
    } else if n <= 4096.0 {
        "low"
    } else if n <= 12288.0 {
        "medium"
    } else if n <= 24576.0 {
        "high"
    } else {
        "xhigh"
    }
}

/// model-catalog.mjs:70 `thinkingBudgetFromEffort`.
pub fn thinking_budget_from_effort(effort: &str, min_budget: f64, max_budget: f64) -> f64 {
    let raw = lower(js::trim(effort));
    let raw = raw.strip_prefix("thinking_level_").unwrap_or(&raw);
    if raw.is_empty() || is_disabled_effort_token(raw) {
        return 0.0;
    }
    let raw_budget = match raw {
        "minimal" | "min" => 1024.0,
        "low" => 4096.0,
        "medium" | "med" | "auto" | "adaptive" => 8192.0,
        "high" => 16384.0,
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => 24576.0,
        _ => 8192.0,
    };
    let lo = if min_budget.is_finite() && min_budget > 0.0 {
        js::math_round(min_budget)
    } else {
        0.0
    };
    let hi = if max_budget.is_finite() && max_budget > 0.0 {
        js::math_round(max_budget)
    } else {
        24576.0
    };
    lo.max(hi.min(raw_budget))
}

/// model-catalog.mjs:110 `normalizeInboundEffortSignal` for a string signal (numbers go
/// through [`effort_from_thinking_budget`]).
pub fn normalize_inbound_effort_signal(raw: &str) -> &'static str {
    let s = lower(js::trim(raw));
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s);
    if s.is_empty() {
        return "";
    }
    if is_disabled_effort_token(s) {
        return "none";
    }
    if s == "auto" || s == "adaptive" {
        return "auto";
    }
    if s == "max" {
        return "max";
    }
    let named = normalize_gemini_effort_token(s);
    if !named.is_empty() {
        return named;
    }
    if SIGNED_DIGITS_RE.test(s) {
        return effort_from_thinking_budget(s.parse().unwrap_or(f64::NAN));
    }
    ""
}

fn effort_rank(e: &str) -> Option<usize> {
    GEMINI_EFFORT_ORDER.iter().position(|x| *x == e)
}

/// model-catalog.mjs:145 `sortEfforts`.
pub fn sort_efforts<S: AsRef<str>>(tiers: &[S]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for t in tiers {
        let norm = normalize_gemini_effort_token(t.as_ref());
        if !norm.is_empty() && effort_rank(norm).is_some() && !out.contains(&norm) {
            out.push(norm);
        }
    }
    out.sort_by_key(|e| effort_rank(e).unwrap_or(usize::MAX));
    out
}

/// model-catalog.mjs:170 `clampEffortToAvailable`.
pub(crate) fn clamp_effort_to_available(target: &str, available: &[String]) -> String {
    let sorted = sort_efforts(available);
    if sorted.is_empty() {
        return String::new();
    }
    let norm = normalize_gemini_effort_token(target);
    let normalized_target = if norm.is_empty() { target } else { norm };
    if sorted.contains(&normalized_target) {
        return normalized_target.to_owned();
    }
    let Some(target_idx) = effort_rank(normalized_target) else {
        return sorted[0].to_owned();
    };
    let mut best = sorted[0];
    let mut best_dist = effort_rank(best).unwrap_or(0).abs_diff(target_idx);
    for cand in sorted.iter().skip(1) {
        let dist = effort_rank(cand).unwrap_or(0).abs_diff(target_idx);
        if dist < best_dist {
            best = cand;
            best_dist = dist;
        }
    }
    best.to_owned()
}

/// model-catalog.mjs:190 `clampEffortToSupported`.
pub fn clamp_effort_to_supported<S: AsRef<str>>(effort: &str, supported: &[S]) -> String {
    if supported.is_empty() {
        return String::new();
    }
    let raw = lower(js::trim(effort));
    let raw = raw
        .strip_prefix("thinking_level_")
        .unwrap_or(&raw)
        .to_owned();
    if raw.is_empty() || is_disabled_effort_token(&raw) {
        return String::new();
    }
    let lower_list: Vec<String> = supported
        .iter()
        .map(|i| lower(js::trim(i.as_ref())))
        .collect();
    if raw == "max" && lower_list.iter().any(|x| x == "max") {
        return "max".to_owned();
    }
    let target = if raw == "auto" || raw == "adaptive" {
        "medium".to_owned()
    } else {
        raw
    };
    clamp_effort_to_available(&target, &lower_list)
}

/// model-catalog.mjs:421 `stripAntigravityPrefix` (strips `anti-` or `ag-`).
pub fn strip_antigravity_prefix(model: &str) -> &str {
    let s = js::trim(model);
    if let Some(rest) = strip_prefix_ci(s, ANTIGRAVITY_CLAUDE_PREFIX) {
        if rest.len() >= 7 && rest[..7].eq_ignore_ascii_case("claude-") {
            return rest;
        }
    }
    strip_prefix_ci(s, ANTIGRAVITY_PREFIX).unwrap_or(s)
}

/// model-catalog.mjs:216 `isGoogleGeminiBase`.
pub fn is_google_gemini_base(model: &str) -> bool {
    let t = js::trim(model);
    let stripped = strip_prefix_ci(t, "models/").unwrap_or(t);
    if stripped.is_empty() {
        return false;
    }
    let b = stripped.as_bytes();
    b.len() > 7 && stripped[..7].eq_ignore_ascii_case("gemini-") && b[7].is_ascii_alphanumeric()
}

/// model-catalog.mjs:237 `isAntigravityClaudeBase` (`anti-claude-*` or bare `claude-*`; rejects legacy `ag-claude-*`).
pub fn is_antigravity_claude_base(model: &str) -> bool {
    let t = js::trim(model);
    let stripped = strip_prefix_ci(t, "models/").unwrap_or(t);
    let core = strip_prefix_ci(stripped, ANTIGRAVITY_CLAUDE_PREFIX).unwrap_or(stripped);
    let b = core.as_bytes();
    b.len() > 7 && core[..7].eq_ignore_ascii_case("claude-") && b[7].is_ascii_alphanumeric()
}

/// Abstracted model id (model-catalog.mjs:283 `abstractGeminiModelId`, Google branch; other
/// providers keep the id unchanged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbstractModel {
    pub base_id: String,
    pub effort: &'static str,
    pub is_tiered: bool,
}

/// Canonicalizes builtin Google model aliases (currently `gemini-4-helium` -> `gemini-helium`
/// and case-insensitive `gemini-Helium` / `gemini-4-Helium` variants, preserving any effort or
/// variant suffix in lowercase).
pub fn canonicalize_builtin_google_model_id(raw: &str) -> Option<String> {
    let trimmed = js::trim(raw);
    if trimmed.is_empty() {
        return None;
    }
    let lw = lower(trimmed);
    if lw == "gemini-4-helium" {
        return Some("gemini-helium".to_owned());
    }
    if let Some(rest) = lw.strip_prefix("gemini-4-helium-") {
        if !rest.is_empty() {
            return Some(format!("gemini-helium-{rest}"));
        }
    }
    if let Some(rest) = lw.strip_prefix("gemini-4-helium(") {
        return Some(format!("gemini-helium({rest}"));
    }
    if lw == "gemini-helium" || lw.starts_with("gemini-helium-") || lw.starts_with("gemini-helium(")
    {
        return Some(lw);
    }
    None
}

/// model-catalog.mjs:283 `abstractGeminiModelId(rawId, 'google')`.
pub fn abstract_google_model_id(raw_id: &str) -> AbstractModel {
    let raw = js::trim(raw_id);
    let without = strip_prefix_ci(raw, "models/").unwrap_or(raw);
    let without = js::trim(without);
    if raw.is_empty() || !is_google_gemini_base(without) {
        return AbstractModel {
            base_id: without.to_owned(),
            effort: "",
            is_tiered: false,
        };
    }
    let mut base = without.to_owned();
    let mut effort = "";
    let mut tiered = false;
    if let Some(c) = CATALOG_PAREN_TIER_RE.exec(&base) {
        let m0 = c.start;
        if m0 > 0 {
            let norm = normalize_gemini_effort_token(c.group(1).unwrap_or(""));
            if !norm.is_empty() {
                base.truncate(m0);
                effort = norm;
                tiered = true;
            }
        }
    } else if let Some(c) = CATALOG_EFFORT_SUFFIX_RE.exec(&base) {
        let m0 = c.start;
        if m0 > 0 {
            let norm = normalize_gemini_effort_token(c.group(1).unwrap_or(""));
            if !norm.is_empty() {
                base.truncate(m0);
                effort = norm;
                tiered = true;
            }
        }
    }
    if let Some(canonical) = canonicalize_builtin_google_model_id(&base) {
        base = canonical;
    }
    AbstractModel {
        base_id: base,
        effort,
        is_tiered: tiered,
    }
}

/// model-catalog.mjs:432 `isBlockedUpstreamGeminiModel`.
pub fn is_blocked_upstream_gemini_model(raw_id: &str) -> bool {
    let stripped = last_path_segment(js::trim(raw_id));
    let stripped = if js::trim(raw_id).split('/').all(str::is_empty) {
        ""
    } else {
        stripped
    };
    if stripped.is_empty() {
        return false;
    }
    let mut cleaned = strip_suffix_ci(stripped, "[1m]")
        .unwrap_or(stripped)
        .to_owned();
    if let Some(start) = PAREN_EFFORT_RE.exec(&cleaned).map(|m| m.start) {
        cleaned.truncate(start);
    }
    let cleaned = js::trim(&cleaned).to_owned();
    let unprefixed = strip_antigravity_prefix(&cleaned);
    BLOCKED_RE.test(&cleaned) || BLOCKED_RE.test(unprefixed)
}

/// model-catalog.mjs:444 `resolveGeminiModelAlias` with an (enabled-model) alias map.
pub fn resolve_gemini_model_alias(raw_id: &str, alias_map: &[(String, String)]) -> String {
    let s = js::trim(raw_id);
    if s.is_empty() {
        return String::new();
    }
    let tail = if s.contains('/') {
        last_path_segment(s)
    } else {
        s
    };
    let lw = lower(tail);
    if let Some(canonical) = canonicalize_builtin_google_model_id(tail) {
        return canonical;
    }
    if REAL_NS_RE.test(tail) {
        return s.to_owned();
    }
    if let Some((_, target)) = alias_map.iter().find(|(k, _)| *k == lw) {
        return target.clone();
    }
    if lw == "nano-banana-2" {
        return "gemini-3.1-flash-image".to_owned();
    }
    if lw == "nano-banana-3" {
        return "gemini-nano-banana-3".to_owned();
    }
    s.to_owned()
}

/// model-catalog.mjs:485 `isAntigravityRoutedModel` (v170+: `anti-claude-*`, `gemini-*`, `ag-*`, rejecting legacy `ag-claude-*` / `antigravity-claude-*`).
pub fn is_antigravity_routed_model(model: &str, alias_map: &[(String, String)]) -> bool {
    let t = js::trim(model);
    let stripped = t.split('/').rfind(|p| !p.is_empty()).unwrap_or("");
    let lw = lower(&resolve_gemini_model_alias(stripped, alias_map));
    if lw.starts_with("ag-claude-") || lw.starts_with("antigravity-claude-") {
        return false;
    }
    lw.starts_with("gemini-")
        || lw.starts_with("anti-claude-")
        || lw.starts_with(ANTIGRAVITY_PREFIX)
        || lw == "nano-banana-2"
}

/// gemini-convert.mjs:777 `normalizeEffort`.
pub fn normalize_effort(raw: &str) -> &'static str {
    let v = lower(js::trim(raw));
    let v = v.strip_prefix("thinking_level_").unwrap_or(&v);
    match v {
        "" => "",
        "none" | "off" | "disabled" | "0" => "none",
        "minimal" | "min" => "minimal",
        "low" => "low",
        "medium" | "med" | "auto" | "adaptive" => "medium",
        "high" => "high",
        "xhigh" | "extra_high" | "extra-high" | "ultra" => "xhigh",
        "max" => "max",
        _ => "",
    }
}

/// gemini-convert.mjs:824 `effortFromBudget`.
pub fn effort_from_budget(budget: f64) -> &'static str {
    if !budget.is_finite() || budget == 0.0 {
        "none"
    } else if budget < 0.0 {
        "medium"
    } else if budget <= 4096.0 {
        "low"
    } else if budget <= 12288.0 {
        "medium"
    } else {
        "high"
    }
}

/// gemini-convert.mjs:793 `parseInboundModelSpec(raw, { allowLeadingModelsPrefix: true })`.
pub fn parse_inbound_model_spec(raw_model: &str) -> (String, &'static str) {
    let mut work = js::trim(raw_model).to_owned();
    if work.is_empty() {
        return (String::new(), "");
    }
    if work.contains('/') {
        let tail = work.split('/').rfind(|p| !p.is_empty());
        if let Some(t) = tail {
            work = t.to_owned();
        }
    }
    if let Some(cut) = strip_suffix_ci(&work, "[1m]") {
        work = cut.to_owned();
    }
    let mut paren = "";
    if let Some(c) = PAREN_EFFORT_RE.exec(&work) {
        let m0 = c.start;
        if m0 > 0 {
            let raw_eff = js::trim(c.group(1).unwrap_or("")).to_owned();
            paren = if DIGITS_RE.test(&raw_eff) {
                effort_from_budget(raw_eff.parse().unwrap_or(f64::NAN))
            } else {
                normalize_effort(&raw_eff)
            };
            if paren.is_empty() {
                return (String::new(), "");
            }
            work.truncate(m0);
        }
    }
    if work.len() > "-latest".len()
        && let Some(cut) = strip_suffix_ci(&work, "-latest")
    {
        work = cut.to_owned();
    }
    if let Some(canonical) = canonicalize_builtin_google_model_id(&work) {
        work = canonical;
    }
    if !MODEL_RE.test(&work) {
        return (String::new(), "");
    }
    (work, paren)
}

/// model-catalog.mjs:403 `normalizeProvider`.
pub(crate) fn normalize_provider(value: Option<&str>) -> Option<&'static str> {
    match lower(js::trim(value?)).as_str() {
        "google" | "model_provider_google" => Some("google"),
        "anthropic" | "claude" | "model_provider_anthropic" => Some("anthropic"),
        "openai" | "gpt" | "model_provider_openai" => Some("openai"),
        _ => None,
    }
}

/// model-catalog.mjs:412 `inferProviderFromSlug`.
pub(crate) fn infer_provider_from_slug(raw: &str) -> &'static str {
    static OPENAI_RE: LazyJsRegex = js_re!(r"^(gpt-|o[1-9]|chatgpt|codex-)", "");
    let l = lower(js::trim(raw));
    if l.starts_with("claude-") {
        "anthropic"
    } else if OPENAI_RE.test(&l) {
        "openai"
    } else {
        "google"
    }
}

/// model-catalog.mjs:472 `quotaGroupForModel(rawId, providerHint)`: `3p`, `gemini-argon-wtu`
/// or `gemini`.
pub fn quota_group_for_model(raw_id: &str, provider_hint: Option<&str>) -> &'static str {
    let base = lower(strip_antigravity_prefix(raw_id));
    let provider =
        normalize_provider(provider_hint).unwrap_or_else(|| infer_provider_from_slug(&base));
    if provider != "google" {
        return "3p";
    }
    if base.contains("argon") {
        "gemini-argon-wtu"
    } else {
        "gemini"
    }
}

/// gemini-convert.mjs:6153 `isGeminiCompactModel`.
pub fn is_gemini_compact_model(model: &str) -> bool {
    let t = js::trim(model);
    if t.is_empty() {
        return false;
    }
    let bare0 = match t.rfind('/') {
        Some(i) => &t[i + 1..],
        None => t,
    };
    let mut bare = lower(bare0);
    if bare.ends_with("[1m]") {
        bare.truncate(bare.len() - 4);
    }
    bare.starts_with("gemini-")
        || bare.starts_with("ag-")
        || bare.starts_with("antigravity-")
        || bare == "nano-banana-2"
        || bare.starts_with("nano-banana-")
}
