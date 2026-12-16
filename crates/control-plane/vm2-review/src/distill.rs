//! core/distill-detect.mjs: rule normalization (`normalizeDistillRules` :304), the prompt
//! extraction shared with the refusal fingerprint (`extractPrompt` :150, `normalizeText` :76),
//! request structure (:189) and `detectDistill` (:481).
//!
//! The factory rules (`config/distill-rules.json`, which Node reads at import) are passed in as
//! [`DistillRules`]; nothing here reads files.

use vm2_jscompat::json::{Object, Value, to_js_string, to_number};
use vm2_jscompat::regexp::{Re, Regex};

use vm2_jscompat::string::{
    JsString, collapse_space, contains, eq_str, is_js_space, join, slice_head, to_lower, trim, w,
};

use crate::js::{arr_at, nn};
use crate::node_consts::gpt_ids::{GPT_ID_PREFIX, SKIP_GPT};

/// distill-detect.mjs:74 `LEGACY_PROMPT_SCAN`: the fork reads the whole conversation including
/// tool results (the policy gate, refusal fingerprints and session keys depend on it).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptScan {
    pub latest_only: bool,
    pub include_tool_results: bool,
}

pub const LEGACY_PROMPT_SCAN: PromptScan = PromptScan {
    latest_only: false,
    include_tool_results: true,
};

/// `detectDistill`'s own default when no options are passed (`{}`).
pub const DEFAULT_DETECT_SCAN: PromptScan = PromptScan {
    latest_only: true,
    include_tool_results: false,
};

static BACKSLASH_SPACE: Re = Re::new(r"\\\s+", "g");

/// distill-detect.mjs:76 `normalizeText`: lowercase, whitespace runs to one space, `\ ` to `\`, trim.
pub fn normalize_text(s: &[u16]) -> JsString {
    normalize_lowered(&to_lower(s))
}

/// [`normalize_text`] of a text that is already `to_lower`ed (the rest of the pipeline only).
fn normalize_lowered(lower: &[u16]) -> JsString {
    let collapsed = collapse_space(lower);
    let out = if collapsed.contains(&0x5C) {
        BACKSLASH_SPACE.replace(&collapsed, &w("\\"))
    } else {
        collapsed
    };
    trim(&out).to_vec()
}

/// :84 `contentToText`.
fn content_to_text(content: Option<&Value>, include_tools: bool) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let texts: Vec<JsString> = parts
                .iter()
                .map(|part| {
                    if part.truthy()
                        && crate::js::is(Some(part), "type", "tool_result")
                        && !include_tools
                    {
                        Vec::new()
                    } else {
                        content_to_text(Some(part), include_tools)
                    }
                })
                .filter(|t| !t.is_empty())
                .collect();
            join(&texts, &w("\n"))
        }
        Some(v @ Value::Object(_)) => {
            if let Some(t) = v.get_str("text") {
                t.to_vec()
            } else if let Some(t) = v.get_str("content") {
                t.to_vec()
            } else if v.get_array("content").is_some() {
                content_to_text(v.get("content"), include_tools)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// :103 `systemText`.
fn system_text(body: Option<&Value>, include_tools: bool) -> JsString {
    let Some(b) = body.filter(|b| b.is_object_like()) else {
        return Vec::new();
    };
    // Responses `instructions` is not ported (DIFFERENCES.md D1).
    match b.get("system") {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Array(_)) => content_to_text(Some(v), include_tools),
        _ => Vec::new(),
    }
}

/// :113 `messageRoleTexts`.
fn message_role_texts(body: Option<&Value>, roles: &[&str], include_tools: bool) -> Vec<JsString> {
    if !body.is_some_and(Value::is_object_like) {
        return Vec::new();
    }
    arr_at(body, "messages")
        .iter()
        .filter(|m| roles.iter().any(|r| crate::js::is(Some(m), "role", r)))
        .map(|m| content_to_text(m.get("content"), include_tools))
        .filter(|t| !t.is_empty())
        .collect()
}

fn user_texts(body: Option<&Value>, include_tools: bool) -> Vec<JsString> {
    if !body.is_some_and(Value::is_object_like) {
        return Vec::new();
    }
    // Responses `input` is not ported (DIFFERENCES.md D1).
    let mut out = message_role_texts(body, &["user"], include_tools);
    out.retain(|t| !t.is_empty());
    out
}

/// What `extractPrompt` returns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prompt {
    pub system: JsString,
    pub user: JsString,
    pub joined: JsString,
}

/// :150 `extractPrompt(inbound, body, opts)`. Node passes the same object twice when there is no
/// separate converted body; its texts then appear twice in `joined`, and so they do here.
pub fn extract_prompt(inbound: Option<&Value>, body: Option<&Value>, scan: PromptScan) -> Prompt {
    let tools = scan.include_tool_results;
    let mut users = user_texts(inbound, tools);
    users.extend(user_texts(body, tools));
    // `scanUsers` is the latest user text or all of them; `joined` = systems ++ scanUsers. Built
    // from slices (the texts are not cloned: a legacy scan reads the whole conversation).
    let scan_users: &[JsString] = if scan.latest_only && !users.is_empty() {
        &users[users.len() - 1..]
    } else {
        &users
    };
    let mut systems: Vec<JsString> = vec![system_text(inbound, tools), system_text(body, tools)];
    systems.extend(message_role_texts(inbound, &["system", "developer"], tools));
    systems.extend(message_role_texts(body, &["system", "developer"], tools));
    systems.retain(|t| !t.is_empty());
    let user = if scan.latest_only {
        scan_users.first().cloned()
    } else {
        users.first().cloned()
    }
    .unwrap_or_default();
    let all: Vec<&[u16]> = systems
        .iter()
        .chain(scan_users)
        .map(Vec::as_slice)
        .collect();
    let joined = join(&all, &w("\n"));
    Prompt {
        system: systems.into_iter().next().unwrap_or_default(),
        user,
        joined,
    }
}

/// Request shape used by the harvest layer (:189 `extractStructure`).
#[derive(Clone, Debug, PartialEq)]
pub struct Structure {
    pub messages_count: usize,
    pub tools_count: usize,
    /// `null` when absent; `NaN` for a non-numeric value (as `Number(x)`).
    pub max_tokens: Option<f64>,
}

fn tools_count(body: Option<&Value>) -> usize {
    arr_at(body, "tools").len()
}

fn max_tokens_of(body: Option<&Value>) -> Option<f64> {
    let n = nn(body, "max_tokens")
        .or_else(|| nn(body, "max_output_tokens"))
        .or_else(|| nn(body, "max_new_tokens"))?;
    Some(to_number(n))
}

pub fn extract_structure(inbound: Option<&Value>, body: Option<&Value>) -> Structure {
    let src = match body {
        Some(b) if b.is_object_like() => Some(b),
        _ => inbound.filter(|v| v.truthy()),
    };
    // `body.input != null ? 1` dropped with the Responses shape (DIFFERENCES.md D1).
    let messages_count = src
        .and_then(|s| s.get_array("messages"))
        .map_or(0, Vec::len);
    let tools = match tools_count(src) {
        0 => tools_count(inbound),
        n => n,
    };
    Structure {
        messages_count,
        tools_count: tools,
        max_tokens: max_tokens_of(src).or_else(|| max_tokens_of(inbound)),
    }
}

/// :183 `isOpenaiPlatformModel`: the model id (`body.model ?? inbound.model`) is a GPT chat model.
/// Only the model name decides; there is no OpenAI request shape involved.
pub fn is_openai_platform_model(inbound: Option<&Value>, body: Option<&Value>) -> bool {
    let model = nn(body, "model").or_else(|| nn(inbound, "model"));
    let raw = match model {
        Some(v) if v.truthy() => to_js_string(v),
        _ => return false,
    };
    let raw = trim(&raw);
    if raw.is_empty() {
        return false;
    }
    let slash = w("/");
    let parts: Vec<&[u16]> = vm2_jscompat::string::split_str(raw, &slash)
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let id = parts.last().copied().unwrap_or(raw);
    if SKIP_GPT.test(&to_lower(id)) {
        return false;
    }
    // isGptSeriesId(id): String(id).trim() starts with gpt and is not a skipped family.
    let id = trim(id);
    GPT_ID_PREFIX.test(id) && !SKIP_GPT.test(id)
}

/// Normalized distill rules (`normalizeDistillRules` output).
#[derive(Clone, Debug, PartialEq)]
pub struct DistillRules {
    pub enabled: bool,
    pub skip_official: bool,
    pub skip_zero: bool,
    pub error: DistillError,
    pub structure: DistillStructure,
    pub hard_needles: Vec<JsString>,
    pub needles: Vec<JsString>,
    pub patterns: Vec<JsString>,
    pub fingerprints: Vec<JsString>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DistillError {
    pub status: f64,
    pub r#type: JsString,
    pub code: JsString,
    pub message: JsString,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DistillStructure {
    pub min_max_tokens: f64,
    pub require_no_tools: bool,
    pub require_single_turn: bool,
    pub contest_pattern: JsString,
}

impl DistillRules {
    /// distill-detect.mjs:29 `blankDistillRules`.
    pub fn blank() -> Self {
        Self {
            enabled: true,
            skip_official: true,
            skip_zero: true,
            error: DistillError {
                status: 403.0,
                r#type: w("permission_error"),
                code: w("distill_blocked"),
                message: Vec::new(),
            },
            structure: DistillStructure {
                min_max_tokens: 1.0,
                require_no_tools: true,
                require_single_turn: true,
                contest_pattern: Vec::new(),
            },
            hard_needles: Vec::new(),
            needles: Vec::new(),
            patterns: Vec::new(),
            fingerprints: Vec::new(),
        }
    }

    /// The factory rules from the shipped panel file (`normalizeDistillRules(data, { fill: false })`).
    pub fn factory(raw: &Value) -> Self {
        normalize_distill_rules(Some(raw), None)
    }

    /// The JSON object Node returns (key order included).
    pub fn to_value(&self) -> Value {
        let list = |l: &[JsString]| Value::Array(l.iter().cloned().map(Value::String).collect());
        let mut err = Object::new();
        err.set("status", Value::Number(self.error.status));
        err.set("type", Value::String(self.error.r#type.clone()));
        err.set("code", Value::String(self.error.code.clone()));
        err.set("message", Value::String(self.error.message.clone()));
        let mut st = Object::new();
        st.set(
            "min_max_tokens",
            Value::Number(self.structure.min_max_tokens),
        );
        st.set(
            "require_no_tools",
            Value::Bool(self.structure.require_no_tools),
        );
        st.set(
            "require_single_turn",
            Value::Bool(self.structure.require_single_turn),
        );
        st.set(
            "contest_pattern",
            Value::String(self.structure.contest_pattern.clone()),
        );
        let mut o = Object::new();
        o.set("enabled", Value::Bool(self.enabled));
        o.set("skip_official", Value::Bool(self.skip_official));
        o.set("skip_zero", Value::Bool(self.skip_zero));
        o.set("error", Value::Object(err));
        o.set("structure", Value::Object(st));
        o.set("hard_needles", list(&self.hard_needles));
        o.set("needles", list(&self.needles));
        o.set("patterns", list(&self.patterns));
        o.set("fingerprints", list(&self.fingerprints));
        Value::Object(o)
    }
}

/// `asStringList(v, fallback)`.
fn as_string_list(v: Option<&Value>, fallback: &[JsString]) -> Vec<JsString> {
    match v {
        Some(Value::Array(items)) => items
            .iter()
            .map(|x| {
                if x.truthy() {
                    trim(&to_js_string(x)).to_vec()
                } else {
                    Vec::new()
                }
            })
            .filter(|t| !t.is_empty())
            .collect(),
        _ => fallback.to_vec(),
    }
}

fn clamp_status(n: f64, fallback: f64) -> f64 {
    let safe = if fallback.is_finite() && (400.0..=599.0).contains(&fallback) {
        fallback.floor()
    } else {
        403.0
    };
    if !n.is_finite() || !(400.0..=599.0).contains(&n) {
        safe
    } else {
        n.floor()
    }
}

fn positive_int(value: f64, fallback: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        fallback
    } else {
        value.floor()
    }
}

/// `src.key == null ? base : src.key !== false`.
fn flag(v: Option<&Value>, base: bool) -> bool {
    match v {
        None | Some(Value::Null) => base,
        Some(Value::Bool(false)) => false,
        Some(_) => true,
    }
}

/// :304 `normalizeDistillRules(raw, { fill })`: `factory = Some(..)` is `fill: true` (missing
/// fields come from the shipped file), `None` is `fill: false` (missing fields blank).
pub fn normalize_distill_rules(
    raw: Option<&Value>,
    factory: Option<&DistillRules>,
) -> DistillRules {
    let blank = DistillRules::blank();
    let base = factory.unwrap_or(&blank);
    let empty = Value::Object(Object::new());
    let src = raw.filter(|r| r.is_object_like()).unwrap_or(&empty);
    let err = src
        .get("error")
        .filter(|e| e.is_object_like())
        .unwrap_or(&empty);
    let st = src
        .get("structure")
        .filter(|e| e.is_object_like())
        .unwrap_or(&empty);
    let message = match err.get("message") {
        None | Some(Value::Null) => base.error.message.clone(),
        Some(m) => trim(&to_js_string(m)).to_vec(),
    };
    let listed = as_string_list(
        src.get("needles"),
        if factory.is_some() {
            &base.needles
        } else {
            &[]
        },
    );
    let hard_needles = {
        if src.get_array("hard_needles").is_some() {
            as_string_list(src.get("hard_needles"), &[])
        } else {
            let factory_hard: &[JsString] = factory.map_or(&[], |f| &f.hard_needles);
            if src.get_array("needles").is_none() {
                factory_hard.to_vec()
            } else {
                let have: Vec<JsString> = listed.iter().map(|t| to_lower(t)).collect();
                factory_hard
                    .iter()
                    .filter(|t| have.contains(&to_lower(t)))
                    .cloned()
                    .collect()
            }
        }
    };
    let hard_set: Vec<JsString> = hard_needles.iter().map(|t| to_lower(t)).collect();
    let mut patterns = as_string_list(
        src.get("patterns"),
        if factory.is_some() {
            &base.patterns
        } else {
            &[]
        },
    );
    patterns.truncate(80);
    let text_or = |v: Option<&Value>, fallback: &[u16], default: &str| -> JsString {
        match v {
            Some(x) if x.truthy() => to_js_string(x),
            _ if !fallback.is_empty() => fallback.to_vec(),
            _ => w(default),
        }
    };
    let status_raw = match err.get("status") {
        None | Some(Value::Null) => base.error.status,
        Some(s) => to_number(s),
    };
    let min_raw = match st.get("min_max_tokens") {
        None | Some(Value::Null) => base.structure.min_max_tokens,
        Some(v) => to_number(v),
    };
    DistillRules {
        enabled: flag(src.get("enabled"), base.enabled),
        skip_official: flag(src.get("skip_official"), base.skip_official),
        skip_zero: flag(src.get("skip_zero"), base.skip_zero),
        error: DistillError {
            status: clamp_status(status_raw, base.error.status),
            r#type: text_or(err.get("type"), &base.error.r#type, "permission_error"),
            code: text_or(err.get("code"), &base.error.code, "distill_blocked"),
            message: slice_head(&message, 200).to_vec(),
        },
        structure: DistillStructure {
            min_max_tokens: positive_int(min_raw, base.structure.min_max_tokens),
            require_no_tools: flag(st.get("require_no_tools"), base.structure.require_no_tools),
            require_single_turn: flag(
                st.get("require_single_turn"),
                base.structure.require_single_turn,
            ),
            contest_pattern: match st.get("contest_pattern") {
                None | Some(Value::Null) => base.structure.contest_pattern.clone(),
                Some(v) => trim(&to_js_string(v)).to_vec(),
            },
        },
        needles: listed
            .into_iter()
            .filter(|t| !hard_set.contains(&to_lower(t)))
            .collect(),
        hard_needles,
        patterns,
        fingerprints: as_string_list(
            src.get("fingerprints"),
            if factory.is_some() {
                &base.fingerprints
            } else {
                &[]
            },
        ),
    }
}

/// `matchFingerprints(text, fingerprints)` on `normalizeText(text)` (`hay`, computed by the caller).
fn match_fingerprints_in(hay: &[u16], fingerprints: &[JsString]) -> Option<JsString> {
    if hay.is_empty() {
        return None;
    }
    fingerprints.iter().find_map(|raw| {
        let needle = normalize_text(raw);
        (!needle.is_empty() && contains(hay, &needle)).then(|| slice_head(raw, 80).to_vec())
    })
}

/// Each UTF-16 unit as its own 1–3 byte UTF-8-style sequence (surrogates encoded as themselves,
/// like CESU-8). The code is prefix-free and self-synchronizing (lead bytes never equal
/// continuation bytes), so a byte occurrence of an encoded needle can only start at a unit
/// boundary and covers whole units: byte substring search over it is exactly UTF-16 unit
/// substring search (`String.prototype.includes`), lone surrogates included.
fn unit_bytes(s: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + s.len() / 4);
    for &c in s {
        if c < 0x80 {
            out.push(c as u8);
        } else if c < 0x800 {
            out.extend_from_slice(&[0xC0 | (c >> 6) as u8, 0x80 | (c & 0x3F) as u8]);
        } else {
            out.extend_from_slice(&[
                0xE0 | (c >> 12) as u8,
                0x80 | ((c >> 6) & 0x3F) as u8,
                0x80 | (c & 0x3F) as u8,
            ]);
        }
    }
    out
}

/// `matchNeedles(text, needles)` on the lowercased text (`hay` = [`unit_bytes`] of
/// `text.toLowerCase()`): the first needle in list order that occurs anywhere, as Node's loop of
/// `hay.includes(needle.toLowerCase())`, in one Aho-Corasick pass over the prompt (V2a profile:
/// one `toLowerCase` plus a naive scan per needle per call was 18% of vm2d's busy CPU).
fn match_needles_in(hay: &[u8], needles: &[JsString]) -> Option<JsString> {
    if hay.is_empty() {
        return None;
    }
    let pats: Vec<(usize, Vec<u8>)> = needles
        .iter()
        .enumerate()
        .filter_map(|(i, raw)| {
            let needle = to_lower(raw);
            (!needle.is_empty()).then(|| (i, unit_bytes(&needle)))
        })
        .collect();
    if pats.is_empty() {
        return None;
    }
    // Standard semantics + overlapping iteration reports every occurrence of every needle; the
    // answer is the occurrence with the lowest list index.
    let Ok(ac) = aho_corasick::AhoCorasick::new(pats.iter().map(|(_, p)| p)) else {
        return pats
            .iter()
            .find(|(_, p)| bytes_contain(hay, p))
            .map(|(i, _)| needles[*i].clone());
    };
    let mut best = usize::MAX;
    for m in ac.find_overlapping_iter(hay) {
        let k = m.pattern().as_usize();
        if k < best {
            best = k;
            if best == 0 {
                break;
            }
        }
    }
    pats.get(best).map(|(i, _)| needles[*i].clone())
}

/// Plain byte substring test (fallback when the automaton cannot be built).
fn bytes_contain(hay: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle)
}

fn ascii_ci_ends_with(text: &[u16], end: usize, word: &str) -> Option<usize> {
    let word: Vec<u16> = word.encode_utf16().collect();
    if end < word.len() {
        return None;
    }
    let start = end - word.len();
    text[start..end]
        .iter()
        .zip(&word)
        .all(|(&a, &b)| a == b || (a < 128 && (a as u8).eq_ignore_ascii_case(&(b as u8))))
        .then_some(start)
}

fn skip_space_back(text: &[u16], mut end: usize) -> usize {
    while end > 0 && is_js_space(text[end - 1] as u32) {
        end -= 1;
    }
    end
}

fn is_ascii_word(c: u16) -> bool {
    matches!(c, 48..=57 | 65..=90 | 95 | 97..=122)
}

/// :253 `isNegatedExtraction(text, index)`: `/\b(?:do\s+not|don't|never|must\s+not|should\s+not)\s+$/i`
/// on `text.slice(0, index)`, evaluated backwards from `index` (the phrase must end where the
/// trailing whitespace run starts, since no alternative ends in whitespace).
pub fn is_negated_extraction(text: &[u16], index: usize) -> bool {
    let index = index.min(text.len());
    let k = skip_space_back(text, index);
    if k == index {
        return false;
    }
    let boundary = |start: usize| start == 0 || !is_ascii_word(text[start - 1]);
    for single in ["don't", "never"] {
        if let Some(s) = ascii_ci_ends_with(text, k, single) {
            if boundary(s) {
                return true;
            }
        }
    }
    if let Some(not_start) = ascii_ci_ends_with(text, k, "not") {
        let gap_start = skip_space_back(text, not_start);
        if gap_start < not_start {
            for first in ["do", "must", "should"] {
                if let Some(s) = ascii_ci_ends_with(text, gap_start, first) {
                    if boundary(s) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// `matchPatterns(text, patterns)` on `normalizeText(text)` (`hay`, computed by the caller).
fn match_patterns_in(hay: &[u16], patterns: &[JsString]) -> Option<JsString> {
    if hay.is_empty() {
        return None;
    }
    for raw in patterns {
        let source = trim(raw);
        if source.is_empty() || source.len() > 400 {
            continue;
        }
        let Ok(re) = Regex::from_units(source, "gi") else {
            continue;
        };
        for found in re.iter(hay) {
            if !is_negated_extraction(hay, found.start()) {
                return Some(slice_head(found.text(hay), 80).to_vec());
            }
        }
    }
    None
}

fn contest_test(pattern: &[u16], text: &[u16]) -> bool {
    let source = trim(pattern);
    if source.is_empty() || source.len() > 400 {
        return false;
    }
    Regex::from_units(source, "i").is_ok_and(|re| re.test(text))
}

const HIGH_EFFORT: &[&str] = &["high", "xhigh", "max"];

fn lower_string_of(v: Option<&Value>) -> JsString {
    match v {
        Some(x) if x.truthy() => to_lower(&to_js_string(x)),
        _ => Vec::new(),
    }
}

/// :198 `inboundWantsThinkingText`.
fn inbound_wants_thinking_text(inbound: Option<&Value>, min_budget: f64) -> bool {
    let thinking = inbound
        .and_then(|i| i.get("thinking"))
        .filter(|t| t.truthy() && t.is_object_like());
    if let Some(t) = thinking {
        if eq_str(&lower_string_of(t.get("display")), "summarized") {
            return true;
        }
        let budget = match t.get("budget_tokens") {
            Some(b) if b.truthy() => to_number(b),
            _ => 0.0,
        };
        if eq_str(&lower_string_of(t.get("type")), "enabled")
            && min_budget.is_finite()
            && min_budget > 0.0
            && budget >= min_budget
        {
            return true;
        }
    }
    let effort = inbound
        .and_then(|i| i.get("reasoning_effort"))
        .filter(|e| e.truthy())
        .or_else(|| {
            inbound
                .and_then(|i| i.get("reasoning"))
                .and_then(|r| r.get("effort"))
                .filter(|e| e.truthy())
        });
    if let Some(e) = effort {
        let lower = to_lower(&to_js_string(e));
        if HIGH_EFFORT.iter().any(|h| eq_str(&lower, h)) {
            return true;
        }
    }
    let n = inbound
        .and_then(|i| i.get("n"))
        .filter(|v| v.truthy())
        .or_else(|| {
            inbound
                .and_then(|i| i.get("num_generations"))
                .filter(|v| v.truthy())
        })
        .map_or(1.0, to_number);
    n > 1.0
}

fn is_harvest(inbound: Option<&Value>, structure: &Structure, rules: &DistillRules) -> bool {
    let st = &rules.structure;
    if st.require_no_tools && structure.tools_count > 0 {
        return false;
    }
    if st.require_single_turn && structure.messages_count > 1 {
        return false;
    }
    let min_tok = st.min_max_tokens;
    if !min_tok.is_finite() || min_tok <= 0.0 {
        return false;
    }
    if let Some(m) = structure.max_tokens {
        if m < min_tok {
            return false;
        }
    }
    inbound_wants_thinking_text(inbound, min_tok)
}

/// One layer hit (`{ layer, rule, evidence }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DistillHit {
    pub layer: &'static str,
    pub rule: &'static str,
    pub evidence: JsString,
}

/// `detectDistill` result: `block` carries the configured error.
#[derive(Clone, Debug, PartialEq)]
pub struct DistillVerdict {
    pub block: bool,
    pub hits: Vec<DistillHit>,
    pub error: Option<DistillError>,
}

impl DistillVerdict {
    fn pass() -> Self {
        Self {
            block: false,
            hits: Vec::new(),
            error: None,
        }
    }

    /// The JSON object Node returns.
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set(
            "action",
            Value::str(if self.block { "block" } else { "pass" }),
        );
        let hits = self
            .hits
            .iter()
            .map(|h| {
                let mut x = Object::new();
                x.set("layer", Value::str(h.layer));
                x.set("rule", Value::str(h.rule));
                x.set("evidence", Value::String(h.evidence.clone()));
                Value::Object(x)
            })
            .collect();
        o.set("hits", Value::Array(hits));
        if let Some(e) = &self.error {
            let mut err = Object::new();
            err.set("status", Value::Number(e.status));
            err.set("type", Value::String(e.r#type.clone()));
            err.set("code", Value::String(e.code.clone()));
            err.set("message", Value::String(e.message.clone()));
            o.set("error", Value::Object(err));
        }
        Value::Object(o)
    }
}

/// `detectDistill(ctx, rules, opts)` context.
#[derive(Clone, Copy, Debug, Default)]
pub struct DistillCtx<'a> {
    pub inbound: Option<&'a Value>,
    pub body: Option<&'a Value>,
    pub official: bool,
    pub zero_inject: bool,
}

/// :481 `detectDistill(ctx, rules, opts)`. `rules` must already be normalized against the factory
/// (`normalize_distill_rules(raw, Some(&factory))`, which is what Node does on every call).
pub fn detect_distill(ctx: DistillCtx, rules: &DistillRules, scan: PromptScan) -> DistillVerdict {
    if !rules.enabled {
        return DistillVerdict::pass();
    }
    if is_openai_platform_model(ctx.inbound, ctx.body) {
        return DistillVerdict::pass();
    }
    let prompt = extract_prompt(ctx.inbound, ctx.body, scan);
    let block = |hits: Vec<DistillHit>| DistillVerdict {
        block: true,
        hits,
        error: Some(rules.error.clone()),
    };
    // The whole prompt is lowercased once (Node lowercases it again in every matcher), and
    // `normalizeText(joined)` is derived from that one copy; each only when a rule list needs it.
    // A matcher with an empty rule list answers '' whatever the text, so it is skipped.
    let lower = std::cell::LazyCell::new(|| to_lower(&prompt.joined));
    let lower_units = std::cell::LazyCell::new(|| unit_bytes(&lower));
    let norm_joined = std::cell::LazyCell::new(|| normalize_lowered(&lower));
    if !rules.hard_needles.is_empty() {
        if let Some(e) = match_needles_in(&lower_units, &rules.hard_needles) {
            return block(vec![DistillHit {
                layer: "content",
                rule: "harvest_needle",
                evidence: e,
            }]);
        }
    }
    if !rules.patterns.is_empty() {
        if let Some(e) = match_patterns_in(&norm_joined, &rules.patterns) {
            return block(vec![DistillHit {
                layer: "content",
                rule: "distill_regex",
                evidence: e,
            }]);
        }
    }
    if (rules.skip_official && ctx.official) || (rules.skip_zero && ctx.zero_inject) {
        return DistillVerdict::pass();
    }
    let structure = extract_structure(ctx.inbound, ctx.body);
    let mut hits = Vec::new();
    if !rules.fingerprints.is_empty() {
        let user_norm;
        let fp_hay: &[u16] = if prompt.user.is_empty() {
            &norm_joined
        } else {
            user_norm = normalize_text(&prompt.user);
            &user_norm
        };
        if let Some(e) = match_fingerprints_in(fp_hay, &rules.fingerprints) {
            hits.push(DistillHit {
                layer: "content",
                rule: "fingerprint",
                evidence: e,
            });
        }
    }
    if !rules.needles.is_empty() {
        if let Some(e) = match_needles_in(&lower_units, &rules.needles) {
            hits.push(DistillHit {
                layer: "content",
                rule: "needle",
                evidence: e,
            });
        }
    }
    // `contest && isHarvest(...)`: both are pure, so the cheap structure test goes first and the
    // contest regex scans the prompt only for a harvest-shaped request.
    if is_harvest(ctx.inbound, &structure, rules)
        && contest_test(&rules.structure.contest_pattern, &prompt.joined)
    {
        hits.push(DistillHit {
            layer: "structure",
            rule: "harvest",
            evidence: w("contest+harvest"),
        });
    }
    if hits.is_empty() {
        DistillVerdict::pass()
    } else {
        block(hits)
    }
}
