//! The current user turn: what to translate, how to recognise a bad translation, and how to put a
//! good one back.
//!
//! Ported from upstream PR #4058 `current-prompt.mjs` (`preparePrompt`, `restore`, `typedAnswers`).
//! The Node gateway walked Claude message JSON; the same rules run here over the flat IR items of
//! `NormalizedFlatRequest`, so every inbound protocol shares one implementation. A "message" is a
//! run of consecutive items with the same role, a text block is a `FlatBlock::Text` item without a
//! signature, and the answer a human typed into `AskUserQuestion` is the JSON body of the tool
//! result that follows the call.
//!
//! Never search earlier turns: only the new request is translated, so history, code and literals
//! stay byte-exact and the prompt-cache prefix is untouched.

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

/// Every candidate together.
const MAX_INPUT: usize = 256_000;
/// One provider request when the caller does not split.
const MAX_UNSPLIT: usize = 64_000;
/// A tool result body longer than this is not inspected as an answer.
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
static ZH_NEGATION: Re = Re::new(r"[不禁勿未没无别否]", "");
pub(crate) static ZH_PROHIBITION: Re = Re::new(r"不要|禁止|不得|不许|勿|不能|不可|不允许", "");
pub(crate) static EN_PROHIBITION: Re = Re::new(
    r"\b(?:not|never|avoid|without|forbid(?:den)?|prohibited|mustn['’]t|don['’]t|cannot|can['’]t|no)\b",
    "i",
);
static ARROW_LINE: Re = Re::new(r"\n\s*→", "");
static DECIMAL: Re = Re::new(r"^[+-]?\d+(?:[.,]\d+)+$", "");

fn separator() -> &'static JsString {
    static CELL: OnceLock<JsString> = OnceLock::new();
    CELL.get_or_init(|| string::w("⟦⟧"))
}

/// A message: a run of consecutive items with the same role.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Run {
    /// Index of the first item.
    pub start: usize,
    /// Index one past the last item.
    pub end: usize,
    pub role: FlatRole,
}

/// The trailing message.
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

/// The message right before `run`.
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

/// Why the current turn needs no translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// The turn only continues a tool loop.
    ToolResult,
    /// There is no new human text (empty, or the request does not end with a user turn).
    NoInput,
    /// The new text is all ASCII with English letters in it: nothing to translate.
    English,
    /// Nothing written in the source language.
    Unchanged,
}

impl Skip {
    /// The name the request log and the statistics use.
    pub const fn as_str(self) -> &'static str {
        match self {
            Skip::ToolResult => "tool_result",
            Skip::NoInput => "no_input",
            Skip::English => "english",
            Skip::Unchanged => "unchanged",
        }
    }
}

/// How strictly a translation's numbers are checked. `Shadow` enforces the digit run and also
/// computes the quantity comparison, so an operator can see what `V2` would have rejected.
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

/// What the number checks saw, for the request log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Numbers {
    /// Every digit run survived (the rule `Legacy` and `Shadow` enforce).
    pub legacy: bool,
    /// Every quantity survived value, range, sign, unit and bound (the rule `V2` enforces).
    pub candidate: bool,
    pub count: usize,
    pub reason: Option<&'static str>,
    pub block: Option<usize>,
    pub span: Option<usize>,
    pub index: usize,
    pub legacy_block: Option<usize>,
}

/// A translation a human typed into `AskUserQuestion`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// Index of the tool result item.
    pub item: usize,
    /// `result.response` rather than `result.answers[key]`.
    pub response: bool,
    pub key: JsString,
    pub value: JsString,
}

/// A translation put back into its slots.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Restored {
    /// `(item index, translated text)` of every text block.
    pub texts: Vec<(usize, JsString)>,
    pub answers: Vec<Answer>,
}

pub struct Options<'a> {
    pub mode: Mode,
    /// Inspect tool results for typed `AskUserQuestion` answers.
    pub answers: bool,
    /// The caller splits long text itself; lift the single-request size limit.
    pub split: bool,
    /// The slot's redaction boundary: rejects text the deployment's redactor would mask. The
    /// check runs per candidate block, on the pre-mask originals — masking first could hide
    /// the very shapes the redactor looks for (a protected span swallowing half an email or
    /// key). Any hit stops the whole turn.
    pub redaction: Option<&'a (dyn Fn(&str) -> bool + Send + Sync)>,
}

/// An answer before translation.
pub(crate) struct TypedAnswer {
    pub(crate) item: usize,
    pub(crate) response: bool,
    pub(crate) key: JsString,
    pub(crate) value: JsString,
    /// The whole `output_text` the answer was extracted from. The redaction boundary
    /// judges it too: the deployed rules see the full tool result (review 3.1).
    pub(crate) result_text: String,
}

enum Slot {
    Text { item: usize },
    Answer { ordinal: usize },
}

/// The current turn, masked and ready to translate.
pub struct Prepared {
    mode: Mode,
    typed: Vec<TypedAnswer>,
    /// Where each input goes back, in translation order: the text blocks first, then the answers.
    slots: Vec<Slot>,
    inputs: Vec<JsString>,
    /// Protected spans; a stored span never contains a marker.
    saved: Vec<JsString>,
    marker: Regex,
    boundary: JsString,
    originals: Vec<JsString>,
    /// The text for the provider: the inputs joined by the block boundary.
    pub text: JsString,
}

/// `preparePrompt`: the current turn, or why it needs no translation.
pub enum Current {
    Skip(Skip),
    Prompt(Prepared),
}

/// `randomBytes(5).toString('hex')`: ten hex characters no earlier request used.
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

/// A text block the gateway may rewrite: no signature, no read-only asset, no system context.
/// `<system-reminder>` blocks (with or without an id) are machine envelopes, not user input —
/// their text never goes to the provider.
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

/// `typedAnswers(body)`: only an explicit JSON answer paired with the `AskUserQuestion` call right
/// before it. Never guess from a localised transcript or translate another tool's output.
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
                // A chosen option, or a comma-joined list of them, is not free text.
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

/// `keep`: store the span with its inner markers expanded and return the marker standing in for it.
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

/// `preparePrompt`: mask what must survive and select the translatable parts of the current turn.
pub fn prepare(items: &[FlatItem], opts: &Options) -> Result<Current, TranslationError> {
    prepare_except(items, opts, &[])
}

/// [`prepare`], leaving out the items in `done`: they already carry their translation.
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
    // The redaction boundary sees each block's pre-mask original: any hit stops the whole
    // turn. Checking the masked, joined text instead would let a protected span that
    // swallowed part of an email or key hide the remainder from the redactor's rules.
    // A typed answer is judged on its own text *and* on the whole `output_text` it was
    // extracted from: the deployed rules see the full tool result (review 3.1), so a rule
    // like a keyed secret inside `{"answers":{…}}` stops the turn here too.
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
        // A prompt that is one quoted span wants its content translated: keep the quote translatable.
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
            Mode::S2t | Mode::T2s => protect::has_han(&prose),
        };
        if !in_source_language {
            continue;
        }
        // The block really is about to leave (it passed every skip rule and its masked
        // form goes into `prepared.inputs`): what `mask_text` left outside the markers —
        // the translatable prose itself — is the envelope check's subject. Any reminder
        // tag standing there is a broken half: masking it whole is impossible, so the
        // turn stays home. Judging exactly this text keeps the check in step with
        // `mask_text` for every input shape (review 6.1); the markers never carry one.
        // A closing tag whose stem the path rule took as a literal lives in `saved` —
        // the check reads the saved spans for that stem too (review #4905).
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

    /// Every marker of `text`, in order.
    fn markers(&self, text: &[u16]) -> JsString {
        let mut out = Vec::new();
        for m in self.marker.iter(text) {
            out.extend_from_slice(m.text(text));
        }
        out
    }

    /// The quantity comparison must not let a number move across a protected span: a marker that
    /// stands for a decimal literal is put back, every other marker becomes a separator.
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

    /// `restore`: check the provider's answer and put it back into the turn's slots. Nothing is
    /// written until every part passed.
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
                Mode::S2t | Mode::T2s => true,
            };
            if !in_target_language {
                return Err(TranslationError::invalid("translation_language"));
            }
            let negation_dropped = match self.mode {
                Mode::EnZh => EN_NEGATION.test(before) && !ZH_NEGATION.test(&plain),
                Mode::ZhEn => ZH_PROHIBITION.test(before) && !EN_PROHIBITION.test(&plain),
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
                        // Fail back to the original if the provider generated an extra copy.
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
        // `三` may come back as `3`: a digit the source spells out is not a changed number.
        if validator != Validator::V2 && !accounted {
            return Err(TranslationError::invalid(
                numbers.reason.unwrap_or("translation_number_format"),
            ));
        }
        Ok((restored, numbers))
    }
}

impl Restored {
    /// Write the translation into the request items.
    pub fn apply(&self, items: &mut [FlatItem]) {
        for (index, text) in &self.texts {
            if let Some(FlatBlock::Text { text: slot, .. }) =
                items.get_mut(*index).map(|it| &mut it.block)
            {
                *slot = string::lossy(text);
            }
        }
        // The answers of one tool result share a result object: write them all back, then
        // serialise once.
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

    /// The conversation of #4058's `msg(content)`: a history turn, a reply, then the current turn.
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

    /// `prepare`, answer with `reply(sent)`, `restore`, apply.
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
        // #4058 "only the new request reaches DeepSeek; history, code and literals stay exact".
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
        // #4058 "no translation for continuations, commands, english, empty or code-only inputs".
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
        // #4058 `loop(prompt)` and the tool-result case of the test above.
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
        // #4058 "mixed blocks in one call, including the user text after system reminders".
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
        // A parsed `<system-reminder id="...">` block (the wire parser marks it
        // `is_system_context = true`) is an envelope, not user input: never translated,
        // never sent. Real CC shape — the closing tag pairs the same hex id.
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
        // `sent` is what left for the provider: the reminder text is absent, the user text is.
        assert!(
            !sent.contains("不要外发"),
            "the reminder text leaked into {sent:?}"
        );
        assert_eq!(sent, "优化");
    }

    #[test]
    fn an_id_reminder_wedged_into_the_middle_of_user_text_stays_home() {
        // The wire parser only splits *leading* reminders; one can sit in the middle or tail
        // of the user's own text. `protect::mask` keeps the whole envelope (both tags carry
        // the pairing id), so its inner text never reaches the provider (review 2.3).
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
        // The envelope survives untouched around the translated prose.
        assert!(text.contains(r#"<system-reminder id="abcd0123ef567890">"#));
        assert!(text.contains("内部上下文"));
        assert!(text.contains("Please continue to optimize"));
        assert!(text.contains("Start now"));
    }

    #[test]
    fn a_typed_answer_is_judged_with_its_whole_tool_result() {
        // Review 3.1: the deployed rules see the full `output_text`, not only the extracted
        // answer — a custom word rule keyed like `{"answers":{"客户":"星河公司"}}` hits the
        // whole result while the bare answer does not. Any hit keeps the whole turn home.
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
        // A rule shaped like the review's example: only the *whole* result carries the
        // keyed secret `客户":"星河公司`; the bare answer value `星河公司` does not.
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
        // Review 3.4: an opening tag whose id-paired close never comes, or a stray close,
        // cannot be masked whole — the block it sits in is not translated at all.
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
        // A stray closing tag is *not* a path (review #4905: the path rule no longer takes
        // `</system-reminder…>` whole): it stays visible in the outgoing prose, the check
        // catches it, and the turn stays home — the text before it may be the reminder's
        // inner content.
        let stray_close = "继续优化</system-reminder id=\"abcd0123ef567890\">收尾";
        let err = run(
            &conversation(vec![FlatItem::user_text(2, stray_close)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        // The review's nested-reminder shape: `ENVELOPE` stops at the inner close, so the
        // text between the closes ("内部规则") lands in the outgoing prose. The stray outer
        // close is now visible there too — the whole turn stays home instead of leaking the
        // reminder's inner content to the provider.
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
        // Review #4905 round 2: a *path* merely named after the tag stays a protected
        // literal — the exclusions only keep real closing tags visible.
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
        // A closing tag right after a URL is not part of the URL: it stays visible and
        // the turn stays home.
        let url_then_close = "参考 https://example.com/a</system-reminder>后续说明";
        let err = run(
            &conversation(vec![FlatItem::user_text(2, url_then_close)]),
            Mode::ZhEn,
            no_call,
        )
        .unwrap_err();
        assert_eq!(err.code, "translation_envelope");
        // A turn that mentions the tag without needing translation (review 4.2): an
        // English question, or the tag only inside code, is never rejected.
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
        // A well-formed envelope around prose still translates the prose around it.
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
        // #4058 "invalid, skipped, echoed, truncated and damaged responses fail closed" (the
        // provider-level cases are engine tests).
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
        // #4058 "reject dropped prohibitions and malformed markers".
        let items = conversation(vec![FlatItem::user_text(2, "不要删除记录")]);
        let err = run(&items, Mode::ZhEn, |_| "Delete the records".to_owned()).unwrap_err();
        assert_eq!(err.reason, "translation_negation");
        let items = conversation(vec![FlatItem::user_text(2, "继续 /tmp/example")]);
        let err = run(&items, Mode::ZhEn, |sent| format!("{sent}⟦deadbeef⟧")).unwrap_err();
        assert_eq!(err.code, "translation_invalid");
    }

    #[test]
    fn only_typed_answers_to_a_paired_ask_user_question_are_translated() {
        // #4058 "only typed answers to an explicitly paired AskUserQuestion are eligible".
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
        // The free-text answer of a single open question.
        let call = tool_call("AskUserQuestion", r#"{"questions":[{"question":"备注"}]}"#);
        let items = [call, tool_result(r#"{"response":"继续"}"#)];
        let Outcome::Translated { items, sent, .. } =
            run(&items, Mode::ZhEn, |text| text.replace("继续", "Continue")).unwrap()
        else {
            panic!("the typed answer must be translated");
        };
        assert_eq!(sent, "继续");
        assert_eq!(tool_result_content(&items[1]), r#"{"response":"Continue"}"#);
        // Another tool's output is never translated, chosen options are not free text.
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
        // The provider echoes the markers and translates the prose around them.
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
