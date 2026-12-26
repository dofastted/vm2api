//! The catalog step of a Gemini dispatch: the host `list` (2 s cache, scheduler.mjs
//! `fetchHostList` :4083), the dispatchable accounts (`catalog()` :4909: authorized, valid ids,
//! owner scope, allowed envs, slot prefs, proxy, CRAGGemini license admission
//! `checkEnvironmentLicense` :4421 / subscription.mjs `checkAdmission` :1926), and per account the
//! upstream model (`stream()` :5228-5360: `resolveUpstreamModel` + `collapseAntigravityModels` +
//! the model policy, capability filter). Model resolution ports gemini/model-catalog.mjs
//! (`classifyAntigravityModel` :480, `indexAccountModelCatalog` :508, `collapseAntigravityModels`
//! :533, `resolveUpstreamModel` :764) and gemini-model-policy.mjs (`isGeminiModelEnabled` :1232).

use super::js;
use super::jsre::LazyJsRegex;
use super::model_ids::{
    ANTIGRAVITY_CLAUDE_PREFIX, ANTIGRAVITY_PREFIX, abstract_google_model_id, bare_model_id,
    clamp_effort_to_available, extract_implied_model_effort, infer_provider_from_slug,
    is_antigravity_claude_base, is_blocked_upstream_gemini_model, is_blocked_upstream_id,
    is_disabled_effort_token, is_gemini_series_id, is_google_gemini_base,
    normalize_gemini_effort_token, normalize_provider, quota_group_for_model,
    resolve_gemini_model_alias, sort_efforts, strip_antigravity_prefix,
};
use super::policy::{
    ModelPolicy, abstract_claude_base, canonicalize_antigravity_claude_slug,
    infer_default_google_efforts, resolve_canonical_model_id,
};
use crate::js_re;
use serde_json::{Value, json};

// ----------------------------------------------------------------------------- dispatch types

/// `resolveUpstreamModel(...)` result (model-catalog.mjs:764).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Resolved {
    pub public_id: String,
    pub upstream_model: String,
    pub provider: String,
    pub owned_by: String,
    pub quota_group: String,
    pub resolved_effort: String,
    pub supported_efforts: Vec<String>,
    pub upstream_is_tiered: bool,
}

impl Resolved {
    /// A Google model resolved to itself (tests and pinned single-model pools).
    pub fn plain(model: &str) -> Self {
        Self {
            public_id: model.to_owned(),
            upstream_model: model.to_owned(),
            provider: "google".into(),
            owned_by: "google".into(),
            quota_group: quota_group_for_model(model, None).to_owned(),
            ..Self::default()
        }
    }

    pub fn to_view(&self) -> Value {
        json!({
            "publicId": self.public_id, "upstreamModel": self.upstream_model,
            "provider": self.provider, "owned_by": self.owned_by, "quotaGroup": self.quota_group,
            "resolvedEffort": self.resolved_effort, "supportedEfforts": self.supported_efforts,
            "upstreamIsTiered": self.upstream_is_tiered,
        })
    }
}

// --------------------------------------------------------------------------- model catalog

/// `classifyAntigravityModel(rawId, providerHint, quotaGroupHint)`.
#[derive(Clone, Debug, PartialEq)]
pub struct Classified {
    pub id: String,
    pub public_id: String,
    pub provider: &'static str,
    pub quota_group: String,
}

const QUOTA_GROUPS: &[&str] = &["gemini", "gemini-argon-wtu", "3p"];

pub fn classify_antigravity_model(
    raw_id: &str,
    provider_hint: Option<&str>,
    quota_group_hint: Option<&str>,
) -> Classified {
    let id = js::trim(raw_id).to_owned();
    let base = strip_antigravity_prefix(&id).to_owned();
    let provider =
        normalize_provider(provider_hint).unwrap_or_else(|| infer_provider_from_slug(&base));
    let quota_group = match quota_group_hint {
        Some(q) if QUOTA_GROUPS.contains(&q) => q.to_owned(),
        _ => quota_group_for_model(&base, Some(provider)).to_owned(),
    };
    let with_ag = |s: &str| {
        if s.to_lowercase().starts_with(ANTIGRAVITY_PREFIX) {
            s.to_owned()
        } else {
            format!("{ANTIGRAVITY_PREFIX}{s}")
        }
    };
    let public_id = match provider {
        "google" => {
            if is_google_gemini_base(&id) {
                abstract_google_model_id(&id).base_id
            } else {
                id.clone()
            }
        }
        "anthropic" => {
            let folded = if is_antigravity_claude_base(&base) {
                claude_base_id(&base)
            } else {
                canonicalize_antigravity_claude_slug(&base)
            };
            let core = strip_antigravity_prefix(&folded);
            format!("{ANTIGRAVITY_CLAUDE_PREFIX}{core}")
        }
        _ => with_ag(&id),
    };
    Classified {
        id,
        public_id,
        provider,
        quota_group,
    }
}

/// `abstractGeminiModelId(x, 'anthropic')`: (baseId, effort, isTiered); `ag-` kept.
fn abstract_claude(raw: &str) -> (String, &'static str, bool) {
    let t = js::trim(raw);
    let without = MODELS_PREFIX_RE.replace_all(t, "").into_owned();
    let without = js::trim(&without).to_owned();
    let has_ag = without.to_lowercase().starts_with(ANTIGRAVITY_PREFIX);
    let unprefixed = strip_antigravity_prefix(&without).to_owned();
    if !CLAUDE_HEAD_RE.test(&unprefixed) {
        return (without, "", false);
    }
    let (core, eff, tiered) = abstract_claude_base(&unprefixed);
    let base = if has_ag {
        format!("{ANTIGRAVITY_PREFIX}{core}")
    } else {
        core
    };
    (base, eff, tiered)
}

fn claude_base_id(raw: &str) -> String {
    abstract_claude(raw).0
}

static MODELS_PREFIX_RE: LazyJsRegex = js_re!(r"^models\/", "i");
static CLAUDE_HEAD_RE: LazyJsRegex = js_re!(r"^claude-[a-z0-9]", "i");
static MODEL_SLUG_RE: LazyJsRegex = js_re!(r"^[a-z0-9][a-z0-9._-]{0,99}$", "");
static THINKING_MARK_RE: LazyJsRegex = js_re!(r"-thinking(?:$|[-()])", "i");
static PAREN_EFFORT_RE: LazyJsRegex = js_re!(r"\(([^()]+)\)$", "");
static AUTO_RE: LazyJsRegex = js_re!(r"^(?:auto|adaptive)$", "i");
static ONE_M_RE: LazyJsRegex = js_re!(r"\[1m\]$", "i");

/// `indexAccountModelCatalog(account)`: raw model id -> (provider, quota group).
pub type CatalogIndex = Vec<(String, &'static str, String)>;

pub fn index_account_model_catalog(account: Option<&Value>) -> CatalogIndex {
    let mut out: CatalogIndex = Vec::new();
    let Some(entries) = account
        .and_then(|a| a.get("model_catalog"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for item in entries {
        if !item.is_object() {
            continue;
        }
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| MODEL_SLUG_RE.test(s))
        else {
            continue;
        };
        let provider = normalize_provider(item.get("provider").and_then(Value::as_str))
            .unwrap_or_else(|| infer_provider_from_slug(id));
        let qg = match item.get("quota_group").and_then(Value::as_str) {
            Some(q) if QUOTA_GROUPS.contains(&q) => q.to_owned(),
            _ => quota_group_for_model(id, Some(provider)).to_owned(),
        };
        match out.iter_mut().find(|(k, _, _)| k == id) {
            Some(e) => *e = (id.to_owned(), provider, qg),
            None => out.push((id.to_owned(), provider, qg)),
        }
    }
    out
}

fn hint<'a>(idx: &'a CatalogIndex, raw: &str) -> (Option<&'static str>, Option<&'a str>) {
    idx.iter()
        .find(|(k, _, _)| k == raw)
        .map_or((None, None), |(_, p, q)| (Some(*p), Some(q.as_str())))
}

/// `collapseAntigravityModels(rawModels, { catalogIndex, isEnabled })` entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Collapsed {
    pub public_id: String,
    pub provider: &'static str,
    pub quota_group: String,
    pub supported_efforts: Vec<String>,
    pub raw_models: Vec<String>,
    pub upstream_is_tiered: bool,
    pub has_bare: bool,
}

pub fn collapse_antigravity_models(raw_models: &[String], idx: &CatalogIndex) -> Vec<Collapsed> {
    let mut grouped: Vec<(String, Collapsed, Vec<String>)> = Vec::new();
    for raw0 in raw_models {
        let raw = js::trim(raw0);
        if raw.is_empty() || is_blocked_upstream_gemini_model(raw) {
            continue;
        }
        let (ph, qh) = hint(idx, raw);
        let c = classify_antigravity_model(raw, ph, qh);
        let google = c.provider == "google" && is_google_gemini_base(raw);
        let claude = c.provider == "anthropic" && is_antigravity_claude_base(raw);
        let abs: Option<(&'static str, bool)> = if google {
            let a = abstract_google_model_id(raw);
            Some((a.effort, a.is_tiered))
        } else if claude {
            let (_, e, t) = abstract_claude(strip_antigravity_prefix(raw));
            Some((e, t))
        } else {
            None
        };
        let key = c.public_id.to_lowercase();
        let pos = match grouped.iter().position(|(k, _, _)| *k == key) {
            Some(p) => p,
            None => {
                grouped.push((
                    key,
                    Collapsed {
                        public_id: c.public_id.clone(),
                        provider: c.provider,
                        quota_group: c.quota_group.clone(),
                        supported_efforts: Vec::new(),
                        raw_models: Vec::new(),
                        upstream_is_tiered: false,
                        has_bare: false,
                    },
                    Vec::new(),
                ));
                grouped.len() - 1
            }
        };
        let (_, b, efforts) = &mut grouped[pos];
        if !b.raw_models.iter().any(|r| r == raw) {
            b.raw_models.push(raw.to_owned());
        }
        match abs {
            Some((e, true)) if !e.is_empty() => {
                efforts.push(e.to_owned());
                b.upstream_is_tiered = true;
            }
            _ => b.has_bare = true,
        }
    }
    grouped
        .into_iter()
        .map(|(_, mut b, efforts)| {
            b.supported_efforts = sort_efforts(&efforts)
                .into_iter()
                .map(str::to_owned)
                .collect();
            b
        })
        .collect()
}

#[derive(Default)]
struct Bucket {
    public_id: String,
    bare: Option<Classified>,
    thinking: Option<Classified>,
    tiered: Vec<(&'static str, Classified)>,
}

impl Bucket {
    fn tier(&self, e: &str) -> Option<&Classified> {
        self.tiered.iter().find(|(k, _)| *k == e).map(|(_, c)| c)
    }
}

fn hit_of(
    public_id: &str,
    c: &Classified,
    effort: &str,
    supported: Vec<String>,
    tiered: bool,
) -> Resolved {
    Resolved {
        public_id: public_id.to_owned(),
        upstream_model: c.id.clone(),
        provider: c.provider.to_owned(),
        owned_by: c.provider.to_owned(),
        quota_group: c.quota_group.clone(),
        resolved_effort: effort.to_owned(),
        supported_efforts: supported,
        upstream_is_tiered: tiered,
    }
}

/// `resolveBucketCandidate(bucket, {...})`.
fn resolve_bucket(
    b: &Bucket,
    model_tiers: &[String],
    explicit: &str,
    disabled: bool,
    norm_default: &str,
    prefer_thinking: bool,
) -> Option<Resolved> {
    let keys: Vec<&str> = b.tiered.iter().map(|(k, _)| *k).collect();
    let available: Vec<String> = sort_efforts(&keys).into_iter().map(str::to_owned).collect();
    if let Some(lowest) = available.first().cloned() {
        let mut allowed: Vec<String> = model_tiers.to_vec();
        allowed.extend(available.iter().cloned());
        let allowed: Vec<String> = sort_efforts(&allowed)
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut explicit = explicit.to_owned();
        if !explicit.is_empty() && !allowed.is_empty() && !allowed.contains(&explicit) {
            explicit = clamp_effort_to_available(&explicit, &allowed);
        }
        if !explicit.is_empty() {
            let hit = b.tier(&explicit)?;
            let eff = if disabled { "off" } else { explicit.as_str() };
            return Some(hit_of(&b.public_id, hit, eff, available, true));
        }
        if disabled || norm_default == "off" {
            if let Some(bare) = &b.bare {
                return Some(hit_of(&b.public_id, bare, "off", available, false));
            }
            let low = b.tier(&lowest)?;
            return Some(hit_of(&b.public_id, low, "off", available, true));
        }
        let target =
            if !norm_default.is_empty() && norm_default != "auto" && b.tier(norm_default).is_some()
            {
                norm_default.to_owned()
            } else {
                lowest
            };
        let hit = b.tier(&target)?;
        return Some(hit_of(&b.public_id, hit, &target, available, true));
    }
    let off = disabled || norm_default == "off";
    let hit = if off {
        b.bare.as_ref().or(b.thinking.as_ref())
    } else if prefer_thinking {
        b.thinking.as_ref().or(b.bare.as_ref())
    } else {
        b.bare.as_ref().or(b.thinking.as_ref())
    }?;
    let eff = if disabled {
        "off".to_owned()
    } else if !explicit.is_empty() {
        explicit.to_owned()
    } else if !norm_default.is_empty() && norm_default != "auto" {
        norm_default.to_owned()
    } else {
        String::new()
    };
    Some(hit_of(&b.public_id, hit, &eff, Vec::new(), false))
}

fn infer_default_claude_efforts(base_id: &str) -> Vec<String> {
    let lower = base_id.to_lowercase();
    let v: &[&str] = if lower.contains("haiku") {
        &[]
    } else if lower.contains("opus") {
        &["low", "medium", "high", "xhigh"]
    } else {
        &["low", "medium", "high"]
    };
    v.iter().map(|s| (*s).to_owned()).collect()
}

/// `normalizeTierToken(raw)` (model-catalog.mjs:128).
fn normalize_tier_token(raw: &str) -> String {
    let s = js::trim(raw).to_lowercase();
    let s = s.strip_prefix("thinking_level_").unwrap_or(&s);
    if s.is_empty() || is_disabled_effort_token(s) || s == "auto" || s == "adaptive" {
        return String::new();
    }
    let named = normalize_gemini_effort_token(s);
    if !named.is_empty() {
        return named.to_owned();
    }
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) {
        let m = super::model_ids::effort_from_thinking_budget(s.parse().unwrap_or(f64::NAN));
        return if m == "none" {
            String::new()
        } else {
            m.to_owned()
        };
    }
    String::new()
}

const PREVIEW_FALLBACKS: &[(&str, &str)] = &[
    ("gemini-3-pro-preview", "gemini-3-pro"),
    ("gemini-3.1-pro-preview", "gemini-3.1-pro"),
    ("gemini-3-flash-preview", "gemini-3-flash"),
    ("gemini-3.1-flash-lite-preview", "gemini-3.1-flash-lite"),
];

/// Options of `resolveUpstreamModel`.
#[derive(Clone, Debug, Default)]
pub struct ResolveOpts<'a> {
    pub allow_unprefixed_non_gemini: bool,
    pub requested_effort: Option<&'a str>,
    pub default_effort: Option<&'a str>,
    pub thinking_disabled: bool,
    pub alias_map: &'a [(String, String)],
}

/// `resolveUpstreamModel(requestedId, availableRawModels, opts)`.
pub fn resolve_upstream_model(
    requested: &str,
    raw_models: &[String],
    idx: &CatalogIndex,
    o: &ResolveOpts<'_>,
) -> Option<Resolved> {
    if raw_models.is_empty() || !valid_request(requested) {
        return None;
    }
    resolve_candidate(requested, &index_candidates(raw_models, idx), o)
}

fn valid_request(requested: &str) -> bool {
    !js::trim(requested).is_empty() && !is_blocked_upstream_gemini_model(requested)
}

/// All public models in one quota summary resolve against the same account catalog.
pub(super) struct Candidates {
    raw_by_lower: Vec<(String, Classified)>,
    public_by_lower: Vec<(String, Classified)>,
    google: Vec<(String, Bucket)>,
    claude: Vec<(String, Bucket)>,
}

impl Candidates {
    pub(super) fn resolve(&self, requested: &str, opts: &ResolveOpts<'_>) -> Option<Resolved> {
        if !valid_request(requested) {
            return None;
        }
        resolve_candidate(requested, self, opts)
    }
}

pub(super) fn index_candidates(raw_models: &[String], idx: &CatalogIndex) -> Candidates {
    let mut raw_by_lower: Vec<(String, Classified)> = Vec::new();
    let mut public_by_lower: Vec<(String, Classified)> = Vec::new();
    let mut google: Vec<(String, Bucket)> = Vec::new();
    let mut claude: Vec<(String, Bucket)> = Vec::new();
    let upsert =
        |v: &mut Vec<(String, Classified)>, k: String, c: Classified, keep_first: bool| match v
            .iter_mut()
            .find(|(x, _)| *x == k)
        {
            Some(e) if !keep_first => e.1 = c,
            Some(_) => {}
            None => v.push((k, c)),
        };
    for raw0 in raw_models {
        let raw = js::trim(raw0);
        if raw.is_empty() || is_blocked_upstream_gemini_model(raw) {
            continue;
        }
        let (ph, qh) = hint(idx, raw);
        let c = classify_antigravity_model(raw, ph, qh);
        upsert(&mut raw_by_lower, raw.to_lowercase(), c.clone(), false);
        upsert(
            &mut public_by_lower,
            c.public_id.to_lowercase(),
            c.clone(),
            true,
        );
        if c.provider == "google" && is_google_gemini_base(raw) {
            let abs = abstract_google_model_id(raw);
            let key = abs.base_id.to_lowercase();
            let pos = google
                .iter()
                .position(|(k, _)| *k == key)
                .unwrap_or_else(|| {
                    google.push((
                        key,
                        Bucket {
                            public_id: abs.base_id.clone(),
                            ..Bucket::default()
                        },
                    ));
                    google.len() - 1
                });
            let b = &mut google[pos].1;
            if abs.is_tiered && !abs.effort.is_empty() {
                if b.tier(abs.effort).is_none() {
                    b.tiered.push((abs.effort, c));
                }
            } else if b.bare.is_none() {
                b.bare = Some(c);
            }
        } else if c.provider == "anthropic" && is_antigravity_claude_base(raw) {
            let (base, eff, tiered) = abstract_claude(strip_antigravity_prefix(raw));
            let key = base.to_lowercase();
            let pos = claude
                .iter()
                .position(|(k, _)| *k == key)
                .unwrap_or_else(|| {
                    claude.push((
                        key,
                        Bucket {
                            public_id: c.public_id.clone(),
                            ..Bucket::default()
                        },
                    ));
                    claude.len() - 1
                });
            let b = &mut claude[pos].1;
            if tiered && !eff.is_empty() {
                if b.tier(eff).is_none() {
                    b.tiered.push((eff, c));
                }
            } else if THINKING_MARK_RE.test(raw) {
                if b.thinking.is_none() {
                    b.thinking = Some(c);
                }
            } else if b.bare.is_none() {
                b.bare = Some(c);
            }
        }
    }
    Candidates {
        raw_by_lower,
        public_by_lower,
        google,
        claude,
    }
}

#[allow(clippy::too_many_lines)]
fn resolve_candidate(requested: &str, index: &Candidates, o: &ResolveOpts<'_>) -> Option<Resolved> {
    let Candidates {
        raw_by_lower,
        public_by_lower,
        google,
        claude,
    } = index;
    // parseInboundRequestModel(rawRequested, aliasMap)
    let raw_req = js::trim(requested).to_owned();
    let mut work = raw_req.clone();
    if work.contains('/') {
        if let Some(t) = work.split('/').rfind(|p| !p.is_empty()) {
            work = t.to_owned();
        }
    }
    work = js::trim(&ONE_M_RE.replace_all(&work, "")).to_owned();
    let mut paren_effort = String::new();
    let mut paren_disabled = false;
    if let Some(m) = PAREN_EFFORT_RE.exec(&work).filter(|m| m.start > 0) {
        let token = js::trim(m.group(1).unwrap_or("")).to_owned();
        let start = m.start;
        if is_disabled_effort_token(&token) {
            paren_disabled = true;
            work = js::trim(&work[..start]).to_owned();
        } else {
            let p = normalize_tier_token(&token);
            if !p.is_empty() {
                paren_effort = p;
                work = js::trim(&work[..start]).to_owned();
            } else if AUTO_RE.test(&token) {
                work = js::trim(&work[..start]).to_owned();
            }
        }
    }
    work = resolve_gemini_model_alias(&work, o.alias_map);
    if work.is_empty() {
        return None;
    }
    let disabled = o.thinking_disabled
        || o.requested_effort.is_some_and(is_disabled_effort_token)
        || paren_disabled;
    let opt_explicit = normalize_gemini_effort_token(o.requested_effort.unwrap_or(""));
    let norm_default = match o.default_effort {
        Some(d) if is_disabled_effort_token(d) => "off".to_owned(),
        Some(d) if AUTO_RE.test(js::trim(d)) => "auto".to_owned(),
        Some(d) => normalize_gemini_effort_token(d).to_owned(),
        None => String::new(),
    };
    let try_google = |cand: &str, inherited: &str| -> Option<Resolved> {
        if !is_google_gemini_base(cand) {
            return None;
        }
        let abs = abstract_google_model_id(cand);
        let b = &google
            .iter()
            .find(|(k, _)| *k == abs.base_id.to_lowercase())?
            .1;
        let implied = if !paren_effort.is_empty() {
            paren_effort.as_str()
        } else if !abs.effort.is_empty() {
            abs.effort
        } else {
            inherited
        };
        let explicit = if implied.is_empty() {
            opt_explicit
        } else {
            implied
        };
        resolve_bucket(
            b,
            &infer_default_google_efforts(&b.public_id, "level"),
            explicit,
            disabled,
            &norm_default,
            false,
        )
    };
    let try_claude = |cand: &str| -> Option<Resolved> {
        if !is_antigravity_claude_base(cand) {
            return None;
        }
        let unprefixed = strip_antigravity_prefix(cand).to_owned();
        let (base, eff, _) = abstract_claude(&unprefixed);
        let b = &claude.iter().find(|(k, _)| *k == base.to_lowercase())?.1;
        let implied = if paren_effort.is_empty() {
            eff
        } else {
            paren_effort.as_str()
        };
        let explicit = if implied.is_empty() {
            opt_explicit
        } else {
            implied
        };
        let had_thinking = THINKING_MARK_RE.test(&unprefixed);
        resolve_bucket(
            b,
            &infer_default_claude_efforts(&base),
            explicit,
            disabled,
            &norm_default,
            had_thinking
                || !explicit.is_empty()
                || (!norm_default.is_empty() && norm_default != "off"),
        )
    };
    let try_google_fallback = |cand: &str| -> Option<Resolved> {
        if let Some(r) = try_google(cand, "") {
            return Some(r);
        }
        if !is_google_gemini_base(cand) {
            return None;
        }
        let stripped = strip_ci_suffix(&strip_ci_suffix(cand, "-latest"), "-thinking");
        if stripped != cand {
            if let Some(r) = try_google(&stripped, "") {
                return Some(r);
            }
        }
        let abs = abstract_google_model_id(&stripped);
        let lower = abs.base_id.to_lowercase();
        let alt = PREVIEW_FALLBACKS
            .iter()
            .find(|(k, _)| *k == lower)
            .map(|(_, v)| *v)
            .or_else(|| {
                PREVIEW_FALLBACKS
                    .iter()
                    .find(|(_, v)| *v == lower)
                    .map(|(k, _)| *k)
            })?;
        try_google(alt, abs.effort)
    };
    if let Some(r) = try_google_fallback(&work) {
        return Some(r);
    }
    if is_google_gemini_base(&work) {
        return None;
    }
    let canonical = canonicalize_antigravity_claude_slug(&work);
    let mut candidates = vec![work.clone()];
    if !canonical.is_empty() && canonical.to_lowercase() != work.to_lowercase() {
        candidates.push(canonical);
    }
    let non_tiered_effort = if disabled {
        "off".to_owned()
    } else if !opt_explicit.is_empty() {
        opt_explicit.to_owned()
    } else if !paren_effort.is_empty() {
        paren_effort.clone()
    } else if !norm_default.is_empty() && norm_default != "auto" {
        norm_default.clone()
    } else {
        String::new()
    };
    let non_tiered =
        |c: &Classified| hit_of(&c.public_id, c, &non_tiered_effort, Vec::new(), false);
    let find = |v: &Vec<(String, Classified)>, k: &str| {
        v.iter().find(|(x, _)| x == k).map(|(_, c)| c.clone())
    };
    for cand in &candidates {
        let lower = cand.to_lowercase();
        // v170+: legacy `ag-claude-*` / `antigravity-claude-*` is strictly rejected.
        if lower.starts_with("ag-claude-") || lower.starts_with("antigravity-claude-") {
            continue;
        }
        // Explicit `anti-claude-*` prefix stripped to resolve Antigravity Claude models.
        if lower.starts_with("anti-claude-") {
            let stripped = &cand[ANTIGRAVITY_CLAUDE_PREFIX.len()..];
            if is_antigravity_claude_base(stripped) {
                if let Some(r) = try_claude(stripped) {
                    return Some(r);
                }
            }
            if let Some(c) = find(public_by_lower, &lower) {
                return Some(non_tiered(&c));
            }
        }
        if lower.starts_with(ANTIGRAVITY_PREFIX) {
            let stripped = &cand[ANTIGRAVITY_PREFIX.len()..];
            if let Some(r) = try_google_fallback(stripped) {
                return Some(r);
            }
            if let Some(c) = find(public_by_lower, &lower) {
                return Some(non_tiered(&c));
            }
            if let Some(c) = find(raw_by_lower, &stripped.to_lowercase()) {
                return Some(non_tiered(&c));
            }
        }
        if let Some(c) = find(public_by_lower, &lower).filter(|c| c.provider == "google") {
            return Some(non_tiered(&c));
        }
        if o.allow_unprefixed_non_gemini {
            if is_antigravity_claude_base(cand) {
                if let Some(r) = try_claude(cand) {
                    return Some(r);
                }
            }
            if let Some(c) = find(raw_by_lower, &lower) {
                return Some(non_tiered(&c));
            }
        }
    }
    None
}

fn strip_ci_suffix(s: &str, suffix: &str) -> String {
    match s.len().checked_sub(suffix.len()) {
        Some(cut) if s.is_char_boundary(cut) && s[cut..].eq_ignore_ascii_case(suffix) => {
            s[..cut].to_owned()
        }
        _ => s.to_owned(),
    }
}

// ------------------------------------------------------------------------ model policy gates

static NON_CHAT_RE: LazyJsRegex = js_re!(
    r"(?:^|[-_])(embedding|aqa|tts|live|audio|robotics|computer-use|imagen|veo)(?:$|[-_])",
    "i"
);

/// The policy switch that covers `model_id`, whatever spelling the caller used (alias, `anti-` /
/// `ag-` prefix, `models/` path, `-high` / `(high)` tier). `None` = the policy has no switch for it.
/// The model's own switch rules: a tier can be off while the model is on, never the other way round.
pub fn gemini_model_switch(
    policy: &ModelPolicy,
    model_id: &str,
    effort: Option<&str>,
) -> Option<bool> {
    // Twice, so `x[1m](high)` loses both markers like `x(high)[1m]` does.
    let mut bare = bare_model_id(&bare_model_id(model_id));
    if let Some(rest) = bare.to_lowercase().strip_prefix("antigravity-") {
        bare = format!("ag-{rest}");
    }
    if bare.is_empty() || is_blocked_upstream_id(&bare) {
        return None;
    }
    let canonical = resolve_canonical_model_id(policy, &bare);
    if canonical.provider != "google" && !policy.allow_third_party_models {
        return Some(false);
    }
    let first = if canonical.canonical_id.is_empty() {
        canonical.base_id.as_str()
    } else {
        canonical.canonical_id.as_str()
    };
    let lower = bare.to_lowercase();
    let (row, tier) = match policy
        .find_row(first)
        .or_else(|| policy.find_row(&canonical.base_id))
    {
        Some(row) => (
            row,
            // From the name as sent: `bare` has already lost a `(high)`.
            extract_implied_model_effort(model_id)
                .or(canonical.implied_effort)
                .unwrap_or_else(|| normalize_gemini_effort_token(effort.unwrap_or(""))),
        ),
        // The alias of one tier. `alias_map` only carries the enabled ones.
        None => policy.rows.iter().find_map(|r| {
            r.effort_overrides
                .iter()
                .find(|(_, _, aliases)| aliases.iter().any(|a| js::trim(a).to_lowercase() == lower))
                .map(|(e, _, _)| (r, normalize_gemini_effort_token(e)))
        })?,
    };
    let ov = (!tier.is_empty())
        .then(|| row.effort_overrides.iter().find(|(e, _, _)| e == tier))
        .flatten();
    Some(row.enabled && ov.is_none_or(|(_, enabled, _)| *enabled))
}

/// `isGeminiModelEnabled(policy, modelId, { effort })` (gemini-model-policy.mjs:1232).
pub fn is_gemini_model_enabled(policy: &ModelPolicy, model_id: &str, effort: Option<&str>) -> bool {
    let bare = bare_model_id(model_id);
    if bare.is_empty() || is_blocked_upstream_id(&bare) {
        return false;
    }
    if let Some(enabled) = gemini_model_switch(policy, model_id, effort) {
        return enabled;
    }
    let lower = bare.to_lowercase();
    if resolve_canonical_model_id(policy, &bare).provider == "google"
        || is_gemini_series_id(&bare)
        || lower == "gemini-3.1-flash-image"
        || lower == "nano-banana-2"
    {
        return false;
    }
    !NON_CHAT_RE.test(&bare)
}

/// `isGeminiCatalogModelEnabled(policy, modelId)`.
pub fn is_gemini_catalog_model_enabled(policy: &ModelPolicy, model_id: &str) -> bool {
    is_gemini_model_enabled(policy, model_id, None)
}

const REASONING_EFFORTS: &[&str] = &[
    "none", "minimal", "auto", "low", "medium", "high", "xhigh", "max", "ultra",
];

/// log-fields.mjs:35 `normalizeReasoningEffort`.
pub fn normalize_reasoning_effort(raw: Option<&Value>) -> Option<String> {
    let s = raw?.as_str()?;
    let lower = super::js::trim(s).to_lowercase();
    let e = lower.strip_prefix("thinking_level_").unwrap_or(&lower);
    REASONING_EFFORTS.contains(&e).then(|| e.to_owned())
}

/// `isAntigravityPolicyModelId(id)` (supports both legacy `ag-*` and v170+ `anti-*` naming).
pub fn is_antigravity_policy_model_id(id: &str) -> bool {
    let bare = super::model_ids::bare_model_id(id);
    if bare.is_empty() || super::model_ids::is_blocked_upstream_id(&bare) {
        return false;
    }
    if super::model_ids::is_gemini_series_id(&bare) {
        return true;
    }
    let lower = bare.to_lowercase();
    (lower.starts_with("anti-") || lower.starts_with("ag-"))
        && super::policy::is_antigravity_third_party_id(&bare)
}
