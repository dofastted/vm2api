use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use gateway_ir::{FlatBlock, FlatItem, FlatRole};
use vm2_jscompat::json;
use vm2_jscompat::regexp::{Match, Re, Regex};
use vm2_jscompat::string::{self, JsString};

use crate::config::Mode;
use crate::error::TranslationError;
use crate::protect;
use crate::quantities::{compare_quantities, digits_accounted_for};

const MAX_INPUT: usize = 256_000;
const MAX_UNSPLIT: usize = 64_000;
pub(crate) const MAX_ANSWER: usize = 32_000;
const ANSWER_TOOL: &str = "AskUserQuestion";
const OPEN: u16 = 0x27E6; // ⟦
const CLOSE: u16 = 0x27E7; // ⟧

static LINE_BREAK: Re = Re::new(r"[\r\n]", "");
static SKIPPED_BY_PROVIDER: Re = Re::new("<<NO_TRANSLATION_NEEDED>>", "");
static ANY_BRACKET: Re = Re::new(r"[⟦⟧]", "");
static EN_NEGATION: Re = Re::new(
    r"\b(?:not|never|cannot|don['’]t|mustn['’]t|can['’]t)\b",
    "i",
);
pub(crate) static ZH_NEGATION: Re = Re::new(r"[不禁勿未没无别否]", "");
pub(crate) static ZH_PROHIBITION: Re = Re::new(r"不要|禁止|不得|不许|勿|不能|不可|不允许", "");
/// Prohibitions a `zh-zh` rewrite may carry; a superset of [`ZH_PROHIBITION`] with the
/// wording a mainland or Singapore/Malaysia request actually uses. `别` is handled separately
/// because it is also an ordinary word (`特别`, `分别`, `别人`).
const REWRITE_PROHIBITIONS: &[&str] = &[
    "不要",
    "禁止",
    "严禁",
    "切勿",
    "请勿",
    "不得",
    "不许",
    "勿",
    "不能",
    "不可",
    "不允许",
];
pub(crate) static EN_PROHIBITION: Re = Re::new(
    r"\b(?:not|never|avoid|without|forbid(?:den)?|prohibited|mustn['’]t|don['’]t|cannot|can['’]t|no)\b",
    "i",
);
static ARROW_LINE: Re = Re::new(r"\n\s*→", "");
static DECIMAL: Re = Re::new(r"^[+-]?\d+(?:[.,]\d+)+$", "");

/// Punctuation that ends a clause: a prohibition before it cannot govern what follows.
const CLAUSE_END: &[char] = &[
    '，', ',', '。', '.', '；', ';', '：', ':', '！', '!', '？', '?', '\n', '\r',
];
/// Conjunctions that start a new predicate, so a prohibition in the previous clause does not
/// reach across them. Coordinations (`和`、`或`、`并且`) stay inside the clause: a negation
/// before them normally governs the later verb too.
const CLAUSE_JOINERS: &[&str] = &["但是", "不过", "然而", "可是", "然后", "接着", "另外", "但"];
/// Words where `别` means "other" or `特别`, not a prohibition.
const OTHER_BIE: &[&str] = &[
    "别人", "别的", "别处", "别国", "别样", "别种", "别家", "别个", "别具", "别名", "别号", "别字",
    "别称", "别墅", "别扭", "别致",
];
/// Characters that form compounds ending in `别` (`特别`, `区别`, …).
const COMPOUND_BIE_PREV: &[char] = &[
    '特', '区', '类', '级', '差', '性', '识', '辨', '告', '离', '派', '鉴', '判',
];

/// Merged byte ranges of the prohibitions in `text`, in order.
fn prohibition_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for phrase in REWRITE_PROHIBITIONS {
        for (start, _) in text.match_indices(phrase) {
            ranges.push((start, start + phrase.len()));
        }
    }
    for (i, ch) in text.char_indices() {
        if ch == '别' {
            let prev = text[..i].chars().next_back();
            let compound = prev.is_some_and(|prev| COMPOUND_BIE_PREV.contains(&prev));
            let other = OTHER_BIE.iter().any(|word| text[i..].starts_with(*word));
            if !compound && !other {
                ranges.push((i, i + ch.len_utf8()));
            }
        }
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            // `请勿` also contains `勿`, `切勿` too: one prohibition, not two.
            Some(last) if start < last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    merged
}

/// Byte ranges of the clauses of `text`, excluding the boundary punctuation and joiners.
fn clauses(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        let ch = rest.chars().next().expect("a char");
        if CLAUSE_END.contains(&ch) {
            out.push((start, i));
            i += ch.len_utf8();
            start = i;
            continue;
        }
        if let Some(joiner) = CLAUSE_JOINERS.iter().find(|j| rest.starts_with(**j)) {
            out.push((start, i));
            i += joiner.len();
            start = i;
            continue;
        }
        i += ch.len_utf8();
    }
    out.push((start, text.len()));
    out
}

/// The clauses of a text, each with the end offsets of the prohibitions inside it.
struct Clauses {
    starts: Vec<usize>,
    ends: Vec<usize>,
    prohibitions: Vec<Vec<usize>>,
}

impl Clauses {
    fn new(text: &str) -> Self {
        let ranges = clauses(text);
        let starts: Vec<usize> = ranges.iter().map(|&(start, _)| start).collect();
        let ends: Vec<usize> = ranges.iter().map(|&(_, end)| end).collect();
        let mut prohibitions = vec![Vec::new(); ranges.len()];
        let found = prohibition_ranges(text);
        let mut next = 0;
        for (i, &(start, end)) in ranges.iter().enumerate() {
            while next < found.len() && found[next].0 < start {
                next += 1;
            }
            while next < found.len() && found[next].0 < end {
                if found[next].1 <= end {
                    prohibitions[i].push(found[next].1);
                }
                next += 1;
            }
            prohibitions[i].sort_unstable();
        }
        Self {
            starts,
            ends,
            prohibitions,
        }
    }

    fn any_prohibition(&self) -> bool {
        self.prohibitions.iter().any(|ends| !ends.is_empty())
    }

    /// Whether the clause ending at byte `pos` carries a prohibition governing what follows.
    fn negated_at(&self, pos: usize) -> bool {
        let Some(idx) = self
            .starts
            .partition_point(|&start| start <= pos)
            .checked_sub(1)
        else {
            return false;
        };
        if pos >= self.ends[idx] {
            return false;
        }
        self.prohibitions[idx].partition_point(|&end| end <= pos) > 0
    }
}

/// For each governed token, whether each occurrence in `text` is governed by a prohibition.
fn negated_by_token(
    text: &str,
    clauses: &Clauses,
    governed: &HashSet<char>,
) -> HashMap<char, Vec<bool>> {
    let mut out: HashMap<char, Vec<bool>> = HashMap::new();
    for (pos, ch) in text.char_indices() {
        if governed.contains(&ch) {
            out.entry(ch).or_default().push(clauses.negated_at(pos));
        }
    }
    out
}

/// Whether a `zh-zh` rewrite dropped a prohibition.
///
/// A rewrite must not turn 「不要删除」 into 「删除」: every source prohibition needs a
/// counterpart in the output, and the verb one governs (`删`, the first alphanumeric after the
/// negator) must stay inside a prohibition in the output, at the same relative occurrence. A
/// rewrite may not add affirmative uses of a governed verb either (`不要删除数据库` →
/// `不要删除日志，然后删除数据库`). Checking clauses rather than a fixed character window lets
/// modifiers sit between negator and verb (`不要直接删除` stays prohibited) and stops unrelated
/// words containing `无` or `别` (`无条件`、`特别`) from counting as a negation. A rewrite that
/// replaces the verb outright (`不要修改` → `请勿改动`) is accepted when the output still carries
/// a prohibition; erring toward rejection only sends the original text on.
fn rewrite_dropped_prohibition(before: &[u16], plain: &[u16]) -> bool {
    let source = string::lossy(before);
    let output = string::lossy(plain);
    if source == output {
        return false;
    }
    let source_prohibitions = prohibition_ranges(&source);
    let output_prohibitions = prohibition_ranges(&output);
    // One output prohibition cannot cover two independently prohibited instructions.
    if output_prohibitions.len() < source_prohibitions.len() {
        return true;
    }
    let mut governed: HashSet<char> = HashSet::new();
    for &(_, end) in &source_prohibitions {
        if let Some(token) = source[end..].chars().find(|c| c.is_alphanumeric()) {
            governed.insert(token);
        }
    }
    let source_clauses = Clauses::new(&source);
    let output_clauses = Clauses::new(&output);
    let source_negated = negated_by_token(&source, &source_clauses, &governed);
    let output_negated = negated_by_token(&output, &output_clauses, &governed);
    governed.into_iter().any(|token| {
        let source_seq = source_negated.get(&token).map(Vec::as_slice).unwrap_or(&[]);
        let output_seq = output_negated.get(&token).map(Vec::as_slice).unwrap_or(&[]);
        if output_seq.is_empty() {
            // No occurrence of the governed token: a synonym may have replaced the phrase
            // (`不要修改` → `请勿改动`). Accept that only when the output still carries a
            // prohibition; a bare affirmative rewrite has none.
            return !output_clauses.any_prohibition();
        }
        let expected = source_seq.iter().filter(|&&negated| negated).count();
        let actual = output_seq.iter().filter(|&&negated| negated).count();
        let source_affirmative = source_seq.len() - expected;
        let output_affirmative = output_seq.len() - actual;
        actual < expected
            || output_affirmative > source_affirmative
            || source_seq
                .iter()
                .zip(output_seq)
                .any(|(&source_neg, &output_neg)| source_neg && !output_neg)
    })
}

fn separator() -> &'static JsString {
    static CELL: OnceLock<JsString> = OnceLock::new();
    CELL.get_or_init(|| string::w("⟦⟧"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    pub start: usize,
    pub end: usize,
    pub role: FlatRole,
}

pub fn last_run(items: &[FlatItem]) -> Option<Run> {
    let role = items.last()?.role;
    let start = items
        .iter()
        .rposition(|it| it.role != role)
        .map_or(0, |i| i + 1);
    Some(Run {
        start,
        end: items.len(),
        role,
    })
}

pub fn run_before(items: &[FlatItem], run: &Run) -> Option<Run> {
    if run.start == 0 {
        return None;
    }
    let role = items[run.start - 1].role;
    let start = items[..run.start]
        .iter()
        .rposition(|it| it.role != role)
        .map_or(0, |i| i + 1);
    Some(Run {
        start,
        end: run.start,
        role,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    ToolResult,
    NoInput,
    English,
    Unchanged,
}

impl Skip {
    pub const fn as_str(self) -> &'static str {
        match self {
            Skip::ToolResult => "tool_result",
            Skip::NoInput => "no_input",
            Skip::English => "english",
            Skip::Unchanged => "unchanged",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Validator {
    Legacy,
    #[default]
    Shadow,
    V2,
}

impl Validator {
    pub const fn as_str(self) -> &'static str {
        match self {
            Validator::Legacy => "legacy",
            Validator::Shadow => "shadow",
            Validator::V2 => "v2",
        }
    }
}

impl std::str::FromStr for Validator {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "legacy" => Ok(Validator::Legacy),
            "shadow" => Ok(Validator::Shadow),
            "v2" => Ok(Validator::V2),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Numbers {
    pub legacy: bool,
    pub candidate: bool,
    pub count: usize,
    pub reason: Option<&'static str>,
    pub block: Option<usize>,
    pub span: Option<usize>,
    pub index: usize,
    pub legacy_block: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub item: usize,
    pub response: bool,
    pub key: JsString,
    pub value: JsString,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restored {
    pub texts: Vec<(usize, JsString)>,
    pub answers: Vec<Answer>,
}

pub struct Options<'a> {
    pub mode: Mode,
    pub answers: bool,
    pub split: bool,
    pub redaction: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
}

pub(crate) struct TypedAnswer {
    pub(crate) item: usize,
    pub(crate) response: bool,
    pub(crate) key: JsString,
    pub(crate) value: JsString,
    pub(crate) result_text: String,
}

enum Slot {
    Text { item: usize },
    Answer { ordinal: usize },
}

pub struct Prepared {
    mode: Mode,
    typed: Vec<TypedAnswer>,
    slots: Vec<Slot>,
    inputs: Vec<JsString>,
    saved: Vec<JsString>,
    marker: Regex,
    boundary: JsString,
    originals: Vec<JsString>,
    pub text: JsString,
}

pub enum Current {
    Skip(Skip),
    Prompt(Prepared),
}

fn fresh_id() -> JsString {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = string::w(&format!(
        "{nanos:x}-{}",
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    string::w(&string::sha256_hex(&seed)[..10])
}

pub(crate) fn is_text_slot(item: &FlatItem) -> bool {
    matches!(
        item.block,
        FlatBlock::Text {
            signature: None,
            ..
        }
    ) && !item.readonly_protected
        && !item.is_system_context
}

pub(crate) fn typed_answers(items: &[FlatItem]) -> Vec<TypedAnswer> {
    let mut out = Vec::new();
    let Some(turn) = last_run(items) else {
        return out;
    };
    if turn.role != FlatRole::User {
        return out;
    }
    let Some(prev) = run_before(items, &turn) else {
        return out;
    };
    if prev.role != FlatRole::Assistant {
        return out;
    }
    let calls = &items[prev.start..prev.end];
    for (offset, item) in items[turn.start..turn.end].iter().enumerate() {
        let FlatBlock::ToolResult {
            call_id,
            output_text,
            is_error,
            ..
        } = &item.block
        else {
            continue;
        };
        if call_id.is_empty()
            || *is_error
            || !output_text.starts_with('{')
            || output_text.len() > MAX_ANSWER
        {
            continue;
        }
        let Some(FlatBlock::ToolCall {
            name, args_json, ..
        }) = calls
            .iter()
            .map(|it| &it.block)
            .find(|b| matches!(b, FlatBlock::ToolCall { call_id: cid, .. } if cid == call_id))
        else {
            continue;
        };
        if name != ANSWER_TOOL {
            continue;
        }
        let Ok(input) = json::parse(args_json) else {
            continue;
        };
        let Some(questions) = input.get_array("questions") else {
            continue;
        };
        let Ok(json::Value::Object(result)) = json::parse(output_text) else {
            continue;
        };
        if let Some(json::Value::Object(answers)) = result.get("answers") {
            for (question, value) in answers.iter() {
                let json::Value::String(value) = value else {
                    continue;
                };
                if string::is_blank(value) {
                    continue;
                }
                let Some(question_def) = questions
                    .iter()
                    .find(|q| q.get_str("question") == Some(question.as_slice()))
                else {
                    continue;
                };
                let labels: Vec<&[u16]> = question_def
                    .get_array("options")
                    .map(|options| options.iter().filter_map(|o| o.get_str("label")).collect())
                    .unwrap_or_default();
                let chosen = |part: &[u16]| labels.iter().any(|label| *label == part);
                if chosen(value)
                    || string::split_str(value, &string::w(", "))
                        .iter()
                        .all(|p| chosen(p))
                {
                    continue;
                }
                out.push(TypedAnswer {
                    item: turn.start + offset,
                    response: false,
                    key: question.clone(),
                    value: value.clone(),
                    result_text: output_text.clone(),
                });
            }
        }
        let lone_open_question =
            questions.len() == 1 && questions[0].get_array("options").is_none_or(Vec::is_empty);
        if let Some(json::Value::String(response)) = result.get("response") {
            if lone_open_question {
                out.push(TypedAnswer {
                    item: turn.start + offset,
                    response: true,
                    key: string::w("response"),
                    value: response.clone(),
                    result_text: output_text.clone(),
                });
            }
        }
    }
    out
}

fn keep(saved: &mut Vec<JsString>, marker: &Regex, id: &[u16], span: &[u16]) -> JsString {
    let inner = marker.replace_with(span, |m| saved_marker(saved, span, m).unwrap_or_default());
    let mut out = vec![OPEN];
    out.extend_from_slice(id);
    out.push(b':' as u16);
    out.extend(string::w(&saved.len().to_string()));
    out.push(CLOSE);
    saved.push(inner);
    out
}

fn saved_marker(saved: &[JsString], text: &[u16], m: &Match) -> Option<JsString> {
    let (s, e) = m.group(1)?;
    saved
        .get(string::lossy(&text[s..e]).parse::<usize>().ok()?)
        .cloned()
}

pub fn prepare(items: &[FlatItem], opts: &Options) -> Result<Current, TranslationError> {
    prepare_except(items, opts, &[])
}

pub fn prepare_except(
    items: &[FlatItem],
    opts: &Options,
    done: &[usize],
) -> Result<Current, TranslationError> {
    let turn = last_run(items);
    let texts: Vec<(usize, JsString)> = match turn {
        Some(t) if t.role == FlatRole::User => items[t.start..t.end]
            .iter()
            .enumerate()
            .filter(|(_, it)| is_text_slot(it))
            .map(|(offset, it)| (t.start + offset, string::w(text_of(it))))
            .filter(|(item, _)| !done.contains(item))
            .collect(),
        _ => Vec::new(),
    };
    let mut typed = if opts.answers {
        typed_answers(items)
    } else {
        Vec::new()
    };
    typed.retain(|answer| !done.contains(&answer.item));
    if texts.is_empty() && typed.is_empty() {
        let continues_tool = turn.is_some_and(|t| {
            items[t.start..t.end]
                .iter()
                .any(|it| matches!(it.block, FlatBlock::ToolResult { .. }))
        });
        let skip = if continues_tool {
            Skip::ToolResult
        } else {
            Skip::NoInput
        };
        return Ok(Current::Skip(skip));
    }
    let candidates: Vec<JsString> = texts
        .iter()
        .map(|(_, text)| text.clone())
        .chain(typed.iter().map(|a| a.value.clone()))
        .collect();
    if candidates.iter().map(|c| c.len()).sum::<usize>() > MAX_INPUT {
        return Err(TranslationError::new("translation_input_too_large"));
    }
    // Check redaction on pre-mask originals (and full tool result JSON) so masking cannot hide secrets.
    if let Some(rejects) = opts.redaction {
        let blocked = texts.iter().any(|(_, text)| rejects(&string::lossy(text)))
            || typed.iter().any(|a| {
                rejects(&string::lossy(&a.value))
                    || (!a.result_text.is_empty() && rejects(&a.result_text))
            });
        if blocked {
            return Err(TranslationError::new("translation_redaction_blocked"));
        }
    }
    let id = fresh_id();
    let marker = Regex::new(
        &format!("\u{27E6}{}:(\\d+)\u{27E7}", string::lossy(&id)),
        "g",
    )
    .unwrap_or_else(|e| panic!("built-in marker pattern must compile: {e}"));
    let boundary = string::concat(&[&[OPEN], id.as_slice(), &string::w(":block"), &[CLOSE]]);
    let mut prepared = Prepared {
        mode: opts.mode,
        typed,
        slots: Vec::new(),
        inputs: Vec::new(),
        saved: Vec::new(),
        marker,
        boundary,
        originals: candidates.clone(),
        text: Vec::new(),
    };
    for (i, text) in candidates.iter().enumerate() {
        if opts.mode == Mode::ZhEn && !protect::has_non_ascii(text) {
            continue;
        }
        let quoted_prompt = opts.mode == Mode::ZhEn && protect::is_whole_quoted(text);
        let masked = {
            let mut hand_out =
                |span: &[u16]| keep(&mut prepared.saved, &prepared.marker, id.as_slice(), span);
            protect::mask_text(text, &mut hand_out, quoted_prompt)
        };
        let prose = prepared.marker.replace(&masked, &[]);
        let in_source_language = match opts.mode {
            Mode::ZhEn => protect::has_foreign_letter(&prose),
            Mode::EnZh => protect::has_ascii_letter(&prose) && !protect::mostly_chinese(&prose),
            // A rewrite keeps the language and only changes the regional wording: any Han
            // character is enough, mixed English identifiers do not disqualify the text.
            Mode::ZhZh => protect::has_han(&prose),
            Mode::S2t | Mode::T2s => protect::has_han(&prose),
        };
        if !in_source_language {
            continue;
        }
        // Reject broken reminder halves left outside markers so reminder internals never leak.
        if protect::stray_reminder_outside_markers(&masked, &prepared.marker) {
            return Err(TranslationError::new("translation_envelope"));
        }
        prepared.slots.push(if i < texts.len() {
            Slot::Text { item: texts[i].0 }
        } else {
            Slot::Answer {
                ordinal: i - texts.len(),
            }
        });
        prepared.inputs.push(masked);
    }
    if prepared.inputs.is_empty() {
        let english = candidates.iter().all(|c| !protect::has_non_ascii(c))
            && candidates.iter().any(|c| protect::has_ascii_letter(c));
        let skip = if english {
            Skip::English
        } else {
            Skip::Unchanged
        };
        return Ok(Current::Skip(skip));
    }
    prepared.text = string::join(&prepared.inputs, &prepared.boundary);
    if !opts.split && prepared.text.len() > MAX_UNSPLIT {
        return Err(TranslationError::new("translation_input_too_large"));
    }
    Ok(Current::Prompt(prepared))
}

fn text_of(item: &FlatItem) -> &str {
    match &item.block {
        FlatBlock::Text { text, .. } => text,
        _ => "",
    }
}

impl Prepared {
    fn expand(&self, text: &[u16]) -> JsString {
        self.marker.replace_with(text, |m| {
            saved_marker(&self.saved, text, m).unwrap_or_default()
        })
    }

    fn markers(&self, text: &[u16]) -> JsString {
        let mut out = Vec::new();
        for m in self.marker.iter(text) {
            out.extend_from_slice(m.text(text));
        }
        out
    }

    /// Unmask decimal literals and split on other markers so quantities cannot drift across protected spans.
    fn spans(&self, text: &[u16]) -> Vec<JsString> {
        let replaced =
            self.marker
                .replace_with(text, |m| match saved_marker(&self.saved, text, m) {
                    Some(saved) if DECIMAL.test(&saved) => saved,
                    _ => separator().clone(),
                });
        string::split_str(&replaced, separator())
            .into_iter()
            .map(<[u16]>::to_vec)
            .collect()
    }

    pub fn restore(
        self,
        output: &[u16],
        validator: Validator,
    ) -> Result<(Restored, Numbers), TranslationError> {
        let parts = string::split_str(output, &self.boundary);
        if parts.len() != self.inputs.len() {
            return Err(TranslationError::invalid("translation_layout"));
        }
        let compare = matches!(validator, Validator::Shadow | Validator::V2);
        let mut numbers = Numbers {
            legacy: true,
            candidate: true,
            count: 0,
            reason: None,
            block: None,
            span: None,
            index: 0,
            legacy_block: None,
        };
        let mut restored = Restored::default();
        let mut accounted = true;
        for (i, part) in parts.iter().enumerate() {
            let before = self.inputs[i].as_slice();
            let plain = self.marker.replace(part, &[]);
            if LINE_BREAK.test(&plain) || SKIPPED_BY_PROVIDER.test(part) {
                return Err(TranslationError::invalid("translation_layout"));
            }
            if ANY_BRACKET.test(&plain) || self.markers(part) != self.markers(before) {
                return Err(TranslationError::invalid("translation_marker"));
            }
            let in_target_language = match self.mode {
                Mode::EnZh => protect::mostly_chinese(&plain),
                Mode::ZhEn => {
                    protect::has_ascii_letter(&plain) && !protect::has_foreign_letter(&plain)
                }
                // The rewrite must stay Chinese, but mixed identifiers and technical terms may
                // make up half the prose: requiring Han is the check that fits a `zh-zh` pair.
                Mode::ZhZh => protect::has_han(&plain),
                Mode::S2t | Mode::T2s => true,
            };
            if !in_target_language {
                return Err(TranslationError::invalid("translation_language"));
            }
            let negation_dropped = match self.mode {
                Mode::EnZh => EN_NEGATION.test(before) && !ZH_NEGATION.test(&plain),
                Mode::ZhEn => ZH_PROHIBITION.test(before) && !EN_PROHIBITION.test(&plain),
                // A rewrite must not turn 「不要删除」 into 「删除」.
                Mode::ZhZh => rewrite_dropped_prohibition(before, &plain),
                Mode::S2t | Mode::T2s => false,
            };
            if negation_dropped {
                return Err(TranslationError::invalid("translation_negation"));
            }
            let source = self.marker.replace(before, &[]);
            let legacy = protect::digits(&plain) == protect::digits(&source);
            accounted &= legacy || digits_accounted_for(&source, &plain);
            numbers.legacy &= legacy;
            if compare {
                let source = self.spans(before);
                let dest = self.spans(part);
                for (j, span) in source.iter().enumerate() {
                    let result =
                        compare_quantities(span, dest.get(j).map_or(&[], |v| v.as_slice()));
                    numbers.count += result.count;
                    if let Some(reason) = result.reason {
                        numbers.candidate = false;
                        if numbers.reason.is_none() {
                            numbers.reason = Some(reason);
                            numbers.block = Some(i);
                            numbers.span = Some(j);
                            numbers.index = result.index;
                        }
                    }
                }
                if !legacy && numbers.legacy_block.is_none() {
                    numbers.legacy_block = Some(i);
                }
            }
            let value = self.expand(part);
            match self.slots[i] {
                Slot::Text { item } => {
                    let original = self.expand(before);
                    if self.mode == Mode::ZhEn {
                        let copied = (protect::doubled(&value) && !protect::doubled(&original))
                            || (value != original && self.originals.contains(&value));
                        if copied {
                            return Err(TranslationError::invalid("translation_duplicate"));
                        }
                        if ARROW_LINE.test(&original) && ARROW_LINE.test(&value) {
                            return Err(TranslationError::invalid("translation_ambiguous"));
                        }
                    }
                    restored.texts.push((item, value));
                }
                Slot::Answer { ordinal } => {
                    let answer = &self.typed[ordinal];
                    restored.answers.push(Answer {
                        item: answer.item,
                        response: answer.response,
                        key: answer.key.clone(),
                        value,
                    });
                }
            }
        }
        if validator == Validator::V2 && !numbers.candidate {
            return Err(TranslationError::invalid(
                numbers.reason.unwrap_or("translation_unknown"),
            ));
        }
        if validator != Validator::V2 && !accounted {
            return Err(TranslationError::invalid(
                numbers.reason.unwrap_or("translation_number_format"),
            ));
        }
        Ok((restored, numbers))
    }
}

impl Restored {
    pub fn apply(&self, items: &mut [FlatItem]) {
        for (index, text) in &self.texts {
            if let Some(FlatBlock::Text { text: slot, .. }) =
                items.get_mut(*index).map(|it| &mut it.block)
            {
                *slot = string::lossy(text);
            }
        }
        let mut next = 0;
        while next < self.answers.len() {
            let item = self.answers[next].item;
            next += self.answers[next..]
                .iter()
                .take_while(|a| a.item == item)
                .count();
            let Some(FlatBlock::ToolResult { output_text, .. }) =
                items.get_mut(item).map(|it| &mut it.block)
            else {
                continue;
            };
            let Ok(json::Value::Object(mut result)) = json::parse(output_text) else {
                continue;
            };
            for answer in self.answers.iter().filter(|a| a.item == item) {
                let value = json::Value::String(answer.value.clone());
                if answer.response {
                    result.set_units(answer.key.clone(), value);
                } else if let Some(json::Value::Object(answers)) = result.get_mut("answers") {
                    answers.set_units(answer.key.clone(), value);
                }
            }
            *output_text = string::lossy(&json::stringify(&json::Value::Object(result)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    enum Outcome {
        Skipped(Skip),
        Translated { items: Vec<FlatItem>, sent: String },
    }

    fn conversation(current: Vec<FlatItem>) -> Vec<FlatItem> {
        let mut items = vec![
            FlatItem::user_text(0, "历史需求"),
            FlatItem::assistant_text(1, "历史回复"),
        ];
        items.extend(current);
        items
    }

    fn tool_call(name: &str, args: &str) -> FlatItem {
        FlatItem {
            block: FlatBlock::ToolCall {
                call_id: "q".to_owned(),
                name: name.to_owned(),
                args_json: args.to_owned(),
                signature: None,
            },
            ..FlatItem::assistant_text(0, "")
        }
    }

    fn tool_result(content: &str) -> FlatItem {
        FlatItem {
            block: FlatBlock::ToolResult {
                call_id: "q".to_owned(),
                tool_name: None,
                output_text: content.to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            ..FlatItem::user_text(1, "")
        }
    }

    fn no_call(_: &str) -> String {
        panic!("the provider must not be called")
    }

    fn run(
        items: &[FlatItem],
        mode: Mode,
        reply: impl Fn(&str) -> String,
    ) -> Result<Outcome, TranslationError> {
        let mut items = items.to_vec();
        let opts = Options {
            mode,
            answers: true,
            split: false,
            redaction: None,
        };
        match prepare(&items, &opts)? {
            Current::Skip(skip) => Ok(Outcome::Skipped(skip)),
            Current::Prompt(prepared) => {
                let sent = string::lossy(&prepared.text);
                let answer = string::w(&reply(&sent));
                let (restored, _) = prepared.restore(&answer, Validator::Shadow)?;
                restored.apply(&mut items);
                Ok(Outcome::Translated { items, sent })
            }
        }
    }

    fn user_text(item: &FlatItem) -> &str {
        text_of(item)
    }

    #[test]
    fn only_the_new_request_reaches_the_provider_and_history_stays_exact() {
        let prompt =
            "不要修改 `login()` /tmp/登录.ts\n- 保留“账号已锁定” 30\n```js\nconst a=\"代码\"\n```";
        let translate = |text: &str| {
            text.replace("不要修改", "Do not change")
                .replace("保留", "Keep")
        };
        let Outcome::Translated { items, sent, .. } = run(
            &conversation(vec![FlatItem::user_text(2, prompt)]),
            Mode::ZhEn,
            translate,
        )
        .unwrap() else {
            panic!("the prompt must be translated");
        };
        assert_eq!(items[0], FlatItem::user_text(0, "历史需求"));
        assert_eq!(items[1], FlatItem::assistant_text(1, "历史回复"));
        assert_eq!(items[2], FlatItem::user_text(2, translate(prompt)));
        assert_eq!(items.len(), 3);
        for hidden in ["历史", "系统", "login", "账号", "登录", "代码"] {
            assert!(!sent.contains(hidden), "{hidden} leaked into {sent:?}");
        }
    }

    #[test]
    fn nothing_is_translated_for_empty_english_command_or_code_only_turns() {
        for (prompt, skip) in [
            ("", Skip::Unchanged),
            ("123", Skip::Unchanged),
            ("Continue", Skip::English),
            ("/review 中文", Skip::Unchanged),
            ("!echo 中文", Skip::Unchanged),
            ("`中文`", Skip::Unchanged),
            ("```\n中文\n```", Skip::Unchanged),
            ("https://a.com/中文", Skip::Unchanged),
            (
                "<system-reminder>系统中文</system-reminder>",
                Skip::Unchanged,
            ),
        ] {
            let found = run(
                &conversation(vec![FlatItem::user_text(2, prompt)]),
                Mode::ZhEn,
                |_| panic!("the provider must not be called for {prompt:?}"),
            )
            .unwrap();
            assert!(
                matches!(found, Outcome::Skipped(s) if s == skip),
                "{prompt:?}: {found:?}"
            );
        }
    }

    #[test]
    fn a_turn_that_only_continues_a_tool_loop_is_not_translated() {
        let loop_turn = [
            FlatItem::user_text(0, "继续"),
            tool_call("Read", "{}"),
            tool_result("done"),
        ];
        assert_eq!(
            run(&loop_turn, Mode::ZhEn, no_call).unwrap(),
            Outcome::Skipped(Skip::ToolResult)
        );
        assert_eq!(
            run(&[tool_result("查询成功")], Mode::ZhEn, no_call).unwrap(),
            Outcome::Skipped(Skip::ToolResult)
        );
        assert_eq!(
            run(
                &[
                    FlatItem::user_text(0, "继续"),
                    FlatItem::assistant_text(1, "好的")
                ],
                Mode::ZhEn,
                no_call
            )
            .unwrap(),
            Outcome::Skipped(Skip::NoInput)
        );
        assert_eq!(
            run(&[], Mode::ZhEn, no_call).unwrap(),
            Outcome::Skipped(Skip::NoInput)
        );
    }

    #[test]
    fn mixed_blocks_translate_in_one_call_including_the_text_after_a_reminder() {
        let Outcome::Translated { items, sent, .. } = run(
            &conversation(vec![
                tool_result("不动"),
                FlatItem::user_text(2, "<system-reminder>不要外发</system-reminder>继续"),
                FlatItem::user_text(2, "优化"),
            ]),
            Mode::ZhEn,
            |text| text.replace("继续", "Continue").replace("优化", "Optimize"),
        )
        .unwrap() else {
            panic!("the user texts must be translated");
        };
        assert_eq!(items[2], tool_result("不动"));
        assert_eq!(
            items[3],
            FlatItem::user_text(2, "<system-reminder>不要外发</system-reminder>Continue")
        );
        assert_eq!(items[4], FlatItem::user_text(2, "Optimize"));
        for hidden in ["不要外发", "不动"] {
            assert!(!sent.contains(hidden), "{hidden} leaked into {sent:?}");
        }
        let reminder_text = concat!(
            r#"<system-reminder id="abcd0123ef567890">"#,
            "\n不要外发\n",
            r#"</system-reminder id="abcd0123ef567890">"#
        );
        let mut reminder = FlatItem::user_text(2, reminder_text);
        reminder.is_system_context = true;
        let found = run(
            &conversation(vec![reminder.clone(), FlatItem::user_text(2, "优化")]),
            Mode::ZhEn,
            |text| text.replace("优化", "Optimize"),
        )
        .unwrap();
        let Outcome::Translated { items, sent, .. } = found else {
            panic!("the user text after the reminder must still be translated");
        };
        assert_eq!(items[2], reminder);
        assert_eq!(items[3], FlatItem::user_text(2, "Optimize"));
        assert!(
            !sent.contains("不要外发"),
            "the reminder text leaked into {sent:?}"
        );
        assert_eq!(sent, "优化");
    }

    #[test]
    fn an_id_reminder_wedged_into_the_middle_of_user_text_stays_home() {
        let prompt = concat!(
            "请继续优化\n",
            r#"<system-reminder id="abcd0123ef567890">"#,
            "\n内部上下文\n",
            r#"</system-reminder id="abcd0123ef567890">"#,
            "\n马上开始"
        );
        let Outcome::Translated { items, sent, .. } = run(
            &conversation(vec![FlatItem::user_text(2, prompt)]),
            Mode::ZhEn,
            |text| {
                text.replace("请继续优化", "Please continue to optimize")
                    .replace("马上开始", "Start now")
            },
        )
        .unwrap() else {
            panic!("the prose around the envelope must be translated");
        };
        for hidden in ["内部上下文", "system-reminder"] {
            assert!(!sent.contains(hidden), "{hidden} leaked into {sent:?}");
        }
        assert!(sent.contains("请继续优化"));
        let FlatBlock::Text { text, .. } = &items[2].block else {
            panic!("a text block");
        };
        assert!(text.contains(r#"<system-reminder id="abcd0123ef567890">"#));
        assert!(text.contains("内部上下文"));
        assert!(text.contains("Please continue to optimize"));
        assert!(text.contains("Start now"));
    }

    #[test]
    fn a_typed_answer_is_judged_with_its_whole_tool_result() {
        let call = FlatItem {
            block: FlatBlock::ToolCall {
                call_id: "q".to_owned(),
                name: ANSWER_TOOL.to_owned(),
                args_json: r#"{"questions":[{"question":"客户","options":[]}]}"#.to_owned(),
                signature: None,
            },
            ..FlatItem::assistant_text(1, "")
        };
        let result = |output: &str| FlatItem {
            block: FlatBlock::ToolResult {
                call_id: "q".to_owned(),
                tool_name: Some(ANSWER_TOOL.to_owned()),
                output_text: output.to_owned(),
                attachments: Vec::new(),
                is_error: false,
                loaded_tools: Vec::new(),
            },
            ..FlatItem::user_text(2, "")
        };
        let rejects = |text: &str| text.contains(r#""客户":"星河公司""#);
        assert!(
            !rejects("星河公司"),
            "the fixture must hit only on the whole result"
        );
        let secret_in_result = r#"{"answers":{"客户":"星河公司"}}"#;
        assert!(rejects(secret_in_result));
        let opts = Options {
            mode: Mode::ZhEn,
            answers: true,
            split: false,
            redaction: Some(&rejects),
        };
        let items = [call, result(secret_in_result)];
        let err = match prepare(&items, &opts) {
            Err(err) => err,
            Ok(_) => panic!("the whole tool result must keep the turn home"),
        };
        assert_eq!(err.code, "translation_redaction_blocked");
    }

    #[test]
    fn a_half_envelope_keeps_the_whole_block_home() {
        let broken_open = concat!(
            "继续优化\n",
            r#"<system-reminder id="abcd0123ef567890">"#,
            "\n没有闭标签的内容"
        );
        let err = run(
            &conversation(vec![FlatItem::user_text(2, broken_open)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        let stray_close = "继续优化</system-reminder id=\"abcd0123ef567890\">收尾";
        let err = run(
            &conversation(vec![FlatItem::user_text(2, stray_close)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        let nested = concat!(
            "请继续\n",
            "<system-reminder>项目说明\n",
            "<system-reminder>工具结果</system-reminder>\n",
            "内部规则\n",
            "</system-reminder>"
        );
        let err = run(
            &conversation(vec![FlatItem::user_text(2, nested)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        for path in [
            "请解释 src/system-reminder.ts 的逻辑",
            "请更新 docs/system-reminder.md 文档",
            "看看 /system-reminder/docs 怎么写",
        ] {
            let Outcome::Translated { items, .. } = run(
                &conversation(vec![FlatItem::user_text(2, path)]),
                Mode::ZhEn,
                |text| {
                    text.replace("请解释", "Explain")
                        .replace("请更新", "Update")
                        .replace("看看", "Check")
                        .replace("怎么写", "to write")
                        .replace("的逻辑", " logic")
                        .replace("文档", " the doc")
                },
            )
            .unwrap() else {
                panic!("a plain path named system-reminder must never be rejected: {path}");
            };
            let FlatBlock::Text { text, .. } = &items[2].block else {
                panic!("a text block");
            };
            assert!(
                text.contains("system-reminder"),
                "the path survives: {text}"
            );
        }
        let url_then_close = "参考 https://example.com/a</system-reminder>后续说明";
        let err = run(
            &conversation(vec![FlatItem::user_text(2, url_then_close)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        let english = "Explain <system-reminder> and what it wraps";
        assert_eq!(
            run(
                &conversation(vec![FlatItem::user_text(2, english)]),
                Mode::ZhEn,
                no_call
            )
            .unwrap(),
            Outcome::Skipped(Skip::English)
        );
        let tag_in_code = "解释一下 `<system-reminder>` 这个标签的用途";
        let Outcome::Translated { .. } = run(
            &conversation(vec![FlatItem::user_text(2, tag_in_code)]),
            Mode::ZhEn,
            |text| {
                text.replace("解释一下", "Explain")
                    .replace("这个标签的用途", "what this tag is for")
            },
        )
        .unwrap() else {
            panic!("the prose around the code span must translate");
        };
        let whole = concat!(
            "请继续\n",
            r#"<system-reminder id="abcd0123ef567890">"#,
            "\n内部\n",
            r#"</system-reminder id="abcd0123ef567890">"#,
            "\n马上开始"
        );
        let Outcome::Translated { sent, .. } = run(
            &conversation(vec![FlatItem::user_text(2, whole)]),
            Mode::ZhEn,
            |text| text.replace("请继续", "Please").replace("马上开始", "Now"),
        )
        .unwrap() else {
            panic!("the prose must translate");
        };
        assert!(!sent.contains("内部"));
    }

    #[test]
    fn a_number_word_may_return_as_a_digit_but_never_as_another_number() {
        let check = |source: &str, answer: &str| {
            let items = conversation(vec![FlatItem::user_text(2, source)]);
            run(&items, Mode::ZhEn, |_| answer.to_owned()).is_ok()
        };
        for (source, answer) in [
            ("看看这三个文件", "Look at these 3 files"),
            ("比较第2步和第十步", "Compare step 2 and step 10"),
            (
                "做两件事：先查 1，再查 2",
                "Do 2 things: check 1, then check 2",
            ),
            ("导出三万行", "Export 30,000 rows"),
            ("二〇二六年的数据", "Data of 2026"),
            ("导出两百零五行", "Export 205 rows"),
        ] {
            assert!(check(source, answer), "{source} / {answer}");
        }
        for (source, answer) in [
            ("看看这三个文件", "Look at these 5 files"),
            ("重试 3 次", "Retry 5 times"),
            ("重试 3 次，等 5 秒", "Wait 5 seconds, retry 3 times"),
            ("重试 3 次", "Retry"),
            ("看看文件", "Look at 2 files"),
            ("看看这三个文件", "Look at these 3 files and 3 more"),
        ] {
            assert!(!check(source, answer), "{source} / {answer}");
        }
    }

    #[test]
    fn empty_skipped_echoed_or_damaged_answers_fail_closed() {
        let prompt = conversation(vec![FlatItem::user_text(2, "继续 `foo`")]);
        for answer in ["", "<<NO_TRANSLATION_NEEDED>>", "继续", "Go", "Go ⟦999⟧"] {
            let err = run(&prompt, Mode::ZhEn, |_| answer.to_owned())
                .err()
                .unwrap_or_else(|| panic!("{answer:?} must be rejected"));
            assert_eq!(err.code, "translation_invalid", "{answer:?}");
        }
        let err = run(
            &conversation(vec![FlatItem::user_text(2, "继续 30")]),
            Mode::ZhEn,
            |text| text.replace("继续", "Go").replace("30", "31"),
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_invalid");
        assert!(
            err.reason.starts_with("translation_number"),
            "{}",
            err.reason
        );
    }

    #[test]
    fn dropped_prohibitions_and_foreign_markers_are_rejected() {
        let items = conversation(vec![FlatItem::user_text(2, "不要删除记录")]);
        let err = run(&items, Mode::ZhEn, |_| "Delete the records".to_owned()).unwrap_err();
        assert_eq!(err.reason, "translation_negation");
        let items = conversation(vec![FlatItem::user_text(2, "继续 /tmp/example")]);
        let err = run(&items, Mode::ZhEn, |sent| format!("{sent}⟦deadbeef⟧")).unwrap_err();
        assert_eq!(err.code, "translation_invalid");
    }

    #[test]
    fn only_typed_answers_to_a_paired_ask_user_question_are_translated() {
        let call = tool_call(
            "AskUserQuestion",
            r#"{"questions":[{"question":"方案","options":[{"label":"一"},{"label":"二"}]},{"question":"备注"}]}"#,
        );
        let items = [
            call,
            tool_result(r#"{"answers":{"方案":"一, 二","备注":"继续"}}"#),
        ];
        let Outcome::Translated { items, sent, .. } =
            run(&items, Mode::ZhEn, |text| text.replace("继续", "Continue")).unwrap()
        else {
            panic!("the typed answer must be translated");
        };
        assert_eq!(sent, "继续");
        assert_eq!(items.len(), 2);
        assert_eq!(
            tool_result_content(&items[1]),
            r#"{"answers":{"方案":"一, 二","备注":"Continue"}}"#
        );
        let call = tool_call("AskUserQuestion", r#"{"questions":[{"question":"备注"}]}"#);
        let items = [call, tool_result(r#"{"response":"继续"}"#)];
        let Outcome::Translated { items, sent, .. } =
            run(&items, Mode::ZhEn, |text| text.replace("继续", "Continue")).unwrap()
        else {
            panic!("the typed answer must be translated");
        };
        assert_eq!(sent, "继续");
        assert_eq!(tool_result_content(&items[1]), r#"{"response":"Continue"}"#);
        let other = tool_call(
            "Read",
            r#"{"questions":[{"question":"方案","options":[{"label":"一"}]}]}"#,
        );
        assert_eq!(
            run(
                &[other, tool_result(r#"{"answers":{"方案":"一"}}"#)],
                Mode::ZhEn,
                no_call
            )
            .unwrap(),
            Outcome::Skipped(Skip::ToolResult)
        );
    }

    fn tool_result_content(item: &FlatItem) -> &str {
        let FlatBlock::ToolResult { output_text, .. } = &item.block else {
            panic!("a tool result");
        };
        output_text
    }

    #[test]
    fn a_new_marker_id_is_drawn_per_request() {
        let items = conversation(vec![FlatItem::user_text(2, "继续 `foo`")]);
        let opts = Options {
            mode: Mode::ZhEn,
            answers: false,
            split: false,
            redaction: None,
        };
        let (Current::Prompt(first), Current::Prompt(second)) = (
            prepare(&items, &opts).unwrap(),
            prepare(&items, &opts).unwrap(),
        ) else {
            panic!("a prompt");
        };
        assert_ne!(first.text, second.text);
        assert_eq!(protect::without_markers(&first.text), string::w("继续 "));
        let sent = string::lossy(&first.text);
        let answer = string::w(&sent.replace("继续", "Continue"));
        let (restored, numbers) = first.restore(&answer, Validator::V2).unwrap();
        assert_eq!(restored.texts, vec![(2, string::w("Continue `foo`"))]);
        assert!(numbers.legacy && numbers.candidate);
    }

    #[test]
    fn the_language_rules_follow_the_mode() {
        let english = conversation(vec![FlatItem::user_text(2, "check the runtime")]);
        assert_eq!(
            run(&english, Mode::ZhEn, no_call).unwrap(),
            Outcome::Skipped(Skip::English)
        );
        assert_eq!(
            run(&english, Mode::S2t, no_call).unwrap(),
            Outcome::Skipped(Skip::English)
        );
        let chinese = conversation(vec![FlatItem::user_text(2, "继续 继续 继续")]);
        assert_eq!(
            run(&chinese, Mode::EnZh, no_call).unwrap(),
            Outcome::Skipped(Skip::Unchanged)
        );
        let Outcome::Translated { items, .. } =
            run(&english, Mode::EnZh, |_| "检查运行时".to_owned()).unwrap()
        else {
            panic!("the English prompt must be translated");
        };
        assert_eq!(user_text(&items[2]), "检查运行时");
        let turn = |text: &str| conversation(vec![FlatItem::user_text(2, text)]);
        let (source, converted) = ("软件信息内存运行时", "軟體資訊記憶體執行階段");
        let Outcome::Translated { items, sent, .. } =
            run(&turn(source), Mode::S2t, |_| converted.to_owned()).unwrap()
        else {
            panic!("the prompt must be converted");
        };
        assert_eq!(sent, source);
        assert_eq!(user_text(&items[2]), converted);
        let Outcome::Translated { items, .. } =
            run(&turn(converted), Mode::T2s, |_| source.to_owned()).unwrap()
        else {
            panic!("the prompt must be converted");
        };
        assert_eq!(user_text(&items[2]), source);
    }
}
