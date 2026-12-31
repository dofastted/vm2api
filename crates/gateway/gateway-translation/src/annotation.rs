use gateway_ir::{FlatBlock, FlatItem, FlatRole};
use vm2_jscompat::number::string_to_number;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    self, JsString, concat, contains, eq_str, join, sha256_hex, slice, split_str, starts_with, w,
};

pub const MAX_PAYLOAD: usize = 256_000;

/// Wire format: `\n\n〔vm2api:<kind>:<utf16_len>:<sum>[:<src>]〕\n<payload>`.
static HEADER: Re = Re::new(
    r"\n\n〔vm2api:(en|zh):(\d{1,6}):([0-9a-f]{12})(?::([0-9a-f]{12}))?〕",
    "g",
);

const COLON: u16 = b':' as u16;
const NEWLINE: u16 = b'\n' as u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentKind {
    En,
    Zh,
}

impl SegmentKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Zh => "zh",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Echo {
    pub src: JsString,
    pub text: JsString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stripped {
    pub text: JsString,
    pub found: usize,
    pub echoes: Vec<Echo>,
}

pub fn digest(text: &[u16]) -> String {
    sha256_hex(text)[..12].to_string()
}

fn checksum(kind: &[u16], src: &[u16], payload: &[u16]) -> String {
    let mut text = JsString::with_capacity(kind.len() + src.len() + payload.len() + 2);
    text.extend_from_slice(kind);
    text.push(COLON);
    text.extend_from_slice(src);
    text.push(COLON);
    text.extend_from_slice(payload);
    digest(&text)
}

pub fn clean(text: &[u16]) -> JsString {
    join(&split_str(text, &w("〔vm2api:")), &w("〔vm2api "))
}

fn push_str(out: &mut JsString, s: &str) {
    out.extend(s.encode_utf16());
}

pub fn segment(kind: SegmentKind, text: &[u16], src: &[u16]) -> JsString {
    let payload = concat(&[&[NEWLINE], &clean(text)]);
    if payload.len() > MAX_PAYLOAD {
        return Vec::new();
    }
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

pub fn strip(text: &[u16]) -> Stripped {
    if !contains(text, &w("〔vm2api:")) {
        return untouched(text);
    }
    let mut out: Vec<&[u16]> = Vec::new();
    let mut echoes = Vec::new();
    let mut found = 0;
    let mut from = 0;
    let mut last_index = 0;
    while let Some(m) = HEADER.exec_at(text, last_index) {
        let header = m.text(text);
        let kind = m.get(text, 1).unwrap_or(&[]);
        let len = m.get(text, 2).unwrap_or(&[]);
        let sum = m.get(text, 3).unwrap_or(&[]);
        let src = m.get(text, 4).unwrap_or(&[]);
        let start = m.start() + header.len();
        let end = start + string_to_number(len) as usize;
        let payload = slice(text, start as i64, Some(end as i64));
        if end > text.len()
            || !eq_str(sum, &checksum(kind, src, payload))
            || (eq_str(kind, "en") && (src.is_empty() || m.start() != from))
            || (eq_str(kind, "zh")
                && if src.is_empty() {
                    end != text.len()
                } else {
                    // OpenAI Chat concatenates blocks; `src` binds only to text since the prior segment.
                    !eq_str(src, &digest(&text[from..m.start()]))
                })
            || !starts_with(payload, &[NEWLINE])
        {
            last_index = m.start() + 1;
            continue;
        }
        out.push(slice(text, from as i64, Some(m.start() as i64)));
        if eq_str(kind, "en") {
            echoes.push(Echo {
                src: src.to_vec(),
                text: slice(payload, 1, None).to_vec(),
            });
        }
        found += 1;
        from = end;
        last_index = end;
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

fn untouched(text: &[u16]) -> Stripped {
    Stripped {
        text: text.to_vec(),
        found: 0,
        echoes: Vec::new(),
    }
}

fn binding(path: &SlotPath, value: &[u16]) -> String {
    let value = string::lossy(value);
    let path_json = match path {
        SlotPath::Text { index } => serde_json::json!(["text", index]),
        SlotPath::Answer {
            index,
            tool_id,
            is_result,
            key,
        } => serde_json::json!(["answer", index, tool_id, is_result, key]),
    };
    digest(&w(&serde_json::json!([path_json, value]).to_string()))
}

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

#[derive(Clone, Copy, Debug)]
struct TypedAnswerRef {}

fn strip_whole_answer_tail(content: &[FlatItem], tail: &[u16]) -> Option<JsString> {
    let mut shown = JsString::new();
    for prior in content {
        if let FlatBlock::Text { text, .. } = &prior.block {
            push_str(&mut shown, text);
        }
    }
    let n = shown.len();
    shown.extend_from_slice(tail);
    let whole = strip(&shown);
    (whole.found == 1 && whole.echoes.is_empty() && whole.text.starts_with(&shown[..n]))
        .then(|| whole.text[n..].to_vec())
}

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
            && let Some(text) = strip_whole_answer_tail(&content, &units)
        {
            r = Stripped {
                text,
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
        // Keep array length unchanged so flat-item indices stay valid; empty text is silent on the wire.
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

pub fn project(items: &[FlatItem]) -> Option<(Vec<FlatItem>, usize, usize)> {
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
        if !r.echoes.is_empty() {
            let (p_start, p_end) = run_bounds(&next, start.saturating_sub(1));
            if p_start < p_end && next[p_start].role == FlatRole::User {
                let (pp_start, pp_end) = run_bounds(&next, p_start.saturating_sub(1));
                if let Some((message, replaced)) =
                    replace_user(&next, p_start, p_end, (pp_start, pp_end), &r.echoes)
                {
                    if message.len() == p_end - p_start {
                        for (item, rewritten) in next[p_start..p_end].iter_mut().zip(message) {
                            item.block = rewritten.block;
                        }
                        prompts += replaced;
                    }
                }
            }
        }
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

pub fn echo_text(before: &[FlatItem], after: &[FlatItem]) -> JsString {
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
    let (p_start, p_end) = run_bounds(before, a_start.saturating_sub(1));
    let from = slots(before, a_start, a_end, (p_start, p_end));
    let to = slots(after, b_start, b_end, (p_start, p_end));
    if from.len() != to.len() {
        return JsString::new();
    }
    let mut out = JsString::new();
    for (slot, to_slot) in from.iter().zip(&to) {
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

static FOREIGN: Re = Re::new(r"(?=[^\x00-\x7f])\p{L}", "u");
static REMINDER: Re = Re::new(r"<system-reminder>[\s\S]*?<\/system-reminder>", "g");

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

    const TRICKY: [&str; 4] = [
        "Plain.",
        "Trailing spaces   \n\n```py\nx = 1\n```\r\n- ⟦x⟧ 〔not ours〕\t",
        "Looks like ours \n\n〔vm2api:zh:5:0123456789ab〕\nfake",
        "",
    ];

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
        assert_eq!(
            segment(SegmentKind::Zh, &w("你好"), &[]),
            w("\n\n〔vm2api:zh:3:5fc1cd2b426c〕\n你好")
        );
        let nihao = digest(&w("你好"));
        assert_eq!(
            segment(SegmentKind::En, &w("Hello"), &w(&nihao)),
            w("\n\n〔vm2api:en:6:453873e45356:670d9743542c〕\nHello")
        );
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
        let fits = segment(SegmentKind::Zh, &vec![b'x' as u16; MAX_PAYLOAD - 1], &[]);
        assert_eq!(strip(&fits).found, 1);
        assert_eq!(
            segment(SegmentKind::Zh, &vec![b'x' as u16; MAX_PAYLOAD], &[]),
            JsString::new()
        );
    }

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
        assert_eq!(text_of(&next[0]), "Hello");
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
        let merged = [
            FlatItem::assistant_text(1, "First."),
            FlatItem::assistant_text(1, format!("Second.{tail}After.")),
        ];
        let (next, count, _) = project(&merged).unwrap();
        assert_eq!(count, 1);
        assert_eq!(
            next.iter().map(text_of).collect::<String>(),
            "First.Second.After."
        );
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
            FlatItem::user_text(0, "继续吧"),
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
        let before = vec![FlatItem::user_text(0, "你好")];
        let after = vec![FlatItem::user_text(0, "Hello")];
        let echo = echo_text(&before, &after);
        let echo = string::lossy(&echo);
        assert!(
            echo.starts_with("\n\n〔vm2api:en:"),
            "an echo segment: {echo}"
        );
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
