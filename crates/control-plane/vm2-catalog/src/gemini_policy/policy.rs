//! Gemini model policy (what the outbound builder reads of it).
//!
//! Ports protocol/gemini-model-policy.mjs: `seedGeminiPolicy` (:559) + `entry` (:494, the fields
//! read downstream), `findPolicyRow` (:1166), `getGeminiPolicyAliasMap` (:1639),
//! `resolveCanonicalGeminiModelId` (:1665), `resolveGeminiDefaultEffort` (:1278),
//! `resolveGeminiModelFormatProfile` (:1747, thinking part), `resolveThinkingFormatForModel`
//! (:1970), `isAntigravityThirdPartyId` (:337), `canonicalGeminiPolicyId` (:353),
//! `supportsGeminiModelThinking` (:405); model-catalog.mjs `canonicalizeAntigravityClaudeSlug`
//! (:206), `abstractGeminiModelId` for Claude (:283), `inferDefaultGoogleEfforts` (:159).
//!
//! The live policy comes from settings `gemini_model_policy` (store crate, G4 panel); without
//! one Node runs the seed, which is what [`ModelPolicy::seed`] reproduces.

use serde_json::{Value, json};

use super::js;
use super::jsre::LazyJsRegex;
use super::model_ids::{
    ANTIGRAVITY_CLAUDE_PREFIX, ANTIGRAVITY_PREFIX, abstract_google_model_id, bare_model_id,
    clamp_effort_to_supported, effort_from_thinking_budget, extract_implied_model_effort,
    is_antigravity_claude_base, is_blocked_upstream_id, is_gemini_series_id, is_google_gemini_base,
    normalize_gemini_effort_token, normalize_inbound_effort_signal, resolve_gemini_model_alias,
    sort_efforts, strip_antigravity_prefix, thinking_budget_from_effort,
};
use crate::js_re;

pub const DEFAULT_GEMINI_EFFORT: &str = "medium";
const EFFORT_VALUES: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

static NON_CHAT_RE: LazyJsRegex = js_re!(
    r"(?:^|[-_])(embedding|aqa|tts|live|audio|robotics|computer-use|imagen|veo)(?:$|[-_])",
    "i"
);
static IMAGE_RE: LazyJsRegex = js_re!(r"-image(?:$|-)", "i");
static GEMINI_1_RE: LazyJsRegex = js_re!(r"gemini-1[.-]", "");
static GEMINI_20_RE: LazyJsRegex = js_re!(r"gemini-2\.0(?![0-9])", "");
static GEMINI_25_RE: LazyJsRegex = js_re!(r"gemini-2\.5", "");
static GEN_RE: LazyJsRegex = js_re!(r"(?:^|\/)gemini-(\d+)", "i");
static THIRD_PARTY_SERIES_RE: LazyJsRegex = js_re!(
    r"^(?:(?:anti-)?claude-[a-z0-9][a-z0-9._-]{0,95}|(?:ag-)?(?:gpt-|chatgpt-|codex-|o[1-9](?:-|$))[a-z0-9._-]{0,95})$",
    "i"
);
static MODELS_PREFIX_RE: LazyJsRegex = js_re!(r"^(?:publishers\/[^/]+\/)?models\/", "i");
static VARIANT_SUFFIX_RE: LazyJsRegex = js_re!(
    r"-(?:thinking|minimal|low|medium|high|xhigh|extra-high|max|ultra|latest)$",
    "i"
);
static PREVIEW_SUFFIX_RE: LazyJsRegex = js_re!(r"-preview(?:-\d{2}-\d{2})?$", "i");
static TIER_SUFFIX_RE: LazyJsRegex = js_re!(
    r"-(minimal|low|medium|high|xhigh|extra-high|max|ultra)$",
    "i"
);
static OPENAI_SLUG_RE: LazyJsRegex = js_re!(r"^(gpt-|o[1-9]|chatgpt|codex-)", "");
static POLICY_OPENAI_RE: LazyJsRegex = js_re!(r"^(?:gpt-|chatgpt-|codex-|o[1-9](?:-|$))", "");
static CLAUDE_DOT_RE: LazyJsRegex = js_re!(r"(\d)\.(\d)", "g");
static HAIKU_RE: LazyJsRegex = js_re!(r"haiku", "i");
static OPUS_RE: LazyJsRegex = js_re!(r"opus", "i");
static CLAUDE_46_RE: LazyJsRegex = js_re!(r"^claude-(?:sonnet|opus)-(?:4-[6-9]|[5-9])", "i");
static OPUS_45_RE: LazyJsRegex = js_re!(r"^claude-opus-4-5", "i");
static FLASH_RE: LazyJsRegex = js_re!(r"flash", "i");
static HYDROGEN_NEON_RE: LazyJsRegex = js_re!(r"(?:hydrogen|neon)", "i");
static HELIUM_RE: LazyJsRegex = js_re!(r"helium", "i");
static GEMINI3_FLASH_RE: LazyJsRegex = js_re!(r"^gemini-3(?:\.[15])?-flash", "i");

/// One policy row, reduced to what the builder reads.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyRow {
    pub id: String,
    pub enabled: bool,
    pub aliases: Vec<String>,
    pub supports_thinking: bool,
    pub supports_effort: bool,
    pub thinking_mode: String,
    pub supported_efforts: Vec<String>,
    pub default_effort: String,
    /// effort -> (enabled, aliases)
    pub effort_overrides: Vec<(String, bool, Vec<String>)>,
}

/// The Gemini model policy (`settings.gemini_model_policy`, normalized).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelPolicy {
    pub allow_third_party_models: bool,
    pub rows: Vec<PolicyRow>,
}

fn provider_of_policy_id(id: &str) -> &'static str {
    let lower = js::trim(id).to_lowercase();
    let core = lower
        .strip_prefix(ANTIGRAVITY_CLAUDE_PREFIX)
        .or_else(|| lower.strip_prefix(ANTIGRAVITY_PREFIX))
        .unwrap_or(&lower);
    if core.starts_with("claude-") {
        "anthropic"
    } else if POLICY_OPENAI_RE.test(core) {
        "openai"
    } else {
        "google"
    }
}

/// gemini-model-policy.mjs:405 `supportsGeminiModelThinking`.
pub fn supports_gemini_model_thinking(model_id: &str) -> bool {
    let lower = js::trim(model_id).to_lowercase();
    if lower.is_empty() || NON_CHAT_RE.test(&lower) || IMAGE_RE.test(&lower) {
        return false;
    }
    if GEMINI_1_RE.test(&lower) {
        return false;
    }
    if GEMINI_20_RE.test(&lower) && !lower.contains("thinking") {
        return false;
    }
    true
}

fn normalize_default_effort(value: Option<&str>, fallback: &str) -> String {
    match value.map(|v| js::trim(v).to_lowercase()) {
        Some(s) if !s.is_empty() && EFFORT_VALUES.contains(&s.as_str()) => s,
        _ => fallback.to_owned(),
    }
}

/// `preferredDefaultEffort(tiers)`.
pub fn preferred_default_effort<S: AsRef<str>>(tiers: &[S]) -> &'static str {
    let e = sort_efforts(tiers);
    if e.contains(&"medium") {
        "medium"
    } else {
        e.first().copied().unwrap_or(DEFAULT_GEMINI_EFFORT)
    }
}

struct Extra<'a> {
    enabled: bool,
    aliases: &'a [&'a str],
    supports_thinking: Option<bool>,
    supports_effort: Option<bool>,
    thinking_mode: Option<&'a str>,
    supported_efforts: &'a [&'a str],
    default_effort: Option<&'a str>,
}

/// `entry(id, extra)` (the fields read downstream).
fn entry(id: &str, x: &Extra<'_>) -> PolicyRow {
    let provider = provider_of_policy_id(id);
    let core = js::trim(strip_antigravity_prefix(id)).to_lowercase();
    let (d_mode, d_thinking, d_effort, d_efforts): (&str, bool, bool, Vec<&str>) = match provider {
        "anthropic" => {
            let haiku = HAIKU_RE.test(&core);
            let is46 = !haiku && CLAUDE_46_RE.test(&core);
            let eff = !haiku && (is46 || OPUS_45_RE.test(&core));
            let efforts = if eff {
                if OPUS_RE.test(&core) {
                    vec!["low", "medium", "high", "xhigh"]
                } else {
                    vec!["low", "medium", "high"]
                }
            } else {
                Vec::new()
            };
            (
                if is46 {
                    "adaptive_or_enabled"
                } else {
                    "enabled_only"
                },
                true,
                eff,
                efforts,
            )
        }
        "openai" => ("effort_only", true, true, vec!["low", "medium", "high"]),
        _ => ("level", true, true, Vec::new()),
    };
    let mode = x.thinking_mode.unwrap_or(d_mode);
    let st = x.supports_thinking.unwrap_or(d_thinking);
    let se = x.supports_effort.unwrap_or(d_effort);
    let efforts: Vec<&str> = if x.supported_efforts.is_empty() && x.thinking_mode.is_none() {
        if provider == "google" {
            Vec::new()
        } else {
            d_efforts
        }
    } else {
        x.supported_efforts.to_vec()
    };
    let supports_thinking = st && mode != "none" && supports_gemini_model_thinking(id);
    let supports_effort = supports_thinking && se;
    let supported_efforts: Vec<String> = if supports_thinking && supports_effort {
        sort_efforts(&efforts)
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    let default_effort = if !supports_thinking || !supports_effort {
        "off".to_owned()
    } else {
        normalize_default_effort(
            x.default_effort,
            preferred_default_effort(&supported_efforts),
        )
    };
    PolicyRow {
        id: id.to_owned(),
        enabled: x.enabled,
        aliases: x.aliases.iter().map(|s| (*s).to_owned()).collect(),
        supports_thinking,
        supports_effort,
        thinking_mode: if supports_thinking {
            if mode.is_empty() { "level" } else { mode }.to_owned()
        } else {
            "none".to_owned()
        },
        supported_efforts,
        default_effort,
        effort_overrides: Vec::new(),
    }
}

impl ModelPolicy {
    /// `seedGeminiPolicy()`.
    pub fn seed() -> Self {
        let lmh: &[&str] = &["low", "medium", "high"];
        let lmhx: &[&str] = &["low", "medium", "high", "xhigh"];
        let mlmh: &[&str] = &["minimal", "low", "medium", "high"];
        let mlmhx: &[&str] = &["minimal", "low", "medium", "high", "xhigh"];
        let base = |efforts: &'static [&'static str]| Extra {
            enabled: true,
            aliases: &[],
            supports_thinking: None,
            supports_effort: None,
            thinking_mode: None,
            supported_efforts: efforts,
            default_effort: None,
        };
        let mut rows = vec![
            entry("gemini-4-neon", &base(lmhx)),
            entry(
                "gemini-helium",
                &Extra {
                    enabled: true,
                    aliases: &["gemini-4-helium"],
                    supports_thinking: None,
                    supports_effort: None,
                    thinking_mode: None,
                    supported_efforts: mlmhx,
                    default_effort: None,
                },
            ),
            entry("gemini-4-hydrogen", &base(lmhx)),
            entry("gemini-4-carbon", &base(lmh)),
            entry("gemini-pro-orchestrator", &base(lmh)),
            entry("gemini-pro-orchestrator-neon", &base(lmhx)),
            entry(
                "gemini-3-flash",
                &Extra {
                    enabled: true,
                    aliases: &["gemini-3-flash-preview"],
                    supports_thinking: None,
                    supports_effort: None,
                    thinking_mode: None,
                    supported_efforts: mlmh,
                    default_effort: None,
                },
            ),
            entry(
                "gemini-3.1-flash-lite",
                &Extra {
                    enabled: true,
                    aliases: &["gemini-3.1-flash-lite-preview"],
                    supports_thinking: None,
                    supports_effort: None,
                    thinking_mode: None,
                    supported_efforts: mlmh,
                    default_effort: None,
                },
            ),
            entry("gemini-3.5-flash-lite", &base(mlmh)),
            entry(
                "gemini-3.1-flash-image",
                &Extra {
                    enabled: true,
                    aliases: &["nano-banana-2"],
                    supports_thinking: Some(false),
                    supports_effort: Some(false),
                    thinking_mode: Some("none"),
                    supported_efforts: &[],
                    default_effort: Some("off"),
                },
            ),
            entry(
                "gemini-nano-banana-3",
                &Extra {
                    enabled: true,
                    aliases: &["nano-banana-3"],
                    supports_thinking: Some(false),
                    supports_effort: Some(false),
                    thinking_mode: Some("none"),
                    supported_efforts: &[],
                    default_effort: Some("off"),
                },
            ),
            entry("anti-claude-opus-5-5", &base(lmh)),
            entry("anti-claude-sonnet-5-5", &base(lmh)),
        ];
        for (id, efforts) in [
            ("gemini-2.5-pro", lmh),
            ("gemini-2.5-flash", mlmh),
            ("gemini-2.5-flash-lite", mlmh),
        ] {
            rows.push(entry(
                id,
                &Extra {
                    enabled: false,
                    aliases: &[],
                    supports_thinking: None,
                    supports_effort: None,
                    thinking_mode: Some("budget"),
                    supported_efforts: efforts,
                    default_effort: None,
                },
            ));
        }
        Self {
            allow_third_party_models: true,
            rows,
        }
    }

    /// A stored (already normalized) policy document: `{ allow_third_party_models, models: {id: row} }`.
    pub fn from_json(doc: &Value) -> Self {
        let models = js::plain(doc.get("models"));
        let mut rows = Vec::new();
        for (id, row) in models.into_iter().flat_map(|m| js::ordered_entries(m)) {
            let caps = js::prop(Some(row), "capabilities");
            let strs = |v: Option<&Value>| -> Vec<String> {
                match v {
                    Some(Value::Array(a)) => a
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    _ => Vec::new(),
                }
            };
            let overrides = js::plain(js::prop(Some(row), "effort_overrides"))
                .map(|o| {
                    js::ordered_entries(o)
                        .into_iter()
                        .map(|(k, v)| {
                            (
                                k.clone(),
                                js::is_true(js::prop(Some(v), "enabled")),
                                strs(js::prop(Some(v), "aliases")),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            rows.push(PolicyRow {
                id: js::str_of(js::prop(Some(row), "id"))
                    .unwrap_or(id)
                    .to_owned(),
                enabled: js::is_true(js::prop(Some(row), "enabled")),
                aliases: strs(js::prop(Some(row), "aliases")),
                supports_thinking: js::prop(caps, "supports_thinking") != Some(&Value::Bool(false)),
                supports_effort: js::prop(caps, "supports_effort") != Some(&Value::Bool(false)),
                thinking_mode: js::str_of(js::prop(caps, "thinking_mode"))
                    .unwrap_or("")
                    .to_owned(),
                supported_efforts: strs(js::prop(caps, "supported_efforts")),
                default_effort: js::str_of(js::prop(
                    js::prop(Some(row), "params"),
                    "default_effort",
                ))
                .unwrap_or("")
                .to_owned(),
                effort_overrides: overrides,
            });
        }
        Self {
            allow_third_party_models: doc.get("allow_third_party_models")
                != Some(&Value::Bool(false)),
            rows,
        }
    }

    fn row_exact(&self, id: &str) -> Option<&PolicyRow> {
        self.rows.iter().find(|r| r.id == id)
    }

    fn row_ci(&self, lower: &str) -> Option<&PolicyRow> {
        self.rows.iter().find(|r| r.id.to_lowercase() == lower)
    }

    /// `findPolicyRow(modelId, policy)`.
    pub fn find_row(&self, model_id: &str) -> Option<&PolicyRow> {
        let bare = bare_model_id(model_id);
        if bare.is_empty() || is_blocked_upstream_id(&bare) {
            return None;
        }
        let lower = bare.to_lowercase();
        if let Some(r) = self.row_exact(&bare).or_else(|| self.row_ci(&lower)) {
            return Some(r);
        }
        if is_google_gemini_base(&bare) {
            let abs = abstract_google_model_id(&bare).base_id;
            if !abs.is_empty() && abs.to_lowercase() != lower {
                if let Some(r) = self
                    .row_exact(&abs)
                    .or_else(|| self.row_ci(&abs.to_lowercase()))
                {
                    return Some(r);
                }
            }
        } else if is_antigravity_third_party_id(&bare) {
            let canonical = canonical_gemini_policy_id(&bare);
            if !canonical.is_empty() {
                if let Some(r) = self
                    .row_exact(&canonical)
                    .or_else(|| self.row_ci(&canonical.to_lowercase()))
                {
                    return Some(r);
                }
            }
        }
        if let Some(r) = self.rows.iter().find(|r| {
            r.aliases
                .iter()
                .any(|a| js::trim(a).to_lowercase() == lower)
        }) {
            return Some(r);
        }
        if !is_gemini_series_id(&bare) {
            return None;
        }
        let stripped = strip_variant_suffixes(&lower);
        if !stripped.is_empty() && stripped != lower {
            return self.row_ci(&stripped);
        }
        None
    }

    /// `getGeminiPolicyAliasMap(policy)` -> (alias, target model id with optional `-effort`).
    pub fn alias_map(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut add = |alias: &str, target: String| {
            let k = js::trim(alias).to_lowercase();
            if !k.is_empty() && !out.iter().any(|(x, _)| *x == k) {
                out.push((k, target));
            }
        };
        for r in self.rows.iter().filter(|r| r.enabled) {
            for a in &r.aliases {
                add(a, r.id.clone());
            }
            for (effort, enabled, aliases) in &r.effort_overrides {
                if !enabled {
                    continue;
                }
                for a in aliases {
                    add(a, format!("{}-{effort}", r.id));
                }
            }
        }
        out
    }

    /// `resolveGeminiDefaultEffort(modelId, { availableTiers })`.
    pub fn default_effort(&self, model_id: &str, available: Option<&[String]>) -> Option<String> {
        let bare = bare_model_id(model_id);
        if bare.is_empty() || is_blocked_upstream_id(&bare) {
            return None;
        }
        let row = self.find_row(&bare);
        if row.is_none() && !is_gemini_series_id(&bare) {
            return None;
        }
        if row.is_some_and(|r| {
            !r.supports_thinking || !r.supports_effort || r.thinking_mode == "none"
        }) || !supports_gemini_model_thinking(&bare)
        {
            return Some("off".into());
        }
        let configured = match row {
            Some(r) if !r.default_effort.is_empty() => {
                normalize_default_effort(Some(&r.default_effort), DEFAULT_GEMINI_EFFORT)
            }
            Some(r) => preferred_default_effort(&r.supported_efforts).to_owned(),
            None => DEFAULT_GEMINI_EFFORT.to_owned(),
        };
        if configured == "off" {
            return Some("off".into());
        }
        let source: Vec<String> = match available {
            Some(a) => a.to_vec(),
            None => row.map(|r| r.supported_efforts.clone()).unwrap_or_default(),
        };
        let tiers: Vec<&str> = sort_efforts(&source)
            .into_iter()
            .filter(|t| {
                !row.is_some_and(|r| r.effort_overrides.iter().any(|(e, en, _)| e == t && !*en))
            })
            .collect();
        if !tiers.is_empty() {
            let norm = if configured == "max" {
                "xhigh"
            } else {
                &configured
            };
            if tiers.contains(&norm) {
                return Some(norm.to_owned());
            }
            return Some(preferred_default_effort(&tiers).to_owned());
        }
        Some(if configured.is_empty() {
            DEFAULT_GEMINI_EFFORT.to_owned()
        } else {
            configured
        })
    }
}

fn strip_variant_suffixes(id: &str) -> String {
    let mut cur = js::trim(id).to_owned();
    for _ in 0..3 {
        let a = VARIANT_SUFFIX_RE.replace_first(&cur, "").into_owned();
        let next = PREVIEW_SUFFIX_RE.replace_first(&a, "").into_owned();
        if next == cur {
            break;
        }
        cur = next;
    }
    cur
}

/// gemini-model-policy.mjs:337 `isAntigravityThirdPartyId`.
pub fn is_antigravity_third_party_id(id: &str) -> bool {
    let raw = js::trim(id);
    if raw.contains('/') && !MODELS_PREFIX_RE.test(raw) {
        return false;
    }
    let bare = bare_model_id(raw);
    if bare.is_empty()
        || is_blocked_upstream_id(&bare)
        || bare.ends_with('-')
        || bare.ends_with('.')
    {
        return false;
    }
    THIRD_PARTY_SERIES_RE.test(&bare)
}

/// model-catalog.mjs:206 `canonicalizeAntigravityClaudeSlug`.
pub fn canonicalize_antigravity_claude_slug(raw_id: &str) -> String {
    let s = js::trim(raw_id);
    if s.is_empty() {
        return String::new();
    }
    let sb = s.as_bytes();
    let prefix_len = if sb
        .get(..ANTIGRAVITY_CLAUDE_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(ANTIGRAVITY_CLAUDE_PREFIX.as_bytes()))
    {
        ANTIGRAVITY_CLAUDE_PREFIX.len()
    } else if sb
        .get(..ANTIGRAVITY_PREFIX.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(ANTIGRAVITY_PREFIX.as_bytes()))
    {
        ANTIGRAVITY_PREFIX.len()
    } else {
        0
    };
    let core = &s[prefix_len..];
    if !core
        .as_bytes()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"claude-"))
    {
        return s.to_owned();
    }
    let norm = CLAUDE_DOT_RE.replace_all(core, "$1-$2");
    if prefix_len > 0 {
        format!("{}{norm}", &s[..prefix_len])
    } else {
        norm.into_owned()
    }
}

/// `abstractGeminiModelId(core, 'anthropic')` base id (Claude tier/thinking folding).
pub fn abstract_claude_base(core_slug: &str) -> (String, &'static str, bool) {
    static PAREN: LazyJsRegex = js_re!(
        r"\((minimal|min|low|medium|med|high|xhigh|extra-high|extra_high|max|ultra)\)$",
        "i"
    );
    static DASH: LazyJsRegex = js_re!(
        r"-(minimal|low|medium|high|xhigh|extra-high|extra_high|max|ultra)$",
        "i"
    );
    let mut work = canonicalize_antigravity_claude_slug(core_slug);
    let mut effort = "";
    let mut tiered = false;
    let cut = |work: &mut String, re: &JsRegexRef, effort: &mut &'static str, tiered: &mut bool| {
        if let Some(m) = re.exec(work)
            && m.start > 0
        {
            let n = normalize_gemini_effort_token(m.group(1).unwrap_or(""));
            if !n.is_empty() {
                let s = m.start;
                work.truncate(s);
                *effort = n;
                *tiered = true;
            }
        }
    };
    if PAREN.test(&work) {
        cut(&mut work, &PAREN, &mut effort, &mut tiered);
    } else {
        cut(&mut work, &DASH, &mut effort, &mut tiered);
    }
    if work.len() > 9 && work.to_lowercase().ends_with("-thinking") {
        work.truncate(work.len() - 9);
    }
    if !tiered {
        cut(&mut work, &DASH, &mut effort, &mut tiered);
    }
    (work, effort, tiered)
}

type JsRegexRef = super::jsre::JsRegex;

/// gemini-model-policy.mjs:353 `canonicalGeminiPolicyId`.
pub fn canonical_gemini_policy_id(raw_id: &str) -> String {
    let bare = bare_model_id(raw_id);
    if bare.is_empty() || is_blocked_upstream_id(&bare) {
        return String::new();
    }
    if is_google_gemini_base(&bare) {
        return abstract_google_model_id(&bare).base_id;
    }
    let lower = bare.to_lowercase();
    if lower == "gemini-3.1-flash-image" || lower == "nano-banana-2" {
        return "gemini-3.1-flash-image".into();
    }
    if lower == "nano-banana-3" || lower == "gemini-nano-banana-3" {
        return "gemini-nano-banana-3".into();
    }
    if is_gemini_series_id(&bare) {
        return bare;
    }
    if is_antigravity_third_party_id(&bare) {
        let stripped = strip_antigravity_prefix(&bare);
        if is_antigravity_claude_base(stripped) {
            return format!(
                "{ANTIGRAVITY_CLAUDE_PREFIX}{}",
                abstract_claude_base(stripped).0
            );
        }
        return if lower.starts_with(ANTIGRAVITY_PREFIX) {
            bare.clone()
        } else {
            format!("{ANTIGRAVITY_PREFIX}{bare}")
        };
    }
    String::new()
}

/// `resolveCanonicalGeminiModelId(raw)` (the fields read: canonicalId, baseId, provider,
/// impliedEffort).
pub struct CanonicalModel {
    pub canonical_id: String,
    pub base_id: String,
    pub provider: &'static str,
    pub implied_effort: Option<&'static str>,
}

pub fn resolve_canonical_model_id(policy: &ModelPolicy, raw_model_id: &str) -> CanonicalModel {
    let raw = js::trim(raw_model_id);
    if raw.is_empty() {
        return CanonicalModel {
            canonical_id: String::new(),
            base_id: String::new(),
            provider: "google",
            implied_effort: None,
        };
    }
    let alias_map = policy.alias_map();
    let implied = extract_implied_model_effort(raw);
    let bare = bare_model_id(raw);
    let aliased = resolve_gemini_model_alias(&bare, &alias_map);
    let lower_aliased = aliased.to_lowercase();
    if is_google_gemini_base(&aliased)
        || (!lower_aliased.starts_with("ag-")
            && !lower_aliased.starts_with("anti-")
            && (is_gemini_series_id(&aliased)
                || lower_aliased == "gemini-3.1-flash-image"
                || lower_aliased == "nano-banana-2"))
    {
        let abs = is_google_gemini_base(&aliased).then(|| abstract_google_model_id(&aliased));
        let candidate = abs
            .as_ref()
            .map_or_else(|| aliased.clone(), |a| a.base_id.clone());
        let base = policy
            .find_row(&candidate)
            .map_or(candidate, |r| r.id.clone());
        let abs_effort = abs.as_ref().map(|a| a.effort).filter(|e| !e.is_empty());
        return CanonicalModel {
            canonical_id: base.clone(),
            base_id: base,
            provider: "google",
            implied_effort: implied.or(abs_effort),
        };
    }
    let canonical3p = canonicalize_antigravity_claude_slug(&aliased);
    let unprefixed = strip_antigravity_prefix(&canonical3p).to_owned();
    let lu = unprefixed.to_lowercase();
    let provider = if lu.starts_with("claude-") {
        "anthropic"
    } else if OPENAI_SLUG_RE.test(&lu) {
        "openai"
    } else {
        "google"
    };
    if provider == "anthropic" && is_antigravity_claude_base(&unprefixed) {
        let (base, eff, _) = abstract_claude_base(&unprefixed);
        return CanonicalModel {
            canonical_id: format!("{ANTIGRAVITY_CLAUDE_PREFIX}{base}"),
            base_id: base,
            provider,
            implied_effort: implied.or((!eff.is_empty()).then_some(eff)),
        };
    }
    let public = if provider == "google" || canonical3p.to_lowercase().starts_with("ag-") {
        canonical3p.clone()
    } else {
        format!("ag-{canonical3p}")
    };
    let _ = TIER_SUFFIX_RE.test(&unprefixed);
    CanonicalModel {
        canonical_id: public,
        base_id: unprefixed,
        provider,
        implied_effort: implied,
    }
}

/// `inferDefaultGoogleEfforts(baseId, mode)`.
pub fn infer_default_google_efforts(base_id: &str, mode: &str) -> Vec<String> {
    let lower = base_id.to_lowercase();
    let v: &[&str] = match mode {
        "none" => &[],
        "budget" if FLASH_RE.test(&lower) => &["minimal", "low", "medium", "high"],
        "budget" => &["low", "medium", "high"],
        _ if HELIUM_RE.test(&lower) || HYDROGEN_NEON_RE.test(&lower) => {
            &["low", "medium", "high", "xhigh"]
        }
        _ if GEMINI3_FLASH_RE.test(&lower) => &["minimal", "low", "medium", "high"],
        _ => &["low", "medium", "high"],
    };
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// The thinking half of `resolveGeminiModelFormatProfile(model, { target })`.
#[derive(Clone, Debug, PartialEq)]
pub struct ThinkingProfile {
    pub supported: bool,
    pub mode: String,
    pub supports_budget: bool,
    pub supports_adaptive: bool,
    pub supports_enabled: bool,
    pub supports_effort: bool,
    pub supported_efforts: Vec<String>,
    pub allowed_levels: Vec<String>,
    pub default_effort: String,
    /// (min, max)
    pub budget_range: Option<(f64, f64)>,
}

/// `resolveGeminiModelFormatProfile(modelId, { target, availableTiers }).thinking`.
pub fn thinking_profile(
    policy: &ModelPolicy,
    model_id: &str,
    available: Option<&[String]>,
) -> ThinkingProfile {
    let resolved = resolve_canonical_model_id(policy, model_id);
    let base = if resolved.base_id.is_empty() {
        js::trim(model_id).to_owned()
    } else {
        resolved.base_id.clone()
    };
    let lower = base.to_lowercase();
    match resolved.provider {
        "google" => {
            let seed = ModelPolicy::seed();
            let row = policy
                .find_row(&base)
                .or_else(|| seed.row_exact(&base))
                .or_else(|| seed.row_exact(&lower))
                .cloned();
            let generation: u32 = GEN_RE
                .exec(&lower)
                .and_then(|m| m.group(1).and_then(|d| d.parse().ok()))
                .unwrap_or(0);
            let supports = match &row {
                Some(r) => {
                    r.supports_thinking
                        && r.thinking_mode != "none"
                        && supports_gemini_model_thinking(&base)
                }
                None => {
                    supports_gemini_model_thinking(&base)
                        && (generation >= 3
                            || HELIUM_RE.test(&lower)
                            || GEMINI_25_RE.test(&lower)
                            || lower.contains("thinking"))
                }
            };
            let mode = if !supports {
                "none"
            } else if row.as_ref().is_some_and(|r| r.thinking_mode == "budget")
                || (generation > 0 && generation < 3)
            {
                "budget"
            } else {
                "level"
            };
            let caller: Vec<&str> = available.map(sort_efforts).unwrap_or_default();
            let pol: Vec<&str> = row
                .as_ref()
                .map(|r| sort_efforts(&r.supported_efforts))
                .unwrap_or_default();
            let supported: Vec<String> = if !supports {
                Vec::new()
            } else if !caller.is_empty() {
                caller.iter().map(|s| (*s).to_owned()).collect()
            } else if !pol.is_empty() {
                pol.iter().map(|s| (*s).to_owned()).collect()
            } else {
                infer_default_google_efforts(&base, mode)
            };
            let allowed = if mode == "level" {
                if supported.is_empty() {
                    infer_default_google_efforts(&base, "level")
                } else {
                    supported.clone()
                }
            } else {
                Vec::new()
            };
            let default_effort = if supports {
                policy
                    .default_effort(&base, Some(&supported))
                    .unwrap_or_else(|| DEFAULT_GEMINI_EFFORT.to_owned())
            } else {
                "off".to_owned()
            };
            ThinkingProfile {
                supported: supports,
                mode: mode.to_owned(),
                supports_budget: mode == "budget",
                supports_adaptive: supports,
                supports_enabled: supports,
                supports_effort: supports && !supported.is_empty(),
                supported_efforts: supported,
                allowed_levels: allowed,
                default_effort,
                budget_range: if !supports {
                    None
                } else if mode == "budget" {
                    Some((0.0, 24576.0))
                } else {
                    Some((0.0, 128000.0))
                },
            }
        }
        "anthropic" => {
            let haiku = HAIKU_RE.test(&lower);
            let is46 = !haiku && CLAUDE_46_RE.test(&lower);
            let opus = OPUS_RE.test(&lower);
            let supports_effort = is46 || OPUS_45_RE.test(&lower);
            let caller = available.filter(|a| !a.is_empty()).map(|a| {
                sort_efforts(a)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
            let supported: Vec<String> = if !supports_effort {
                Vec::new()
            } else if let Some(c) = caller {
                c
            } else if is46 {
                if opus {
                    vec!["low", "medium", "high", "xhigh", "max"]
                } else {
                    vec!["low", "medium", "high", "max"]
                }
                .into_iter()
                .map(str::to_owned)
                .collect()
            } else {
                vec!["low".into(), "medium".into(), "high".into()]
            };
            let canonical = if resolved.canonical_id.is_empty() {
                base.clone()
            } else {
                resolved.canonical_id.clone()
            };
            let row_default = if supports_effort && policy.find_row(&canonical).is_some() {
                policy
                    .default_effort(&canonical, Some(&supported))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            ThinkingProfile {
                supported: true,
                mode: if is46 {
                    "adaptive_or_enabled"
                } else {
                    "enabled_only"
                }
                .into(),
                supports_budget: true,
                supports_adaptive: is46,
                supports_enabled: true,
                supports_effort,
                supported_efforts: supported,
                allowed_levels: Vec::new(),
                default_effort: match resolved.implied_effort {
                    Some(e) if e != "none" => e.to_owned(),
                    _ => row_default,
                },
                budget_range: Some((1024.0, if is46 { 128000.0 } else { 64000.0 })),
            }
        }
        _ => {
            let supported: Vec<String> = available
                .filter(|a| !a.is_empty())
                .map(|a| sort_efforts(a).into_iter().map(str::to_owned).collect())
                .unwrap_or_else(|| vec!["low".into(), "medium".into(), "high".into()]);
            ThinkingProfile {
                supported: true,
                mode: "effort_only".into(),
                supports_budget: false,
                supports_adaptive: false,
                supports_enabled: false,
                supports_effort: true,
                supported_efforts: supported,
                allowed_levels: Vec::new(),
                default_effort: match resolved.implied_effort {
                    Some(e) if e != "none" => e.to_owned(),
                    _ => String::new(),
                },
                budget_range: None,
            }
        }
    }
}

/// `resolveThinkingFormatForModel(...)` input.
#[derive(Clone, Debug, Default)]
pub struct ThinkingInput {
    pub thinking_type: String,
    pub enabled: bool,
    pub disabled: bool,
    pub effort: String,
    pub budget_tokens: Option<f64>,
    pub implied_effort: Option<String>,
    pub requested_model: String,
    pub include_thoughts: bool,
    pub hide_thinking: bool,
}

/// The parts of the result `buildThinkingConfig` reads.
#[derive(Clone, Debug, PartialEq)]
pub struct ThinkingFormat {
    pub supported: bool,
    pub mode: String,
    pub disabled: bool,
    pub thinking_config: Option<Value>,
    pub reasoning_effort: Option<String>,
}

/// `resolveThinkingFormatForModel(modelId, input, { target: 'antigravity', defaultEffort })`;
/// `default_effort = None` is JS `undefined` (use the profile default), `Some("")` is `null`.
pub fn resolve_thinking_format(
    policy: &ModelPolicy,
    model_id: &str,
    input: &ThinkingInput,
    default_effort: Option<&str>,
) -> ThinkingFormat {
    let th = thinking_profile(policy, model_id, None);
    let raw_type = js::trim(&input.thinking_type).to_lowercase();
    let raw_effort = normalize_inbound_effort_signal(&input.effort);
    let implied_src = match &input.implied_effort {
        Some(e) => e.clone(),
        None => extract_implied_model_effort(if input.requested_model.is_empty() {
            model_id
        } else {
            &input.requested_model
        })
        .unwrap_or("")
        .to_owned(),
    };
    let raw_implied = normalize_inbound_effort_signal(&implied_src);
    let raw_budget = input.budget_tokens.filter(|b| b.is_finite());
    let has_explicit = input.disabled
        || !raw_type.is_empty()
        || !raw_effort.is_empty()
        || raw_budget.is_some()
        || input.enabled;
    let explicit_disabled = input.disabled
        || matches!(raw_type.as_str(), "disabled" | "off" | "none")
        || raw_effort == "none"
        || raw_budget == Some(0.0)
        || (!has_explicit && raw_implied == "none");
    if !th.supported {
        return ThinkingFormat {
            supported: false,
            mode: "none".into(),
            disabled: true,
            thinking_config: None,
            reasoning_effort: None,
        };
    }
    let include = input.include_thoughts && !input.hide_thinking;
    if explicit_disabled {
        let tc = if th.mode == "level" {
            Some(json!({"thinkingLevel": "low", "includeThoughts": false}))
        } else if th.supports_budget {
            Some(json!({"thinkingBudget": 0}))
        } else {
            None
        };
        return ThinkingFormat {
            supported: true,
            mode: th.mode,
            disabled: true,
            thinking_config: tc,
            reasoning_effort: None,
        };
    }
    let default_raw = default_effort.map_or_else(|| th.default_effort.clone(), str::to_owned);
    let norm_default = if default_raw == "off" || default_raw.is_empty() {
        String::new()
    } else if default_raw == "auto" {
        DEFAULT_GEMINI_EFFORT.to_owned()
    } else {
        let n = normalize_inbound_effort_signal(&default_raw);
        if n.is_empty() {
            DEFAULT_GEMINI_EFFORT
        } else {
            n
        }
        .to_owned()
    };
    let desired = if !raw_effort.is_empty() && raw_effort != "auto" {
        raw_effort.to_owned()
    } else if let Some(b) = raw_budget.filter(|b| *b > 0.0) {
        effort_from_thinking_budget(b).to_owned()
    } else if !raw_implied.is_empty() && raw_implied != "none" && raw_implied != "auto" {
        raw_implied.to_owned()
    } else if has_explicit {
        if norm_default.is_empty() {
            DEFAULT_GEMINI_EFFORT.to_owned()
        } else {
            norm_default.clone()
        }
    } else {
        norm_default.clone()
    };
    if !has_explicit && (desired.is_empty() || desired == "none") {
        return ThinkingFormat {
            supported: true,
            mode: th.mode,
            disabled: false,
            thinking_config: None,
            reasoning_effort: None,
        };
    }
    let clamped = if th.supported_efforts.is_empty() {
        let n = normalize_gemini_effort_token(&desired);
        if n.is_empty() {
            DEFAULT_GEMINI_EFFORT
        } else {
            n
        }
        .to_owned()
    } else {
        clamp_effort_to_supported(
            if desired.is_empty() {
                DEFAULT_GEMINI_EFFORT
            } else {
                &desired
            },
            &th.supported_efforts,
        )
    };
    let mut tc = None;
    if th.mode == "level" {
        let level = if th.allowed_levels.is_empty() {
            clamped.clone()
        } else {
            clamp_effort_to_supported(
                if desired.is_empty() {
                    &clamped
                } else {
                    &desired
                },
                &th.allowed_levels,
            )
        };
        tc = Some(json!({
            "includeThoughts": include,
            "thinkingLevel": if level.is_empty() { "low".to_owned() } else { level },
        }));
    } else if th.supports_budget {
        let (min_b, max_b) = th.budget_range.unwrap_or((0.0, 24576.0));
        let budget = match raw_budget.filter(|b| *b > 0.0) {
            Some(b) => (if min_b > 0.0 { min_b } else { 1.0 }).max(max_b.min(js::math_round(b))),
            None => thinking_budget_from_effort(
                if desired.is_empty() {
                    &clamped
                } else {
                    &desired
                },
                min_b,
                max_b,
            ),
        };
        tc = Some(
            json!({"includeThoughts": include, "thinkingBudget": super::js::num_value(budget)}),
        );
    }
    let reasoning = {
        let r = clamp_effort_to_supported(
            if desired.is_empty() {
                &clamped
            } else {
                &desired
            },
            &["minimal", "low", "medium", "high", "xhigh"],
        );
        if r.is_empty() { "low".to_owned() } else { r }
    };
    ThinkingFormat {
        supported: true,
        mode: th.mode,
        disabled: false,
        thinking_config: tc,
        reasoning_effort: Some(reasoning),
    }
}
