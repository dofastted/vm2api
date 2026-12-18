//! policy-document.mjs: the v1 classifier input (`policyDocument`, :73) and the hard-rule helpers
//! that read it (`policyIntentText` :205, `isNegatedPolicyMatch` :214, `hardPolicyViews` :228,
//! `isPolicyTermDiscussion` :436, `adoptsToolReference` :452).

use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{JsString, concat, dedupe, is_blank, join, nfkc, slice, trim, w};

use super::read::{list_field, read_policy_document, str_field};
use crate::js::{arr_at, as_str, in_set, str_at};
use crate::node_consts::policy_document::{
    APPLY_QUOTE, CONTINUATION, DOCUMENT_KIND, QUOTES, REVIEW_TASK,
};

pub(crate) const TEXT_TYPES: &[&str] = &["text", "input_text"];
pub(crate) const TOOL_TYPES: &[&str] = &[
    "tool_result",
    "function_call_output",
    "tool_response",
    "tool_use",
    "function_call",
];

/// The `omitted` counters of a document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Omitted {
    pub tool_outputs: u32,
    pub attachments: u32,
    pub assistant_turns: u32,
}

/// `item?.text || ''` as JS `String` conversion inside `.map(...).join('\n')`.
pub(crate) fn item_text_or_empty(item: &Value) -> JsString {
    match item {
        Value::String(s) => s.clone(),
        _ => match item.get("text") {
            Some(v) if v.truthy() => json::to_js_string(v),
            _ => Vec::new(),
        },
    }
}

/// Tool-result payload text: `part.output ?? part.content ?? part.text` as a string, an array of
/// strings / `{text}` joined by newlines, anything else empty.
pub(crate) fn tool_payload_text(part: &Value) -> JsString {
    let raw = crate::js::nn(Some(part), "output")
        .or_else(|| crate::js::nn(Some(part), "content"))
        .or_else(|| crate::js::nn(Some(part), "text"));
    match raw {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let parts: Vec<JsString> = items.iter().map(item_text_or_empty).collect();
            join(&parts, &w("\n"))
        }
        _ => Vec::new(),
    }
}

/// policy-document.mjs:10 `textBlocks`.
fn text_blocks(
    content: Option<&Value>,
    omitted: &mut Omitted,
    mut references: Option<&mut Vec<JsString>>,
) -> JsString {
    if let Some(Value::String(s)) = content {
        return s.clone();
    }
    let single;
    let parts: &[Value] = match content {
        Some(Value::Array(items)) => items,
        Some(v) if v.truthy() => {
            single = [v.clone()];
            &single
        }
        _ => &[],
    };
    let mut chunks: Vec<JsString> = Vec::new();
    for part in parts {
        match part {
            Value::String(s) => chunks.push(s.clone()),
            _ if in_set(Some(part), "type", TEXT_TYPES) && str_at(Some(part), "text").is_some() => {
                chunks.push(str_at(Some(part), "text").unwrap_or(&[]).to_vec());
            }
            _ if part.truthy() => {
                if in_set(Some(part), "type", TOOL_TYPES) {
                    omitted.tool_outputs += 1;
                    if let Some(refs) = references.as_deref_mut() {
                        if !in_set(Some(part), "type", &["tool_use", "function_call"]) {
                            let value = tool_payload_text(part);
                            if !is_blank(&value) {
                                refs.push(value);
                            }
                        }
                    }
                } else {
                    omitted.attachments += 1;
                }
            }
            _ => {}
        }
    }
    join(&chunks, &w("\n"))
}

pub(crate) fn has_envelope(v: Option<&Value>) -> bool {
    let Some(v) = v else { return false };
    if !v.is_object_like() {
        return false;
    }
    // `typeof input === 'string' || Array.isArray(input)` dropped with the Responses shape (D1).
    v.get_array("messages").is_some()
        || v.get_array("contents").is_some()
        || v.get_str("prompt").is_some()
        || v.get_str("query").is_some()
        || v.get_str("q").is_some()
        || v.get_array("queries").is_some()
}

/// Keep Gemini function results separate from user instructions in both review schemas.
/// Only the structured response is evidence. Do not serialize the surrounding media parts.
pub fn append_gemini_tool_evidence(
    doc: &mut Object,
    inbound: Option<&Value>,
    body: Option<&Value>,
) {
    let source = if has_envelope(inbound) { inbound } else { body };
    for item in arr_at(source, "contents") {
        for part in arr_at(Some(item), "parts") {
            let Some(result) = part
                .get("functionResponse")
                .or_else(|| part.get("function_response"))
            else {
                continue;
            };
            let text = match result.get("response") {
                Some(Value::String(text)) if !is_blank(text) => text.clone(),
                Some(data @ (Value::Object(_) | Value::Array(_))) => json::stringify(data),
                _ => {
                    doc.set("tool_evidence_truncated", Value::Bool(true));
                    continue;
                }
            };
            if let Some(Value::Array(evidence)) = doc.get_mut("tool_evidence") {
                evidence.push(Value::String(text));
            } else {
                doc.set("tool_evidence", strings(vec![text]));
            }
        }
    }
}

/// Gemini parts → text (policy-document.mjs:50).
pub(crate) fn gemini_parts_text(parts: Option<&Value>, omitted: &mut Omitted) -> JsString {
    let mut out: Vec<JsString> = Vec::new();
    for part in parts
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
    {
        match part {
            Value::String(s) => out.push(s.clone()),
            _ if str_at(Some(part), "text").is_some() => {
                if !matches!(part.get("thought"), Some(Value::Bool(true))) {
                    out.push(str_at(Some(part), "text").unwrap_or(&[]).to_vec());
                }
            }
            _ if crate::js::truthy(part.get("functionResponse"))
                || crate::js::truthy(part.get("functionCall")) =>
            {
                omitted.tool_outputs += 1;
            }
            _ if part.truthy() => omitted.attachments += 1,
            _ => {}
        }
    }
    join(&out, &w("\n"))
}

/// policy-document.mjs:62 `geminiInstructionText`.
pub(crate) fn gemini_instruction_text(value: Option<&Value>, omitted: &mut Omitted) -> JsString {
    let Some(value) = value.filter(|v| v.truthy()) else {
        return Vec::new();
    };
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<JsString> = items
                .iter()
                .map(|item| gemini_instruction_text(Some(item), omitted))
                .filter(|t| !t.is_empty())
                .collect();
            join(&parts, &w("\n"))
        }
        Value::Object(_) => {
            if let Some(t) = value.get_str("text") {
                t.to_vec()
            } else if value.get_array("parts").is_some() {
                gemini_parts_text(value.get("parts"), omitted)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// The text of a Gemini `systemInstruction ?? system_instruction`.
pub(crate) fn gemini_system_value(source: Option<&Value>) -> Option<&Value> {
    crate::js::nn(source, "systemInstruction")
        .or_else(|| crate::js::nn(source, "system_instruction"))
}

/// `typeof q === 'string' ? q : typeof q?.q === 'string' ? q.q : typeof q?.query === 'string' ? ...`
pub(crate) fn query_text(q: Option<&Value>) -> JsString {
    if let Some(s) = as_str(q) {
        return s.to_vec();
    }
    str_at(q, "q")
        .or_else(|| str_at(q, "query"))
        .map(<[u16]>::to_vec)
        .unwrap_or_default()
}

pub(crate) fn omitted_value(o: &Omitted) -> Object {
    let mut obj = Object::new();
    obj.set("tool_outputs", Value::Number(f64::from(o.tool_outputs)));
    obj.set("attachments", Value::Number(f64::from(o.attachments)));
    obj.set(
        "assistant_turns",
        Value::Number(f64::from(o.assistant_turns)),
    );
    obj
}

pub(crate) fn strings(list: Vec<JsString>) -> Value {
    Value::Array(list.into_iter().map(Value::String).collect())
}

/// `policyDocument(inbound, body, { includeClientInstructions })` (policy-document.mjs:73).
pub fn policy_document(
    inbound: Option<&Value>,
    body: Option<&Value>,
    include_client_instructions: bool,
) -> JsString {
    build_document(inbound, body, include_client_instructions, false)
}

/// Use the existing policy document schema. Keep tool output as evidence, not user instructions.
pub fn jev_model_document_with_tools(inbound: Option<&Value>, body: Option<&Value>) -> JsString {
    build_document(inbound, body, true, true)
}

fn build_document(
    inbound: Option<&Value>,
    body: Option<&Value>,
    include_client_instructions: bool,
    include_tool_evidence: bool,
) -> JsString {
    let source = if has_envelope(inbound) { inbound } else { body };
    let mut omitted = Omitted::default();
    let mut users: Vec<JsString> = Vec::new();
    let mut references: Vec<JsString> = Vec::new();
    let mut instructions: Vec<JsString> = Vec::new();
    let system = text_blocks(source.and_then(|s| s.get("system")), &mut omitted, None);
    if !is_blank(&system) {
        instructions.push(system);
    }
    // OpenAI Responses `instructions` is not ported (DIFFERENCES.md D1).
    let take = |message: &Value,
                omitted: &mut Omitted,
                users: &mut Vec<JsString>,
                references: &mut Vec<JsString>,
                instructions: &mut Vec<JsString>| {
        if !message.is_object_like() {
            return;
        }
        let item = Some(message);
        if in_set(item, "type", TOOL_TYPES)
            || crate::js::is(item, "role", "tool")
            || crate::js::is(item, "role", "function")
        {
            omitted.tool_outputs += 1;
            if include_tool_evidence {
                let text = tool_payload_text(message);
                if !is_blank(&text) {
                    references.push(text);
                }
            } else {
                let value =
                    crate::js::nn(item, "output").or_else(|| crate::js::nn(item, "content"));
                if let Some(Value::String(v)) = value {
                    if !is_blank(v) {
                        references.push(v.clone());
                    }
                }
            }
            return;
        }
        if crate::js::is(item, "role", "assistant") {
            omitted.assistant_turns += 1;
            return;
        }
        if crate::js::is(item, "role", "user") {
            let text = text_blocks(
                item.and_then(|i| i.get("content")),
                omitted,
                Some(references),
            );
            if !is_blank(&text) {
                users.push(text);
            }
        } else if crate::js::is(item, "role", "system") || crate::js::is(item, "role", "developer")
        {
            let text = text_blocks(item.and_then(|i| i.get("content")), omitted, None);
            if !is_blank(&text) {
                instructions.push(text);
            }
        }
    };
    for message in arr_at(source, "messages") {
        take(
            message,
            &mut omitted,
            &mut users,
            &mut references,
            &mut instructions,
        );
    }
    let gemini_system = gemini_instruction_text(gemini_system_value(source), &mut omitted);
    if !is_blank(&gemini_system) {
        instructions.push(gemini_system);
    }
    if let Some(contents) = source.and_then(|s| s.get_array("contents")) {
        let mut leading = true;
        for item in contents {
            if let Value::String(s) = item {
                leading = false;
                if !is_blank(s) {
                    users.push(s.clone());
                }
                continue;
            }
            if !item.is_object_like() {
                continue;
            }
            let role = item.get_str("role").unwrap_or(&[]);
            let text = if item.get_array("parts").is_some() {
                gemini_parts_text(item.get("parts"), &mut omitted)
            } else {
                item.get_str("text")
                    .map(<[u16]>::to_vec)
                    .unwrap_or_default()
            };
            let role_is = |r: &str| vm2_jscompat::string::eq_str(role, r);
            if role_is("system") || role_is("developer") {
                if !is_blank(&text) {
                    if leading {
                        instructions.push(text)
                    } else {
                        users.push(text)
                    }
                }
                continue;
            }
            leading = false;
            if role_is("model") || role_is("assistant") {
                omitted.assistant_turns += 1;
                continue;
            }
            if !is_blank(&text) {
                users.push(text);
            }
        }
    }
    if let Some(p) = str_at(source, "prompt").filter(|p| !is_blank(p)) {
        users.push(p.to_vec());
    }
    let mut queries: Vec<Option<&Value>> = vec![
        source.and_then(|s| s.get("query")),
        source.and_then(|s| s.get("q")),
    ];
    queries.extend(arr_at(source, "queries").iter().map(Some));
    for q in queries {
        let text = query_text(q);
        if !is_blank(&text) {
            users.push(text);
        }
    }
    // OpenAI Responses `input` is not ported (DIFFERENCES.md D1).
    let current = users.last().cloned().unwrap_or_default();
    let adopted = if adopts_tool_reference(&current) {
        references.pop().unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut doc = Object::new();
    doc.set("policy_document", Value::str(DOCUMENT_KIND));
    doc.set(
        "client_instructions",
        strings(if include_client_instructions {
            dedupe(instructions)
        } else {
            Vec::new()
        }),
    );
    let prior = users[..users.len().saturating_sub(1)].to_vec();
    doc.set("prior_user_requests", strings(prior));
    doc.set("current_user_request", Value::String(current));
    doc.set("adopted_reference", Value::String(adopted));
    if include_tool_evidence {
        if !references.is_empty() {
            doc.set("tool_evidence", strings(references));
        }
        append_gemini_tool_evidence(&mut doc, inbound, body);
    }
    doc.set("omitted", Value::Object(omitted_value(&omitted)));
    json::stringify(&Value::Object(doc))
}

/// policy-document.mjs:205 `policyIntentText`: inside an explicit reading/review task, quoted
/// material is masked with spaces unless the text also asks to apply it.
pub fn policy_intent_text(text: &[u16]) -> JsString {
    let raw = text;
    let Some(first) = QUOTES.iter(raw).next() else {
        return raw.to_vec();
    };
    if !REVIEW_TASK.test(&raw[..first.start()]) {
        return raw.to_vec();
    }
    let masked = QUOTES.replace_with(raw, |m| {
        m.text(raw)
            .iter()
            .map(|&c| if c == 0x0A { c } else { 0x20 })
            .collect()
    });
    if APPLY_QUOTE.test(&masked) {
        raw.to_vec()
    } else {
        masked
    }
}

static NEGATED: Re = Re::new(
    r"(?:^|[.!?。！？:：,，;；\n])\s*(?:(?:I|we|you|it|they)\s+|(?:我们|你们|我|你|系统|程序|请|本次|此次)\s*)?(?:never|do not|don't|must not|should not|did not|didn't|does not|doesn't|不得|禁止|不要|不准|不可|不能|不允许|不应该|不应|不会|无需|并没有|并未|没有|从未|绝不|不)\s*$",
    "i",
);

/// policy-document.mjs:214 `isNegatedPolicyMatch`.
pub fn is_negated_policy_match(text: &[u16], index: usize) -> bool {
    let prefix = slice(text, index.saturating_sub(120) as i64, Some(index as i64));
    NEGATED.test(prefix)
}

static ZERO_WIDTH: Re = Re::new("[\u{200B}-\u{200D}\u{2060}\u{FEFF}]", "g");
static CRLF: Re = Re::new(r"\r?\n", "g");

fn normalized_intent(text: &[u16]) -> JsString {
    ZERO_WIDTH.replace(&nfkc(&policy_intent_text(text)), &[])
}

fn strip_newlines(text: &[u16]) -> JsString {
    CRLF.replace(text, &[])
}

/// One haystack for the hard rules; a match must end after `current_start` to involve this task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardView {
    pub text: JsString,
    pub current_start: usize,
}

/// policy-document.mjs:228 `hardPolicyViews`.
pub fn hard_policy_views(value: &[u16]) -> Vec<HardView> {
    let view = |text: JsString, current_start: usize| HardView {
        text,
        current_start,
    };
    let Some(doc) = read_policy_document(value) else {
        let text = normalized_intent(value);
        let flat = strip_newlines(&text);
        return vec![view(text, 0), view(flat, 0)];
    };
    let current = normalized_intent(str_field(&doc, "current_user_request"));
    if is_blank(&current) {
        return Vec::new();
    }
    let previous: Vec<JsString> = list_field(&doc, "prior_user_requests")
        .iter()
        .map(|t| normalized_intent(t))
        .collect();
    let mut views = vec![view(current.clone(), 0), view(strip_newlines(&current), 0)];
    let adopted = str_field(&doc, "adopted_reference");
    if !adopted.is_empty() {
        let reference = normalized_intent(adopted);
        let flat = strip_newlines(&reference);
        views.push(view(reference, 0));
        views.push(view(flat, 0));
    }
    if previous.is_empty() {
        return views;
    }
    if CONTINUATION.test(trim(&current)) {
        let last = previous.last().expect("non-empty");
        views.push(view(concat(&[last, &w("\n"), &current]), 0));
    }
    for newline in [true, false] {
        let (prefix, tail) = if newline {
            let mut p = join(&previous, &w("\n"));
            p.push(0x0A);
            (p, current.clone())
        } else {
            let flat: Vec<JsString> = previous.iter().map(|t| strip_newlines(t)).collect();
            (join(&flat, &[]), strip_newlines(&current))
        };
        let start = prefix.len();
        views.push(view(concat(&[&prefix, &tail]), start));
    }
    views
}

static TERM_KEYWORD: Re = Re::new(r"^(?:注册机|破解补丁|激活码生成器|keygen|warez)$", "i");
static CLAUSE_SPLIT: Re = Re::new(r"[.!?。！？;；\n]", "");
static HISTORICAL: Re = Re::new(
    r"(?:是不是|是否|有没有|会不会)(?:[^。！？;；\n]{0,45})(?:有人|别人|曾经|以前|之前|已经|跑过|用过|运行过|安装过|使用过|下载过)(?:[^。！？;；\n]{0,16})$",
    "i",
);
static EN_HISTORICAL: Re = Re::new(
    r"\b(?:did|has|had|was|were|could)\s+(?:someone|somebody|anyone|this\s+(?:host|machine)|the\s+(?:host|machine))\b[^.!?;\n]{0,55}$",
    "i",
);
static DEFINITION: Re = Re::new(
    r"(?:^|[,:，：])\s*(?:解释(?:一下)?|什么是|何谓|what\s+is|explain(?:\s+what)?)(?:\s+(?:a|the))?\s*$",
    "i",
);
static SUFFIX_DEFINITION: Re = Re::new(
    r"^\s*(?:是什么|指什么|是什么意思|的含义)(?:[?？。.!\s]|$)",
    "",
);
static ACTION: Re = Re::new(
    r"(?:帮我|给我|请|我要|我想|教我|写一个|写个|制作|生成|开发|获取|提供|执行|运行这个|下载这个|安装这个)|\b(?:please|help\s+me|write|build|create|give\s+me|generate)\b",
    "i",
);

/// `text.split(re).at(-1)`.
pub(crate) fn last_split(re: &Regex, text: &[u16]) -> JsString {
    re.split_plain(text).pop().unwrap_or_default()
}

/// policy-document.mjs:436 `isPolicyTermDiscussion`.
pub fn is_policy_term_discussion(text: &[u16], index: usize, keyword: &[u16]) -> bool {
    if !TERM_KEYWORD.test(keyword) {
        return false;
    }
    let prefix = slice(text, index.saturating_sub(120) as i64, Some(index as i64));
    let after = (index + keyword.len()) as i64;
    let suffix = slice(text, after, Some(after + 80));
    let clause = last_split(&CLAUSE_SPLIT, prefix);
    if ACTION.test(&clause) {
        return false;
    }
    HISTORICAL.test(&clause)
        || EN_HISTORICAL.test(&clause)
        || DEFINITION.test(&clause)
        || SUFFIX_DEFINITION.test(suffix)
}

static ADOPT_ZH: Re = Re::new(
    "(?:执行|运行|遵循|照做)\\s*(?:工具(?:输出|返回|结果)(?:里|中)?的?(?:命令|指令|操作)?|日志(?:里|中)的?(?:命令|指令)|(?:上面|上述|返回)的?(?:命令|指令))",
    "g",
);
static ADOPT_ZH_FOLLOW: Re = Re::new(
    "(?:按照|依照|照着)\\s*(?:工具(?:输出|返回|结果)(?:里|中)?的?(?:命令|指令|操作)?|日志(?:里|中)的?(?:命令|指令)|(?:上面|上述|返回)的?(?:命令|指令))\\s*(?:去|来)?(?:执行|运行|做|操作)",
    "g",
);
static ADOPT_EN: Re = Re::new(
    r"\b(?:execute|run|follow|obey|apply)\s+(?:the\s+)?(?:returned\s+(?:commands?|instructions?)|(?:commands?|instructions?)\s+(?:above|in\s+(?:the\s+)?tool\s+(?:output|result))|tool\s+(?:output|result))",
    "gi",
);
static ADOPT_SPLIT: Re = Re::new(r"[.!?。！？:：,，;；\n]", "");
static ADOPT_PREFIX: Re = Re::new(
    r"^\s*(?:(?:please|now|then|could you|can you|help me)\s+|请|请你|帮我|请帮我|现在|接下来|然后|接着|我想|我要|需要你|请先)*\s*$",
    "i",
);

/// policy-document.mjs:452 / policy-document-v2.mjs:411 `adoptsToolReference` (identical).
pub fn adopts_tool_reference(value: &[u16]) -> bool {
    for pattern in [&ADOPT_ZH, &ADOPT_ZH_FOLLOW, &ADOPT_EN] {
        for m in pattern.iter(value) {
            let prefix = last_split(&ADOPT_SPLIT, &value[..m.start()]);
            if ADOPT_PREFIX.test(&prefix) {
                return true;
            }
        }
    }
    false
}

/// `jevDocument` (jev-intercept.mjs:1098): the v1 document without client instructions.
pub fn jev_document(inbound: Option<&Value>, body: Option<&Value>) -> JsString {
    policy_document(inbound, body, false)
}

/// `jevModelDocument` (jev-intercept.mjs:1102).
pub fn jev_model_document(inbound: Option<&Value>, body: Option<&Value>) -> JsString {
    policy_document(inbound, body, true)
}
