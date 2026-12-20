//! `geminiEnvModelAllowlists(envs)` (gemini/model-catalog.mjs:657) and the slice of the model
//! catalog it reads: blocked-slug filtering, `ag-` / `anti-` prefix handling, the Google Gemini /
//! Antigravity Claude base-id abstraction and `collapseAntigravityModels` reduced to what the
//! allowlist reads of each collapsed entry (`provider`, `publicId`), in JS Map insertion order.
//!
//! The quota-group / effort / raw-model bookkeeping of `collapseAntigravityModels` and
//! `classifyAntigravityModel` is not computed: the allowlist never reads it, and none of it feeds
//! back into `provider` or `publicId`.
//!
//! Regex notes: JS `/i` without `u` folds only ASCII letters, so every case-insensitive pattern
//! here is ASCII-only (`(?i-u)`); JS `\d` is ASCII (`[0-9]`).

use crate::js::{coalesce, is_nullish, path, prop, to_js_string};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use vm2_core::jscompat_local::string::{js_trim, utf16_len};

/// `ANTIGRAVITY_PREFIX` (:13).
const ANTIGRAVITY_PREFIX: &str = "ag-";
/// `ANTIGRAVITY_CLAUDE_PREFIX` (:14).
const ANTIGRAVITY_CLAUDE_PREFIX: &str = "anti-";
/// `GEMINI_MODEL_ALIASES` (:31), JS object key order.
const GEMINI_MODEL_ALIASES: &[(&str, &str)] = &[
    ("nano-banana-3", "gemini-nano-banana-3"),
    ("nano-banana-2", "gemini-3.1-flash-image"),
    ("gemini-4-helium", "gemini-helium"),
];

const GOOGLE: &str = "google";
const ANTHROPIC: &str = "anthropic";
const OPENAI: &str = "openai";

fn re(pattern: &str) -> regex::Regex {
    regex::Regex::new(pattern).unwrap_or_else(|e| panic!("gemini_models re {pattern}: {e}"))
}

/// `MODEL_SLUG_RE` (:29).
static MODEL_SLUG_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"^[a-z0-9][a-z0-9._-]{0,99}$"));
/// `BLOCKED_UPSTREAM_MODEL_RE` (:30).
static BLOCKED_UPSTREAM_MODEL_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i-u)(?:^tab_|(?:-disabled)$)"));
/// `EFFORT_SUFFIX_RE` (:35).
static EFFORT_SUFFIX_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    re(r"(?i-u)-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$")
});
/// `PAREN_EFFORT_RE` (:36).
static PAREN_EFFORT_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"\(([^()]+)\)$"));
/// `GEMINI_PAREN_TIER_RE` (:37).
static GEMINI_PAREN_TIER_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    re(r"(?i-u)\((minimal|min|low|medium|med|high|xhigh|extra-high|extra_high|max|ultra)\)$")
});
/// `/^models\//i`.
static MODELS_PREFIX_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i-u)^models/"));
/// `/\[1m\]$/i`.
static ONE_M_SUFFIX_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i-u)\[1m\]$"));
/// `/^gemini-[a-z0-9]/i` (`isGoogleGeminiBase`).
static GEMINI_BASE_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i-u)^gemini-[a-z0-9]"));
/// `/^(?:anti-)?claude-[a-z0-9]/i` (`isAntigravityClaudeBase`).
static CLAUDE_BASE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"(?i-u)^(?:anti-)?claude-[a-z0-9]"));
/// `/^claude-[a-z0-9]/i` (`abstractGeminiModelId`).
static CLAUDE_SLUG_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i-u)^claude-[a-z0-9]"));
/// `/(\d)\.(\d)/g` (`canonicalizeAntigravityClaudeSlug`).
static DOTTED_VERSION_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"([0-9])\.([0-9])"));
/// `/^(gpt-|o[1-9]|chatgpt|codex-)/` (`inferProviderFromSlug`, over the lower-cased slug).
static OPENAI_SLUG_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| re(r"^(gpt-|o[1-9]|chatgpt|codex-)"));
/// `/-thinking$/i`.
static THINKING_SUFFIX_RE: LazyLock<regex::Regex> = LazyLock::new(|| re(r"(?i-u)-thinking$"));

const THINKING_SUFFIX_LEN: usize = "-thinking".len();

/// `s.toLowerCase().startsWith(prefix)` for the ASCII prefixes used here (`ag-`, `anti-`,
/// `claude-`): no non-ASCII character lower-cases into one of their letters, so the match is an
/// ASCII case-insensitive comparison of the first bytes (which are then a char boundary).
fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// `normalizeGeminiEffortToken(raw)` (:39).
fn normalize_gemini_effort_token(raw: &str) -> &'static str {
    let lower = js_trim(raw).to_lowercase();
    let s = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    match s {
        "minimal" | "min" => "minimal",
        "low" => "low",
        "medium" | "med" => "medium",
        "high" => "high",
        "xhigh" | "extra_high" | "extra-high" | "max" | "ultra" => "xhigh",
        _ => "",
    }
}

/// `canonicalizeAntigravityClaudeSlug(rawId)` (:211).
fn canonicalize_antigravity_claude_slug(raw_id: &str) -> String {
    let s = js_trim(raw_id);
    if s.is_empty() {
        return String::new();
    }
    let prefix_len = if starts_with_ci(s, ANTIGRAVITY_CLAUDE_PREFIX) {
        ANTIGRAVITY_CLAUDE_PREFIX.len()
    } else if starts_with_ci(s, ANTIGRAVITY_PREFIX) {
        ANTIGRAVITY_PREFIX.len()
    } else {
        0
    };
    let core = &s[prefix_len..];
    if !starts_with_ci(core, "claude-") {
        return s.to_owned();
    }
    let normalized = DOTTED_VERSION_RE.replace_all(core, "${1}-${2}");
    format!("{}{normalized}", &s[..prefix_len])
}

/// `stripped = modelId.trim().replace(/^models\//i, '')` of the two base checks.
fn strip_models_prefix(model_id: &str) -> std::borrow::Cow<'_, str> {
    MODELS_PREFIX_RE.replace(js_trim(model_id), "")
}

/// `isGoogleGeminiBase(modelId)` (:226) for a string.
fn is_google_gemini_base(model_id: &str) -> bool {
    let stripped = strip_models_prefix(model_id);
    !stripped.is_empty() && GEMINI_BASE_RE.is_match(&stripped)
}

/// `isAntigravityClaudeBase(modelId)` (:233) for a string.
fn is_antigravity_claude_base(model_id: &str) -> bool {
    let stripped = strip_models_prefix(model_id);
    !stripped.is_empty() && CLAUDE_BASE_RE.is_match(&stripped)
}

/// `re.exec(work)` of a tier-suffix regex: the match index and the normalized captured tier.
fn suffix_tier(re: &regex::Regex, work: &str) -> Option<(usize, &'static str)> {
    let caps = re.captures(work)?;
    let start = caps.get(0)?.start();
    let token = caps.get(1)?.as_str();
    Some((start, normalize_gemini_effort_token(token)))
}

/// Removes a trailing effort tier the way `abstractGeminiModelId` / the Claude stripper do:
/// a `(tier)` suffix at index > 0, else (no paren match, or one at index 0) a `-tier` suffix at
/// index > 0. Returns whether a tier was stripped.
fn strip_effort_tier(work: &mut String) -> bool {
    match suffix_tier(&GEMINI_PAREN_TIER_RE, work.as_str()) {
        Some((start, norm)) if start > 0 => {
            if norm.is_empty() {
                return false;
            }
            work.truncate(start);
            true
        }
        _ => strip_dash_effort(work),
    }
}

/// The `EFFORT_SUFFIX_RE` branch: a `-tier` suffix at index > 0.
fn strip_dash_effort(work: &mut String) -> bool {
    match suffix_tier(&EFFORT_SUFFIX_RE, work.as_str()) {
        Some((start, norm)) if start > 0 && !norm.is_empty() => {
            work.truncate(start);
            true
        }
        _ => false,
    }
}

/// `stripAntigravityClaudeTierAndThinking(coreSlug).baseCore` (:240).
fn strip_antigravity_claude_tier_and_thinking(core_slug: &str) -> String {
    let mut work = canonicalize_antigravity_claude_slug(core_slug);
    let is_tiered = strip_effort_tier(&mut work);
    if THINKING_SUFFIX_RE.is_match(&work) && utf16_len(&work) > THINKING_SUFFIX_LEN {
        work.truncate(work.len() - THINKING_SUFFIX_LEN);
    }
    if !is_tiered {
        strip_dash_effort(&mut work);
    }
    work
}

/// `normalizeProvider(value)` (:419) for `typeof value === 'string'` (`None` otherwise).
fn normalize_provider(value: Option<&str>) -> Option<&'static str> {
    let lower = js_trim(value?).to_lowercase();
    match lower.as_str() {
        "google" | "model_provider_google" => Some(GOOGLE),
        "anthropic" | "claude" | "model_provider_anthropic" => Some(ANTHROPIC),
        "openai" | "gpt" | "model_provider_openai" => Some(OPENAI),
        _ => None,
    }
}

/// `inferProviderFromSlug(rawId)` (:428).
fn infer_provider_from_slug(raw_id: &str) -> &'static str {
    let lower = js_trim(raw_id).to_lowercase();
    if lower.starts_with("claude-") {
        ANTHROPIC
    } else if OPENAI_SLUG_RE.is_match(&lower) {
        OPENAI
    } else {
        GOOGLE
    }
}

/// `stripAntigravityPrefix(model)` (:437).
fn strip_antigravity_prefix(model: &str) -> &str {
    let s = js_trim(model);
    if starts_with_ci(s, ANTIGRAVITY_CLAUDE_PREFIX) {
        let rest = &s[ANTIGRAVITY_CLAUDE_PREFIX.len()..];
        return if starts_with_ci(rest, "claude-") {
            rest
        } else {
            s
        };
    }
    if starts_with_ci(s, ANTIGRAVITY_PREFIX) {
        let rest = &s[ANTIGRAVITY_PREFIX.len()..];
        return if starts_with_ci(rest, "claude-") {
            s
        } else {
            rest
        };
    }
    s
}

/// `isBlockedUpstreamGeminiModel(rawId)` (:457) for a string.
fn is_blocked_upstream_gemini_model(raw_id: &str) -> bool {
    // `rawId.trim().split('/').filter(Boolean).pop() || ''`
    let stripped = js_trim(raw_id)
        .split('/')
        .rfind(|part| !part.is_empty())
        .unwrap_or("");
    if stripped.is_empty() {
        return false;
    }
    let no_1m = ONE_M_SUFFIX_RE.replace(stripped, "");
    let no_paren = PAREN_EFFORT_RE.replace(&no_1m, "");
    let cleaned = js_trim(&no_paren);
    let unprefixed = strip_antigravity_prefix(cleaned);
    BLOCKED_UPSTREAM_MODEL_RE.is_match(cleaned) || BLOCKED_UPSTREAM_MODEL_RE.is_match(unprefixed)
}

/// `abstractGeminiModelId(rawId, providerHint).baseId` (:293).
fn abstract_gemini_base_id(raw_id: &str, provider_hint: Option<&str>) -> String {
    let raw = js_trim(raw_id);
    if raw.is_empty() {
        return String::new();
    }
    let replaced = MODELS_PREFIX_RE.replace(raw, "");
    let without_models = js_trim(&replaced);
    let has_anti_prefix = starts_with_ci(without_models, ANTIGRAVITY_CLAUDE_PREFIX);
    let has_ag_prefix = starts_with_ci(without_models, ANTIGRAVITY_PREFIX);
    let unprefixed = strip_antigravity_prefix(without_models);
    let provider =
        normalize_provider(provider_hint).unwrap_or_else(|| infer_provider_from_slug(unprefixed));
    if provider == ANTHROPIC && CLAUDE_SLUG_RE.is_match(unprefixed) {
        let base_core = strip_antigravity_claude_tier_and_thinking(unprefixed);
        return if has_anti_prefix {
            format!("{ANTIGRAVITY_CLAUDE_PREFIX}{base_core}")
        } else if has_ag_prefix {
            format!("{ANTIGRAVITY_PREFIX}{base_core}")
        } else {
            base_core
        };
    }
    if provider != GOOGLE || !is_google_gemini_base(without_models) {
        return without_models.to_owned();
    }
    let mut base_id = without_models.to_owned();
    strip_effort_tier(&mut base_id);
    base_id
}

/// `classifyAntigravityModel(rawId, providerHint)` (:509): `(public_id, provider)`.
fn classify_antigravity_model(raw_id: &str, provider_hint: Option<&str>) -> (String, &'static str) {
    let id = js_trim(raw_id);
    let base = strip_antigravity_prefix(id);
    let provider =
        normalize_provider(provider_hint).unwrap_or_else(|| infer_provider_from_slug(base));
    let public_id = if provider == GOOGLE {
        if is_google_gemini_base(id) {
            abstract_gemini_base_id(id, Some(GOOGLE))
        } else {
            id.to_owned()
        }
    } else if provider == ANTHROPIC {
        let folded = if is_antigravity_claude_base(base) {
            abstract_gemini_base_id(base, Some(ANTHROPIC))
        } else {
            canonicalize_antigravity_claude_slug(base)
        };
        if starts_with_ci(&folded, ANTIGRAVITY_CLAUDE_PREFIX) {
            folded
        } else {
            // `folded.replace(/^ag-/i, '')`
            let rest = if starts_with_ci(&folded, ANTIGRAVITY_PREFIX) {
                &folded[ANTIGRAVITY_PREFIX.len()..]
            } else {
                folded.as_str()
            };
            format!("{ANTIGRAVITY_CLAUDE_PREFIX}{rest}")
        }
    } else if starts_with_ci(id, ANTIGRAVITY_PREFIX) {
        id.to_owned()
    } else {
        format!("{ANTIGRAVITY_PREFIX}{id}")
    };
    (public_id, provider)
}

/// `indexAccountModelCatalog(account)` (:539): raw model id -> provider.
fn index_account_model_catalog(account: Option<&Value>) -> HashMap<String, &'static str> {
    let mut map = HashMap::new();
    let Some(Value::Array(entries)) = prop(account, "model_catalog") else {
        return map;
    };
    for item in entries {
        // `!item || typeof item !== 'object'` skips primitives; an array item has no `id`.
        let Value::Object(obj) = item else {
            continue;
        };
        let Some(id) = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| MODEL_SLUG_RE.is_match(id))
        else {
            continue;
        };
        let provider = normalize_provider(obj.get("provider").and_then(Value::as_str))
            .unwrap_or_else(|| infer_provider_from_slug(id));
        map.insert(id.to_owned(), provider);
    }
    map
}

/// `collapseAntigravityModels(rawModels, { catalogIndex })` (:564): one `(publicId, provider)`
/// per lower-cased public id, in first-seen order (the first raw model fixes the bucket).
fn collapse_antigravity_models(
    raw_models: &[String],
    catalog_index: &HashMap<String, &'static str>,
) -> Vec<(String, &'static str)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in raw_models {
        let raw_id = js_trim(raw);
        if raw_id.is_empty() || is_blocked_upstream_gemini_model(raw_id) {
            continue;
        }
        let hint = catalog_index.get(raw_id).copied();
        let (public_id, provider) = classify_antigravity_model(raw_id, hint);
        if seen.insert(public_id.to_lowercase()) {
            out.push((public_id, provider));
        }
    }
    out
}

#[test]
fn image_aliases_follow_only_their_own_environment_model() {
    let envs = [
        serde_json::json!({"id":"two", "models":["gemini-3.1-flash-image"]}),
        serde_json::json!({"id":"three", "models":["gemini-nano-banana-3"]}),
    ];
    let lists = gemini_env_model_allowlists(&envs);
    assert_eq!(lists[0].1, ["gemini-3.1-flash-image", "nano-banana-2"]);
    assert_eq!(lists[1].1, ["gemini-nano-banana-3", "nano-banana-3"]);
}

/// `set.add(s)` over an insertion-ordered set.
fn push_unique(seen: &mut HashSet<String>, ordered: &mut Vec<String>, s: &str) {
    if seen.insert(s.to_owned()) {
        ordered.push(s.to_owned());
    }
}

struct EnvModels {
    models: Vec<String>,
    collapsed: Vec<(String, &'static str)>,
    google_public: HashSet<String>,
}

/// `geminiEnvModelAllowlists(envs)` (gemini/model-catalog.mjs:657): env id -> allowlist, in JS Map insertion order.
pub fn gemini_env_model_allowlists(envs: &[Value]) -> Vec<(String, Vec<String>)> {
    // `perEnv` Map: a repeated id overwrites the value and keeps its first position.
    let mut per_env: Vec<(String, EnvModels)> = Vec::new();
    let mut google_union: HashSet<String> = HashSet::new();
    for env in envs {
        let e = Some(env);
        // `String(env?.id ?? env?.env_id ?? env?.name ?? '').trim()`
        let id_v = coalesce(&[prop(e, "id"), prop(e, "env_id"), prop(e, "name")]);
        let id = if is_nullish(id_v) {
            String::new()
        } else {
            js_trim(&to_js_string(id_v)).to_owned()
        };
        if id.is_empty() {
            continue;
        }
        let raw: &[Value] = match (prop(e, "models"), path(e, &["account", "models"])) {
            (Some(Value::Array(a)), _) | (_, Some(Value::Array(a))) => a,
            _ => &[],
        };
        let mut seen = HashSet::new();
        let mut models = Vec::new();
        for m in raw {
            let Some(s) = m.as_str() else {
                continue;
            };
            let t = js_trim(s);
            if t.is_empty() || is_blocked_upstream_gemini_model(t) {
                continue;
            }
            if seen.insert(t) {
                models.push(t.to_owned());
            }
        }
        if models.is_empty() {
            continue;
        }
        let catalog_index = index_account_model_catalog(prop(e, "account"));
        let collapsed = collapse_antigravity_models(&models, &catalog_index);
        let mut google_public = HashSet::new();
        for (public_id, provider) in &collapsed {
            if *provider == GOOGLE {
                let key = public_id.to_lowercase();
                google_union.insert(key.clone());
                google_public.insert(key);
            }
        }
        let value = EnvModels {
            models,
            collapsed,
            google_public,
        };
        match per_env.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = value,
            None => per_env.push((id, value)),
        }
    }
    let mut out = Vec::new();
    for (id, env) in per_env {
        if google_union.iter().all(|p| env.google_public.contains(p)) {
            continue;
        }
        // `new Set(models)`, then the public ids, then the aliases whose target is in the set.
        let mut seen: HashSet<String> = HashSet::new();
        let mut allow: Vec<String> = Vec::new();
        for m in &env.models {
            push_unique(&mut seen, &mut allow, m);
        }
        for (public_id, _) in &env.collapsed {
            push_unique(&mut seen, &mut allow, public_id);
        }
        for (alias, target) in GEMINI_MODEL_ALIASES {
            if seen.contains(*target) {
                push_unique(&mut seen, &mut allow, alias);
            }
        }
        out.push((id, allow));
    }
    out
}
