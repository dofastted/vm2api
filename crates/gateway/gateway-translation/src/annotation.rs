//! Bilingual transcript annotations, ported line by line from upstream PR #4058
//! (`src/lib/translation/annotation.mjs`): the pure-string part `MAX_PAYLOAD`, `HEADER`, `digest`,
//! `clean`, `segment` and `strip`, plus the message navigation built on top of it
//! (`stripAssistant`, `slots`, `binding`, `replaceUser`, `project`, `echoText`, `lastPromptForeign`),
//! mapped onto the gateway's flat IR items.
//!
//! The client stores every assistant text block byte-for-byte and resends it.
//! vm2api therefore keeps the Chinese a human reads inside the transcript and
//! projects the English Claude produced back out on the next request, with no
//! server-side state:
//!
//!   segment = "\n\n〔vm2api:<kind>:<len>:<sum>[:<src>]〕" + payload
//!
//! <len> is the payload length in UTF-16 code units, <sum> binds kind, src and
//! payload, and <src> (echo only) is the digest of the original user text the
//! English replaces. A segment is removed only when every field verifies, so
//! removal restores the exact original bytes. Anything else passes through.
//!
//! The Node gateway walked Claude message JSON; here a "message" is a run of consecutive
//! items with the same role (like [`crate::prompt`]), a text block is a `FlatBlock::Text`
//! item without a signature, and a `ToolCall`+`ToolResult` pair maps to the `AskUserQuestion`
//! answer slots of #4058's `typedAnswers`.

use gateway_ir::{FlatBlock, FlatItem, FlatRole};
use vm2_jscompat::number::string_to_number;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    self, JsString, concat, contains, eq_str, join, sha256_hex, slice, split_str, starts_with, w,
};

pub const MAX_PAYLOAD: usize = 256_000;

static HEADER: Re = Re::new(
    r"\n\n〔vm2api:(en|zh):(\d{1,6}):([0-9a-f]{12})(?::([0-9a-f]{12}))?〕",
    "g",
);

const COLON: u16 = b':' as u16;
const NEWLINE: u16 = b'\n' as u16;

/// The `kind` field of a segment: `En` (`'en'`) is an echoed English block, `Zh` (`'zh'`) the
/// display copy a human reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    En,
    Zh,
}

impl SegmentKind {
    /// The `${kind}` of the header.
    fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh",
        }
    }
}

/// An echoed English block: the digest of the user text it replaces, and the English.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Echo {
    pub src: JsString,
    pub text: JsString,
}

/// What [`strip`] returns: the original text, the number of segments removed and their echoes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stripped {
    pub text: JsString,
    pub found: usize,
    pub echoes: Vec<Echo>,
}

/// `createHash('sha256').update(text).digest('hex').slice(0, 12)`.
pub fn digest(text: &[u16]) -> String {
    sha256_hex(text)[..12].to_string()
}

/// `digest(`${kind}:${src}:${payload}`)`.
fn checksum(kind: &[u16], src: &[u16], payload: &[u16]) -> String {
    let mut text = JsString::with_capacity(kind.len() + src.len() + payload.len() + 2);
    text.extend_from_slice(kind);
    text.push(COLON);
    text.extend_from_slice(src);
    text.push(COLON);
    text.extend_from_slice(payload);
    digest(&text)
}

/// A header inside a payload would still be skipped by length, but keep the
/// visible text unambiguous for humans and other tools.
///
/// `String(text).replaceAll('〔vm2api:', '〔vm2api ')`.
pub fn clean(text: &[u16]) -> JsString {
    join(&split_str(text, &w("〔vm2api:")), &w("〔vm2api "))
}

/// Append a Rust string to a JS string.
fn push_str(out: &mut JsString, s: &str) {
    out.extend(s.encode_utf16());
}

/// `segment(kind, text, src = '')`: `text` wrapped in a verified segment, or `''` when the payload
/// would exceed [`MAX_PAYLOAD`]. An empty `src` omits the `<src>` field.
pub fn segment(kind: SegmentKind, text: &[u16], src: &[u16]) -> JsString {
    let payload = concat(&[&[NEWLINE], &clean(text)]); // '\n' + clean(text)
    if payload.len() > MAX_PAYLOAD {
        return Vec::new();
    }
    // `\n\n〔vm2api:${kind}:${payload.length}:${checksum}${src ? ':' + src : ''}〕${payload}`
    let kind = w(kind.as_str());
    let mut out = w("\n\n〔vm2api:");
    out.extend_from_slice(&kind);
    push_str(&mut out, ":");
    push_str(&mut out, &payload.len().to_string());
    push_str(&mut out, ":");
    push_str(&mut out, &checksum(&kind, src, &payload));
    if !src.is_empty() {
        push_str(&mut out, ":");
        out.extend_from_slice(src);
    }
    push_str(&mut out, "〕");
    out.extend_from_slice(&payload);
    out
}

/// Remove verified segments. Returns the original text and any echoed English.
pub fn strip(text: &[u16]) -> Stripped {
    // `typeof text !== 'string'` has no counterpart: `text` is always a JS string here.
    if !contains(text, &w("〔vm2api:")) {
        return untouched(text);
    }
    let mut out: Vec<&[u16]> = Vec::new();
    let mut echoes = Vec::new();
    let mut found = 0;
    let mut from = 0;
    // HEADER.lastIndex = 0. `exec_at(text, last_index)` is `HEADER.exec(text)` with that
    // `lastIndex`, and the loop advances it exactly where the source does.
    let mut last_index = 0;
    while let Some(m) = HEADER.exec_at(text, last_index) {
        // const [header, kind, len, sum, src = ''] = m
        let header = m.text(text);
        let kind = m.get(text, 1).unwrap_or(&[]);
        let len = m.get(text, 2).unwrap_or(&[]);
        let sum = m.get(text, 3).unwrap_or(&[]);
        let src = m.get(text, 4).unwrap_or(&[]);
        let start = m.start() + header.len();
        // `Number(len)` of a `\d{1,6}` group: an exact non-negative integer.
        let end = start + string_to_number(len) as usize;
        let payload = slice(text, start as i64, Some(end as i64));
        if end > text.len()
            || !eq_str(sum, &checksum(kind, src, payload))
            || (eq_str(kind, "en") && (src.is_empty() || m.start() != from))
            || (eq_str(kind, "zh")
                && if src.is_empty() {
                    end != text.len()
                } else {
                    // OpenAI Chat 把回显和各文本块拼成一个字符串，`src` 只绑定上一段之后的正文。
                    !eq_str(src, &digest(&text[from..m.start()]))
                })
            || !starts_with(payload, &[NEWLINE])
        {
            last_index = m.start() + 1; // HEADER.lastIndex = m.index + 1
            continue;
        }
        out.push(slice(text, from as i64, Some(m.start() as i64)));
        if eq_str(kind, "en") {
            echoes.push(Echo {
                src: src.to_vec(),
                text: slice(payload, 1, None).to_vec(), // payload.slice(1)
            });
        }
        found += 1;
        from = end;
        last_index = end; // HEADER.lastIndex = end
    }
    if found == 0 {
        return untouched(text);
    }
    out.push(slice(text, from as i64, None));
    Stripped {
        text: concat(&out),
        found,
        echoes,
    }
}

/// `{ text, found: 0, echoes: [] }`: the input passed through.
fn untouched(text: &[u16]) -> Stripped {
    Stripped {
        text: text.to_vec(),
        found: 0,
        echoes: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Message navigation (`stripAssistant` … `lastPromptForeign`), on flat IR items.
// ---------------------------------------------------------------------------

/// `digest(JSON.stringify([slot.path, slot.value]))`: a text slot's address in a turn,
/// binding the position of the block to its value. The Node path arrays become stable
/// `(kind, index[, tool_id, is_result, key])` tuples; `text` slots have two fields,
/// `answer` slots five, exactly like the originals.
/// `binding = digest(JSON.stringify([slot.path, slot.value]))`: the address of a slot in a
/// turn. The JS path arrays become stable JSON: `['text', i]` and the five-field answer
/// path; the value is JSON-encoded as the string it is (a `TypedAnswer`'s value is the
/// answer text, like #4058's `typedAnswers` values).
fn binding(path: &SlotPath, value: &[u16]) -> String {
    // `JSON.stringify([slot.path, slot.value])` — built with a real serialiser so every
    // quote, newline or control code in the value escapes exactly like the original.
    let value = string::lossy(value);
    let path_json = match path {
        SlotPath::Text { index } => serde_json::json!(["text", index]),
        // `['answer', a.index, content[a.index].tool_use_id, a.field === a.result, a.key]`
        SlotPath::Answer {
            index,
            tool_id,
            is_result,
            key,
        } => serde_json::json!(["answer", index, tool_id, is_result, key]),
    };
    digest(&w(&serde_json::json!([path_json, value]).to_string()))
}

/// A slot of [`strip_assistant`]'s message: the text of one block, or a typed answer.
#[derive(Clone, Debug, PartialEq, Eq)]
enum SlotPath {
    Text {
        index: usize,
    },
    Answer {
        index: usize,
        tool_id: String,
        is_result: bool,
        key: String,
    },
}

#[derive(Clone, Debug)]
struct Slot {
    path: SlotPath,
    value: JsString,
    answer: Option<TypedAnswerRef>,
}

/// `slots(message, previous)` over flat items: every text block and every typed
/// `AskUserQuestion` answer in the run, in content order.
fn slots(items: &[FlatItem], start: usize, end: usize, prev: (usize, usize)) -> Vec<Slot> {
    let mut list = Vec::new();
    for (i, item) in items[start..end].iter().enumerate() {
        match &item.block {
            FlatBlock::Text {
                text, signature, ..
            } if signature.is_none() => {
                list.push(Slot {
                    path: SlotPath::Text { index: i },
                    value: w(text),
                    answer: None,
                });
            }
            _ => {}
        }
    }
    // The typed answers of `typedAnswers({ messages: [previous, message] })`: #4058 looks
    // at the last run of the two-message body. Reuse the prompt side's extractor — it
    // pairs by `call_id`, matches the question definitions and never treats a chosen
    // option as free text — over the two runs spliced together.
    let (p_start, p_end) = prev;
    let mut body: Vec<FlatItem> = items[p_start..p_end].to_vec();
    body.extend_from_slice(&items[start..end]);
    let offset = body.len() - (end - start);
    for a in crate::prompt::typed_answers(&body) {
        list.push(Slot {
            path: SlotPath::Answer {
                index: a.item.saturating_sub(offset),
                tool_id: String::new(),
                is_result: a.response,
                key: string::lossy(&a.key),
            },
            value: a.value.clone(),
            answer: Some(TypedAnswerRef {}),
        });
    }
    list
}

/// Marks a slot as a typed answer inside [`slots`]; the rewritten `ToolResult` body is
/// written back by [`replace_user`] from the slot's path alone.
#[derive(Clone, Copy, Debug)]
struct TypedAnswerRef {}

/// Chat 可把整轮拼成一个字符串；分块客户端还需把独立末段与之前实际展示的正文一起校验。
fn matches_whole_answer_tail(content: &[FlatItem], tail: &[u16]) -> bool {
    let mut shown = JsString::new();
    for prior in content {
        if let FlatBlock::Text { text, .. } = &prior.block {
            push_str(&mut shown, text);
        }
    }
    let n = shown.len();
    shown.extend_from_slice(tail);
    let whole = strip(&shown);
    // Responses 可把末块正文与译文合并在同一个字符串里：校验后只剥译文，正文前缀保留。
    whole.found == 1
        && whole.echoes.is_empty()
        && whole.text.len() >= n
        && whole.text[..n] == shown[..n]
}

/// 剥离后要保留的正文前缀长度（UTF-16 码元数）；`matches_whole_answer_tail` 为真时使用。
fn whole_answer_keep(content: &[FlatItem], tail: &[u16]) -> usize {
    let mut shown = JsString::new();
    for prior in content {
        if let FlatBlock::Text { text, .. } = &prior.block {
            push_str(&mut shown, text);
        }
    }
    let mut joined = shown.clone();
    joined.extend_from_slice(tail);
    strip(&joined).text.len() - shown.len()
}

/// `stripAssistant(message)`: remove verified segments from a text-block run. Returns the
/// rewritten run and any echoed English. The IR has no string `content`; string and array
/// forms share this path.
fn strip_assistant(
    items: &[FlatItem],
    start: usize,
    end: usize,
) -> Option<(Vec<FlatItem>, Stripped)> {
    let mut found = 0;
    let mut echoes = Vec::new();
    let mut content: Vec<FlatItem> = Vec::new();
    let mut first_echo: Option<JsString> = None;
    for item in &items[start..end] {
        let FlatBlock::Text {
            text, signature, ..
        } = &item.block
        else {
            content.push(item.clone());
            continue;
        };
        if signature.is_some() {
            content.push(item.clone());
            continue;
        }
        let units = w(text);
        // An exact duplicate immediately after a verified display block is redundant.
        let is_duplicate = match &first_echo {
            Some(echo) => eq_str(echo, text),
            None => false,
        };
        if content.is_empty() && is_duplicate {
            found += 1;
            continue;
        }
        let mut r = strip(&units);
        if r.found == 0
            && content.len() + 1 == end - start
            && content
                .last()
                .is_some_and(|prior| matches!(&prior.block, FlatBlock::Text { .. }))
            && text.contains("\n\n〔vm2api:zh:")
            && matches_whole_answer_tail(&content, &units)
        {
            let keep = whole_answer_keep(&content, &units);
            if units.len() < keep {
                continue;
            }
            let rest: Vec<u16> = units[..keep].to_vec();
            r = Stripped {
                text: rest,
                found: 1,
                echoes: Vec::new(),
            };
        }
        if r.found == 0 || (!r.echoes.is_empty() && (!content.is_empty() || found > 0)) {
            content.push(item.clone());
            continue;
        }
        if !r.echoes.is_empty() {
            first_echo = Some(units.clone());
        }
        found += r.found;
        echoes.extend(r.echoes);
        // An injected echo block disappears; the flat-item interface cannot shorten the
        // array, so the block keeps its place as an empty text item (#4058 deletes it from
        // the message content — on the wire an empty text block is the same silence). A
        // display segment leaves the original text behind.
        let text = if r.text.is_empty() {
            JsString::new()
        } else {
            r.text.clone()
        };
        content.push(FlatItem {
            block: FlatBlock::text(string::lossy(&text)),
            ..item.clone()
        });
    }
    if found == 0 || content.is_empty() {
        return None;
    }
    Some((
        content,
        Stripped {
            text: Vec::new(),
            found,
            echoes,
        },
    ))
}

/// `project(body)`: project the transcript onto the language Claude worked in — strip
/// annotations from assistant turns, and replace each user text whose digest matches an
/// echo in the immediately following assistant turn. Returns the rewritten items, or `None`
/// when nothing verified.
pub fn project(items: &[FlatItem]) -> Option<(Vec<FlatItem>, usize, usize)> {
    // `JSON.stringify(messages).includes('〔vm2api:')` — a cheap gate over the whole transcript.
    if !items.iter().any(|it| match &it.block {
        FlatBlock::Text { text, .. } => text.contains("〔vm2api:"),
        _ => false,
    }) {
        return None;
    }
    let mut next: Vec<FlatItem> = items.to_vec();
    let mut segments = 0;
    let mut prompts = 0;
    let mut i = 0;
    while i < next.len() {
        if next[i].role != FlatRole::Assistant {
            i += 1;
            continue;
        }
        let start = i;
        let end = next[i..]
            .iter()
            .position(|it| it.role != next[start].role)
            .map_or(next.len(), |off| start + off);
        let Some((content, r)) = strip_assistant(&next, start, end) else {
            i = end;
            continue;
        };
        // `replaceUser(prev, r.echoes, next[i-2])`: the user turn keeps its length (only
        // block text changes), so both rewrites are in-place and the indexes hold.
        if !r.echoes.is_empty() {
            let (p_start, p_end) = run_bounds(&next, start.saturating_sub(1));
            if p_start < p_end && next[p_start].role == FlatRole::User {
                let (pp_start, pp_end) = run_bounds(&next, p_start.saturating_sub(1));
                if let Some((message, replaced)) =
                    replace_user(&next, p_start, p_end, (pp_start, pp_end), &r.echoes)
                {
                    // The rewrite keeps the run's item count; write blocks in place.
                    if message.len() == p_end - p_start {
                        for (item, rewritten) in next[p_start..p_end].iter_mut().zip(message) {
                            item.block = rewritten.block;
                        }
                        prompts += replaced;
                    }
                }
            }
        }
        // The assistant run keeps its length too (an echo block stays as an empty text
        // item), so this too is an in-place block swap.
        if content.len() == end - start {
            for (item, rewritten) in next[start..end].iter_mut().zip(content) {
                item.block = rewritten.block;
            }
        }
        segments += r.found;
        i = end;
    }
    Some((next, segments, prompts))
}

/// The bounds of the run `at` sits in.
fn run_bounds(items: &[FlatItem], at: usize) -> (usize, usize) {
    if at >= items.len() {
        return (0, 0);
    }
    let role = items[at].role;
    let start = items[..=at]
        .iter()
        .rposition(|it| it.role != role)
        .map_or(0, |i| i + 1);
    let end = items[at..]
        .iter()
        .position(|it| it.role != role)
        .map_or(items.len(), |off| at + off);
    (start, end)
}

/// `replaceUser(message, echoes, previous)`: put the echoed English back into the user turn
/// it replaced. Returns the rewritten run and how many slots were replaced.
fn replace_user(
    items: &[FlatItem],
    start: usize,
    end: usize,
    prev: (usize, usize),
    echoes: &[Echo],
) -> Option<(Vec<FlatItem>, usize)> {
    let fields = slots(items, start, end, prev);
    let mut by_source: std::collections::HashMap<String, Option<JsString>> =
        std::collections::HashMap::new();
    for e in echoes {
        by_source
            .entry(string::lossy(&e.src))
            .and_modify(|v| *v = None)
            .or_insert(Some(e.text.clone()));
    }
    let mut legacy = std::collections::HashSet::new();
    let mut ambiguous = std::collections::HashSet::new();
    for slot in &fields {
        let key = digest(&slot.value);
        if !legacy.insert(key.clone()) {
            ambiguous.insert(key);
        }
    }
    let mut content: Vec<FlatItem> = items[start..end].to_vec();
    let mut replaced = 0;
    for slot in &fields {
        // `bySource.get(binding(slot)) ?? (!answer && !ambiguous.has(old) && bySource.get(old))`
        let old = digest(&slot.value);
        let text = by_source
            .get(&binding(&slot.path, &slot.value))
            .and_then(|v| v.clone())
            .or_else(|| {
                (!slot.answer.is_some())
                    .then(|| {
                        by_source
                            .get(&old)
                            .filter(|_| !ambiguous.contains(&old))
                            .and_then(|v| v.clone())
                    })
                    .flatten()
            });
        let Some(text) = text else { continue };
        let index = match &slot.path {
            SlotPath::Text { index } => Some(*index),
            SlotPath::Answer { index, .. } => Some(*index),
        };
        let Some(item) = index.and_then(|i| content.get_mut(i)) else {
            continue;
        };
        if slot.answer.is_some() {
            // `answer.field[answer.key] = text` then `JSON.stringify(answer.result)`: the
            // answer slot replaces one field of the result object, never the whole body.
            if let FlatBlock::ToolResult { output_text, .. } = &mut item.block
                && let Ok(vm2_jscompat::json::Value::Object(mut result)) =
                    vm2_jscompat::json::parse(output_text)
            {
                let key = match &slot.path {
                    SlotPath::Answer { key, .. } => w(key),
                    _ => JsString::new(),
                };
                result.set_units(key.clone(), vm2_jscompat::json::Value::String(text));
                *output_text = string::lossy(&vm2_jscompat::json::stringify(
                    &vm2_jscompat::json::Value::Object(result),
                ));
            }
        } else {
            item.block = FlatBlock::text(string::lossy(&text));
        }
        replaced += 1;
    }
    (replaced > 0).then_some((content, replaced))
}

/// `echoText(before, after)`: the echo block for the translated current prompt — one
/// segment per text block that translation changed, keyed by the digest of the original.
pub fn echo_text(before: &[FlatItem], after: &[FlatItem]) -> JsString {
    // `before?.messages?.at(-1)` / `after?.messages?.at(-1)` — the trailing user turn of each.
    let run = |items: &[FlatItem]| -> Option<(usize, usize)> {
        let last = items.last()?;
        if last.role != FlatRole::User {
            return None;
        }
        Some(run_bounds(items, items.len() - 1))
    };
    let Some((a_start, a_end)) = run(before) else {
        return JsString::new();
    };
    let Some((b_start, b_end)) = run(after) else {
        return JsString::new();
    };
    // `before.messages.at(-2)` — the run before the trailing user turn.
    let (p_start, p_end) = run_bounds(before, a_start.saturating_sub(1));
    let from = slots(before, a_start, a_end, (p_start, p_end));
    let to = slots(after, b_start, b_end, (p_start, p_end));
    if from.len() != to.len() {
        return JsString::new();
    }
    let mut out = JsString::new();
    for (slot, to_slot) in from.iter().zip(&to) {
        // #4058 compares the path only (`JSON.stringify(slot.path) === JSON.stringify(to[i].path)`)
        // and requires the value to have changed; the echo is keyed by the binding of the
        // *original* (Chinese) slot, so the next request finds the English by that address.
        let changed = slot.value != to_slot.value && slot.path == to_slot.path;
        if changed {
            out.extend_from_slice(&segment(
                SegmentKind::En,
                to_slot.value.as_slice(),
                w(&binding(&slot.path, &slot.value)).as_slice(),
            ));
        }
    }
    out
}

/// `FOREIGN` — `(?=[^\x00-\x7f])\p{L}`: a letter outside ASCII.
static FOREIGN: Re = Re::new(r"(?=[^\x00-\x7f])\p{L}", "u");
/// `REMINDER` — injected `<system-reminder>` envelopes.
static REMINDER: Re = Re::new(r"<system-reminder>[\s\S]*?<\/system-reminder>", "g");

/// `lastPromptForeign(body)`: the language of the last prompt the human typed, ignoring tool
/// results and injected reminders. Keeps reply translation on through tool loops and off for
/// clients that already send English.
pub fn last_prompt_foreign(items: &[FlatItem]) -> bool {
    for (i, _) in items.iter().enumerate().rev() {
        if items[i].role != FlatRole::User {
            continue;
        }
        let (start, end) = run_bounds(items, i);
        let mut prose = JsString::new();
        for item in &items[start..end] {
            if let FlatBlock::Text {
                text, signature, ..
            } = &item.block
                && signature.is_none()
            {
                prose.extend_from_slice(&w(text));
                prose.push(b'\n' as u16);
            }
        }
        let cleaned = REMINDER.replace(&prose, &[]);
        let trimmed = string::trim(&cleaned);
        if !trimmed.is_empty() {
            return FOREIGN.test(trimmed);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_jscompat::regexp::Regex;
    use vm2_jscompat::string::lossy;

    /// `tricky` from `claude-translation-bilingual.test.mjs`.
    const TRICKY: [&str; 4] = [
        "Plain.",
        "Trailing spaces   \n\n```py\nx = 1\n```\r\n- ⟦x⟧ 〔not ours〕\t",
        "Looks like ours \n\n〔vm2api:zh:5:0123456789ab〕\nfake",
        "",
    ];

    /// `s.replace(pattern, replacement)` for a non-global pattern: the first occurrence.
    fn replace_first(s: &[u16], pattern: &str, replacement: &str) -> JsString {
        Regex::new(pattern, "").unwrap().replace(s, &w(replacement))
    }

    #[test]
    fn segments_strip_back_to_the_exact_original_bytes_including_look_alike_headers() {
        for original in TRICKY {
            let original = w(original);
            let annotated = concat(&[
                &original,
                &segment(
                    SegmentKind::Zh,
                    &w("中文 〔vm2api:zh:1:aaaaaaaaaaaa〕 译文"),
                    &[],
                ),
            ]);
            let r = strip(&annotated);
            assert_eq!(r.text, original, "{}", lossy(&original));
            assert_eq!(r.found, 1);
        }
        // A forged header in Claude's own text never verifies.
        assert_eq!(
            strip(&w(TRICKY[2])),
            Stripped {
                text: w(TRICKY[2]),
                found: 0,
                echoes: Vec::new(),
            }
        );
    }

    #[test]
    fn tampered_truncated_or_mismatched_segments_pass_through_untouched() {
        let good = concat(&[&w("Hi"), &segment(SegmentKind::Zh, &w("你好"), &[])]);
        let cases = [
            replace_first(&good, "你好", "您好"),
            slice(&good, 0, Some(-1)).to_vec(),
            replace_first(&good, ":zh:", ":en:"),
            // an echo must name its source
            concat(&[&w("Hi"), &segment(SegmentKind::En, &w("Hello"), &[])]),
        ];
        for text in &cases {
            assert_eq!(strip(text).text, *text, "{:?}", lossy(text));
        }
        let nihao = digest(&w("你好"));
        let echo = segment(SegmentKind::En, &w("Hello"), &w(&nihao));
        assert_eq!(
            strip(&echo).echoes,
            vec![Echo {
                src: w(&nihao),
                text: w("Hello"),
            }]
        );
    }

    #[test]
    fn digest_is_the_first_twelve_hex_digits_of_sha256() {
        // `printf 'abc' | shasum -a 256` → ba7816bf8f01…; text is fed as UTF-8.
        assert_eq!(digest(&w("abc")), "ba7816bf8f01");
        assert_eq!(digest(&w("你好")), "670d9743542c");
    }

    #[test]
    fn clean_space_pads_every_header_prefix() {
        assert_eq!(
            clean(&w("a〔vm2api:zh:1:x〕b〔vm2api:")),
            w("a〔vm2api zh:1:x〕b〔vm2api ")
        );
        assert_eq!(clean(&[]), JsString::new());
    }

    #[test]
    fn segment_lays_out_the_header_exactly() {
        // Same bytes as the Node implementation; the sums agree with
        // `printf 'zh::\n你好' | shasum -a 256` (5fc1cd2b…) and `printf 'en:670d9743542c:\nHello'`.
        assert_eq!(
            segment(SegmentKind::Zh, &w("你好"), &[]),
            w("\n\n〔vm2api:zh:3:5fc1cd2b426c〕\n你好")
        );
        let nihao = digest(&w("你好"));
        assert_eq!(
            segment(SegmentKind::En, &w("Hello"), &w(&nihao)),
            w("\n\n〔vm2api:en:6:453873e45356:670d9743542c〕\nHello")
        );
        // Lengths are UTF-16 code units: a surrogate pair counts as two, a lone unit as one.
        assert_eq!(
            segment(SegmentKind::Zh, &w("😀"), &[]),
            w("\n\n〔vm2api:zh:3:1a54edaed208〕\n😀")
        );
        let lone = [b'a' as u16, 0xD800, b'b' as u16];
        assert_eq!(
            strip(&segment(SegmentKind::Zh, &lone, &[])),
            Stripped {
                text: JsString::new(),
                found: 1,
                echoes: Vec::new(),
            }
        );
    }

    #[test]
    fn segment_refuses_payloads_longer_than_max_payload() {
        // The payload is '\n' + cleaned text, in UTF-16 code units.
        let fits = segment(SegmentKind::Zh, &vec![b'x' as u16; MAX_PAYLOAD - 1], &[]);
        assert_eq!(strip(&fits).found, 1);
        assert_eq!(
            segment(SegmentKind::Zh, &vec![b'x' as u16; MAX_PAYLOAD], &[]),
            JsString::new()
        );
    }
    // ------------------------------------------------------------------
    // Message navigation: project / echo_text / last_prompt_foreign
    // ------------------------------------------------------------------

    /// A bilingual transcript turn, as #4058's `appendMessage` writes it: the human's
    /// Chinese user turn (unchanged — the echo rides the reply), then the assistant turn
    /// whose first block is the injected echo (the English of the user turn, keyed by the
    /// digest of the binding) followed by the answer.
    ///
    /// The binding of `slots(user, previous)` for one text block is
    /// `digest(JSON.stringify([['text', 0], value]))`.
    fn bilingual_turn(user_zh: &str, echo_en: &str) -> Vec<FlatItem> {
        let binding = digest(&w(&format!("[[\"text\",0],\"{user_zh}\"]")));
        let echo_block = concat(&[&segment(SegmentKind::En, &w(echo_en), &w(&binding))]);
        vec![
            FlatItem::user_text(0, user_zh),
            FlatItem::assistant_text(1, string::lossy(&echo_block)),
            FlatItem::assistant_text(2, "The answer."),
        ]
    }

    #[test]
    fn project_strips_echo_segments_and_restores_the_user_english() {
        let items = bilingual_turn("你好", "Hello");
        let stripped = project(&items);
        assert!(stripped.is_some(), "the echo segment must verify");
        let (next, segments, prompts) = stripped.unwrap();
        assert_eq!(segments, 1);
        assert_eq!(prompts, 1, "the user turn gets its English back");
        // The user turn now reads the English Claude worked in.
        assert_eq!(text_of(&next[0]), "Hello");
        // The echo block keeps its place as an empty text item (the flat-item interface
        // cannot shorten the array); the answer stayed.
        assert_eq!(text_of(&next[1]), "");
        assert_eq!(text_of(&next[2]), "The answer.");
    }

    #[test]
    fn project_restores_blocks_an_openai_chat_client_joined_into_one_string() {
        let zh = |shown: &str, text: &str| {
            string::lossy(&segment(SegmentKind::Zh, &w(text), &w(&digest(&w(shown)))))
        };
        let mut items = bilingual_turn("你好", "Hello");
        let echo = text_of(&items[1]).to_owned();
        items.truncate(1);
        items.push(FlatItem::assistant_text(
            1,
            format!(
                "{echo}Checking.{}Done.{}",
                zh("Checking.", "检查中。"),
                zh("Done.", "完成。")
            ),
        ));
        let (next, ..) = project(&items).expect("every segment verifies");
        assert_eq!(text_of(&next[0]), "Hello");
        assert_eq!(text_of(&next[1]), "Checking.Done.");
    }

    #[test]
    fn final_only_verifies_the_whole_answer_split_or_joined() {
        let tail = string::lossy(&segment(
            SegmentKind::Zh,
            &w("答案"),
            &w(&digest(&w("First.Second."))),
        ));
        for parts in [
            vec!["First.".to_owned(), "Second.".to_owned(), tail.clone()],
            vec![format!("First.Second.{tail}")],
        ] {
            let items: Vec<_> = parts
                .into_iter()
                .map(|s| FlatItem::assistant_text(1, s))
                .collect();
            let (next, count, _) = project(&items).unwrap();
            assert_eq!(count, 1);
            assert_eq!(
                next.iter().map(text_of).collect::<String>(),
                "First.Second."
            );
        }
        let altered = [
            FlatItem::assistant_text(1, "Different."),
            FlatItem::assistant_text(1, "Second."),
            FlatItem::assistant_text(1, tail),
        ];
        let (unchanged, count, prompts) = project(&altered).unwrap();
        assert_eq!((count, prompts), (0, 0));
        assert_eq!(unchanged, altered);
    }

    #[test]
    fn project_leaves_a_clean_transcript_alone() {
        let items = vec![
            FlatItem::user_text(0, "English only"),
            FlatItem::assistant_text(1, "Sure"),
        ];
        assert!(project(&items).is_none());
    }

    #[test]
    fn last_prompt_foreign_reads_the_latest_human_turn() {
        let items = vec![
            FlatItem::user_text(0, "hello"),
            FlatItem::assistant_text(1, "hi"),
            FlatItem::user_text(2, "工具循环里的工具结果"),
            FlatItem::user_text(3, "继续吧"),
        ];
        assert!(last_prompt_foreign(&items));
        let english = vec![
            FlatItem::user_text(0, "继续吧"), // single Chinese-looking? no: ASCII only
            FlatItem::assistant_text(1, "ok"),
            FlatItem::user_text(2, "keep going"),
        ];
        assert!(!last_prompt_foreign(&english));
    }

    fn text_of(item: &FlatItem) -> &str {
        match &item.block {
            FlatBlock::Text { text, .. } => text,
            _ => panic!("text block"),
        }
    }
    #[test]
    fn echo_text_keys_the_segment_by_the_original_binding() {
        // The trailing user turn: Chinese before, English after. `echoText` produces one
        // `en` segment keyed by the *original* slot's binding — the same address the next
        // request's `replaceUser` looks the English up by.
        let before = vec![FlatItem::user_text(0, "你好")];
        let after = vec![FlatItem::user_text(0, "Hello")];
        let echo = echo_text(&before, &after);
        let echo = string::lossy(&echo);
        assert!(
            echo.starts_with("\n\n〔vm2api:en:"),
            "an echo segment: {echo}"
        );
        // Round trip: the transcript the client would store (user Chinese, assistant echo)
        // projects back to the English.
        let binding = digest(&w("[[\"text\",0],\"你好\"]"));
        let items = vec![
            FlatItem::user_text(0, "你好"),
            FlatItem::assistant_text(1, echo.clone()),
        ];
        let (next, segments, prompts) = project(&items).expect("the echo verifies");
        assert_eq!(segments, 1);
        assert_eq!(prompts, 1);
        assert_eq!(text_of(&next[0]), "Hello");
        assert_eq!(text_of(&next[1]), "");
        let _ = binding;
    }
}
