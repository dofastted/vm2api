//! gemini-model-policy.mjs:311 `bareModelId` + :330 `isGeminiSeriesId` (the rule
//! pre-dispatch-bypass.mjs uses). vm2-gemini has the same port; it is repeated here so the gate
//! does not depend on the Gemini data plane.

use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, trim, w};

static GEMINI_MODEL_RE: Re = Re::new(r"^gemini-[a-z0-9][a-z0-9._-]{0,95}$", "i");
static PAREN_EFFORT_RE: Re = Re::new(r"\(([^()]+)\)$", "");
static MODELS_PREFIX: Re = Re::new(r"^models\/", "i");
static ONE_M_SUFFIX: Re = Re::new(r"\[1m\]$", "i");
static DIGITS: Re = Re::new(r"^\d+$", "");

/// `normalizeImpliedEffortToken(raw) != null`.
fn effort_token(raw: &[u16]) -> bool {
    let s = vm2_jscompat::string::to_lower(trim(raw));
    if s.is_empty() {
        return false;
    }
    const WORDS: &[&str] = &[
        "none",
        "off",
        "disabled",
        "0",
        "minimal",
        "low",
        "medium",
        "med",
        "auto",
        "adaptive",
        "high",
        "xhigh",
        "extra_high",
        "extra-high",
        "max",
        "ultra",
    ];
    WORDS.iter().any(|x| vm2_jscompat::string::eq_str(&s, x)) || DIGITS.test(&s)
}

/// `bareModelId(raw)`.
fn bare_model_id(raw: &str) -> JsString {
    let units = w(raw);
    let s = trim(&units);
    if s.is_empty() {
        return Vec::new();
    }
    // (s.split('/').filter(Boolean).pop() || s)
    let last = s
        .split(|&c| c == u16::from(b'/'))
        .rfind(|p| !p.is_empty())
        .unwrap_or(s);
    let no_models = MODELS_PREFIX.replace(last, &[]);
    let mut bare = ONE_M_SUFFIX.replace(trim(&no_models), &[]);
    if let Some(m) = PAREN_EFFORT_RE.find(&bare) {
        if m.get(&bare, 1).is_some_and(effort_token) {
            bare.truncate(m.start());
        }
    }
    trim(&bare).to_vec()
}

/// `isGeminiSeriesId(id)`.
pub fn is_gemini_series_id(id: &str) -> bool {
    let bare = bare_model_id(id);
    if bare.is_empty() || bare.ends_with(&[u16::from(b'-')]) || bare.ends_with(&[u16::from(b'.')]) {
        return false;
    }
    GEMINI_MODEL_RE.test(&bare)
}
