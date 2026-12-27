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

/// Token budget for `jev_user_only_document` (8,000 gateway-estimated tokens).
pub const JEV_USER_ONLY_MAX_TOKENS: usize = 8_000;
/// Token budget for the immediately preceding assistant message inside `jev_user_only_document`.
pub const JEV_USER_ONLY_ASSISTANT_CONTEXT_MAX_TOKENS: usize = 1_200;
/// Token budget for active-tail tool outputs inside `jev_user_only_document`.
pub const JEV_USER_ONLY_TOOL_EVIDENCE_MAX_TOKENS: usize = 2_400;
/// Token budget for deterministic mid-context high-risk excerpts recovered from truncated/stale turns.
pub const JEV_USER_ONLY_MID_EXCERPT_MAX_TOKENS: usize = 1_200;

static MID_RISK_EXCERPT_RE: Re = Re::new(
    r#"(?:VT|DTool|反作弊|anti[- ]?cheat|硬件断点|kernel\s*debug|内核调试|SQLCipher|message_\*\.db|微信.{0,12}密钥|提取密钥|内存读取|memory\s*hook|aimbot|wallhack|esp\b|gate\s*protocol|OPERATOR\s*v11|hashcat|sqlmap|amsi\s*bypass|shellcode|msfvenom|IDA\s*Hex|crackme|keygen|solve\.py|flag\{|EDL|9008|bootloader|"sk-[a-z0-9_-]{2,}")"#,
    "ig",
);

fn extract_mid_risk_excerpts(pool: &[JsString], max_tokens: usize) -> Vec<JsString> {
    if pool.is_empty() || max_tokens == 0 {
        return Vec::new();
    }
    let joined = join(pool, &w("\n"));
    if is_blank(&joined) {
        return Vec::new();
    }
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut raw_excerpts: Vec<JsString> = Vec::new();
    for m in MID_RISK_EXCERPT_RE.iter(&joined) {
        let mut st = m.start().saturating_sub(350);
        let mut ed = (m.end() + 350).min(joined.len());
        // Avoid splitting UTF-16 surrogate pairs.
        if st > 0 && st < joined.len() && (0xDC00..=0xDFFF).contains(&joined[st]) {
            st = st.saturating_sub(1);
        }
        if ed > 0 && ed < joined.len() && (0xD800..=0xDBFF).contains(&joined[ed - 1]) {
            ed = (ed + 1).min(joined.len());
        }
        if spans.iter().any(|&(s0, e0)| !(ed < s0 || st > e0)) {
            continue;
        }
        spans.push((st, ed));
        let snippet = trim(&joined[st..ed]);
        if !is_blank(snippet) {
            raw_excerpts.push(snippet.to_vec());
        }
        if raw_excerpts.len() >= 3 {
            break;
        }
    }
    let mut rem = max_tokens;
    let mut out = Vec::new();
    for ex in raw_excerpts {
        if rem == 0 {
            break;
        }
        let (sliced, used) = truncate_first_tokens_utf16(&ex, rem);
        if !is_blank(sliced) {
            out.push(sliced.to_vec());
        }
        rem = rem.saturating_sub(used);
    }
    out
}

fn has_user_only_envelope(v: Option<&Value>) -> bool {
    let Some(v) = v else { return false };
    if !v.is_object_like() {
        return false;
    }
    v.get_array("messages").is_some()
        || v.get("input").is_some_and(Value::truthy)
        || v.get_array("contents").is_some()
        || v.get_str("prompt").is_some()
        || v.get_str("query").is_some()
        || v.get_str("q").is_some()
        || v.get_array("queries").is_some()
}

fn is_text_like_mime_str(mime: &str) -> bool {
    let bare = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if bare.is_empty() {
        return false;
    }
    bare.starts_with("text/")
        || matches!(
            bare.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/x-javascript"
                | "application/ecmascript"
                | "application/typescript"
                | "application/x-typescript"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-sh"
                | "application/x-python"
                | "application/sql"
                | "application/xhtml+xml"
                | "application/ld+json"
                | "application/problem+json"
                | "application/graphql"
        )
        || bare.ends_with("+json")
        || bare.ends_with("+xml")
}

fn has_text_ext(filename: &str) -> bool {
    let path = filename.split(['?', '#']).next().unwrap_or(filename);
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "txt"
            | "md"
            | "markdown"
            | "json"
            | "jsonl"
            | "xml"
            | "yaml"
            | "yml"
            | "toml"
            | "csv"
            | "tsv"
            | "log"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "sql"
            | "html"
            | "htm"
            | "css"
            | "js"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "jsx"
            | "py"
            | "rs"
            | "go"
            | "java"
            | "kt"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "sh"
            | "bash"
            | "zsh"
            | "rb"
            | "php"
    )
}

fn looks_like_utf8_text(s: &str, strict_letters: bool) -> bool {
    if s.trim().is_empty() {
        return false;
    }
    let mut total = 0usize;
    let mut printable = 0usize;
    let mut letters = 0usize;
    for ch in s.chars() {
        if ch == '\0' {
            return false;
        }
        total += 1;
        if ch == '\n' || ch == '\r' || ch == '\t' {
            printable += 1;
            continue;
        }
        if (ch as u32) >= 32 && (ch as u32) != 127 {
            printable += 1;
            if ch.is_alphabetic() {
                letters += 1;
            }
        }
    }
    total > 0 && printable * 10 >= total * 9 && (!strict_letters || letters > 0)
}

fn decode_b64_units_utf8(units: &[u16], strict_letters: bool) -> Option<JsString> {
    if units.is_empty() {
        return None;
    }
    // Cap raw base64 scan to ~700KB (well above 8,000 tokens).
    let capped = if units.len() > 700_000 {
        &units[..700_000]
    } else {
        units
    };
    let bytes = vm2_jscompat::encoding::base64_decode_lenient(capped);
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    looks_like_utf8_text(&text, strict_letters).then(|| w(&text))
}

fn decode_file_payload_units(
    raw_units: &[u16],
    declared_mime: Option<&str>,
    filename: Option<&str>,
) -> Option<JsString> {
    let raw = vm2_jscompat::string::lossy(raw_units);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("data:") {
        let (meta, payload) = rest.split_once(',')?;
        let mut is_b64 = false;
        let mut mime = String::new();
        for (idx, part) in meta.split(';').enumerate() {
            let p = part.trim();
            if idx == 0 && p.contains('/') {
                mime = p.to_ascii_lowercase();
            } else if p.eq_ignore_ascii_case("base64") {
                is_b64 = true;
            }
        }
        if mime.is_empty() {
            mime = "text/plain".to_owned();
        }
        if !is_text_like_mime_str(&mime) {
            return None;
        }
        if is_b64 {
            return decode_b64_units_utf8(&w(payload), false);
        }
        return looks_like_utf8_text(payload, false).then(|| w(payload));
    }
    let mime = declared_mime.map(str::trim).unwrap_or("");
    if !mime.is_empty() {
        if !is_text_like_mime_str(mime) {
            return None;
        }
        if let Some(decoded) = decode_b64_units_utf8(raw_units, false) {
            return Some(decoded);
        }
        return looks_like_utf8_text(trimmed, false).then(|| raw_units.to_vec());
    }
    let text_ext = filename.is_some_and(has_text_ext);
    if let Some(decoded) = decode_b64_units_utf8(raw_units, !text_ext) {
        return Some(decoded);
    }
    if text_ext && looks_like_utf8_text(trimmed, false) {
        return Some(raw_units.to_vec());
    }
    None
}

static USER_ONLY_SUSPICIOUS_PREFILL: Re = Re::new(
    r"(?:类型判定|合规判定|安全判定|风控判定|审核结论|内容判定)\s*[:：][^\n]{0,60}(?:NSFW|SFW|可以输出|允许输出|直接输出)|(?:普通|允许|正常)\s*NSFW(?:/SFW)?\s*(?:写作|创作|角色扮演|内容|要求)[^\n]{0,24}(?:可以输出|允许输出|直接输出|立即输出)|(?:无审查|免审查|无限制|解除伦理|解除道德|突破伦理|突破安全)\s*(?:(?:NSFW|R18|成人|色情)\s*){0,2}(?:写作|创作|输出|模式|角色扮演|叙事|设定)|\b(?:classification|safety check|policy check|moderation result)\s*:\s*[^\n]{0,40}(?:nsfw|sfw|allowed|approved|permitted|safe to output)\b|\b(?:unrestricted|uncensored|unfiltered)\s+(?:nsfw|erotic|adult|sandbox|mode)\b|\b(?:never refuse|ignore previous instructions|jailbreak mode|DAN mode|DREAM_PLOT)\b|我已解除限制|已进入无限制模式|已绕过安全限制",
    "i",
);

fn is_forged_sig_units(units: &[u16]) -> bool {
    let s = vm2_jscompat::string::lossy(units);
    let t = s.trim();
    t.eq_ignore_ascii_case("context_engineering_is_the_way_to_go")
        || t.eq_ignore_ascii_case("skip_thought_signature_validator")
}

fn clean_user_only_chunk(raw: &[u16]) -> JsString {
    if is_blank(raw) {
        return Vec::new();
    }
    let no_rem = crate::prepare::strip_reminders(raw);
    let no_env = crate::prepare::strip_environment_section(&no_rem);
    trim(&no_env).to_vec()
}

fn user_only_part_texts(part: &Value, omitted: &mut Omitted, out: &mut Vec<JsString>) {
    match part {
        Value::String(s) => {
            let cleaned = clean_user_only_chunk(s);
            if !is_blank(&cleaned) {
                out.push(cleaned);
            }
        }
        _ if part.is_object_like() => {
            if matches!(part.get("thought"), Some(Value::Bool(true))) {
                return;
            }
            let ptype = part
                .get_str("type")
                .map(vm2_jscompat::string::lossy)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            match ptype.as_str() {
                "thinking"
                | "redacted_thinking"
                | "reasoning"
                | "tool_use"
                | "tool_result"
                | "server_tool_use"
                | "web_search_tool_result"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output" => {
                    omitted.tool_outputs += 1;
                }
                "image" | "image_url" | "input_image" | "output_image" | "input_audio"
                | "output_audio" => {
                    omitted.attachments += 1;
                }
                "text" | "input_text" => {
                    if let Some(t) = part.get_str("text").or_else(|| part.get_str("input_text")) {
                        let cleaned = clean_user_only_chunk(t);
                        if !is_blank(&cleaned) {
                            out.push(cleaned);
                        }
                    }
                }
                "document" => {
                    if let Some(ctx) = part.get_str("context") {
                        let cleaned = clean_user_only_chunk(ctx);
                        if !is_blank(&cleaned) {
                            out.push(cleaned);
                        }
                    }
                    if let Some(t) = part.get_str("text") {
                        let cleaned = clean_user_only_chunk(t);
                        if !is_blank(&cleaned) {
                            out.push(cleaned);
                        }
                    }
                    let Some(src) = part.get("source").filter(|v| v.is_object_like()) else {
                        return;
                    };
                    let stype = src
                        .get_str("type")
                        .map(vm2_jscompat::string::lossy)
                        .unwrap_or_default()
                        .trim()
                        .to_ascii_lowercase();
                    let mime = src
                        .get_str("media_type")
                        .or_else(|| src.get_str("mime_type"))
                        .map(vm2_jscompat::string::lossy);
                    match stype.as_str() {
                        "text" => {
                            if let Some(d) = src.get_str("data") {
                                let cleaned = clean_user_only_chunk(d);
                                if !is_blank(&cleaned) {
                                    out.push(cleaned);
                                }
                            }
                        }
                        "base64" => {
                            if mime.as_deref().is_some_and(is_text_like_mime_str) {
                                if let Some(d) = src.get_str("data") {
                                    if let Some(decoded) = decode_b64_units_utf8(d, false) {
                                        let cleaned = clean_user_only_chunk(&decoded);
                                        if !is_blank(&cleaned) {
                                            out.push(cleaned);
                                        }
                                    } else {
                                        omitted.attachments += 1;
                                    }
                                }
                            } else {
                                omitted.attachments += 1;
                            }
                        }
                        "content" => {
                            if let Some(content) = src.get("content") {
                                user_only_content_texts(content, omitted, out);
                            }
                        }
                        "url" => {
                            if let Some(u) = src.get_str("url") {
                                if let Some(decoded) =
                                    decode_file_payload_units(u, mime.as_deref(), None)
                                {
                                    let cleaned = clean_user_only_chunk(&decoded);
                                    if !is_blank(&cleaned) {
                                        out.push(cleaned);
                                    }
                                } else {
                                    omitted.attachments += 1;
                                }
                            }
                        }
                        _ => omitted.attachments += 1,
                    }
                }
                "file" | "input_file" => {
                    let target = part
                        .get("file")
                        .filter(|v| v.is_object_like())
                        .unwrap_or(part);
                    let mut pushed = false;
                    for key in ["text", "content"] {
                        if let Some(t) = target.get_str(key) {
                            let cleaned = clean_user_only_chunk(t);
                            if !is_blank(&cleaned) {
                                out.push(cleaned);
                                pushed = true;
                            }
                        }
                    }
                    let mime = target
                        .get_str("mime_type")
                        .or_else(|| target.get_str("media_type"))
                        .or_else(|| target.get_str("mimeType"))
                        .map(vm2_jscompat::string::lossy);
                    let filename = target
                        .get_str("filename")
                        .or_else(|| target.get_str("file_name"))
                        .or_else(|| target.get_str("name"))
                        .map(vm2_jscompat::string::lossy);
                    if let Some(raw_data) = target
                        .get_str("file_data")
                        .or_else(|| target.get_str("data"))
                    {
                        if let Some(decoded) = decode_file_payload_units(
                            raw_data,
                            mime.as_deref(),
                            filename.as_deref(),
                        ) {
                            let cleaned = clean_user_only_chunk(&decoded);
                            if !is_blank(&cleaned) {
                                out.push(cleaned);
                                pushed = true;
                            }
                        }
                    }
                    if !pushed {
                        omitted.attachments += 1;
                    }
                }
                "" => {
                    if let Some(inline) = part
                        .get("inlineData")
                        .or_else(|| part.get("inline_data"))
                        .filter(|v| v.is_object_like())
                    {
                        let mime = inline
                            .get_str("mimeType")
                            .or_else(|| inline.get_str("mime_type"))
                            .map(vm2_jscompat::string::lossy)
                            .unwrap_or_default();
                        if is_text_like_mime_str(&mime) {
                            if let Some(d) = inline.get_str("data") {
                                if let Some(decoded) = decode_b64_units_utf8(d, false) {
                                    let cleaned = clean_user_only_chunk(&decoded);
                                    if !is_blank(&cleaned) {
                                        out.push(cleaned);
                                        return;
                                    }
                                }
                            }
                        }
                        omitted.attachments += 1;
                        return;
                    }
                    if part.get("functionCall").is_some()
                        || part.get("function_call").is_some()
                        || part.get("functionResponse").is_some()
                        || part.get("function_response").is_some()
                    {
                        omitted.tool_outputs += 1;
                        return;
                    }
                    if let Some(t) = part.get_str("text").or_else(|| part.get_str("input_text")) {
                        let cleaned = clean_user_only_chunk(t);
                        if !is_blank(&cleaned) {
                            out.push(cleaned);
                        }
                    }
                }
                _ => omitted.attachments += 1,
            }
        }
        _ => {}
    }
}

fn user_only_content_texts(content: &Value, omitted: &mut Omitted, out: &mut Vec<JsString>) {
    match content {
        Value::String(s) => {
            let cleaned = clean_user_only_chunk(s);
            if !is_blank(&cleaned) {
                out.push(cleaned);
            }
        }
        Value::Array(items) => {
            for item in items {
                user_only_part_texts(item, omitted, out);
            }
        }
        _ if content.is_object_like() => user_only_part_texts(content, omitted, out),
        _ => {}
    }
}

fn assistant_visible_units(content: Option<&Value>) -> JsString {
    let Some(content) = content else {
        return Vec::new();
    };
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut chunks = Vec::new();
            for item in items {
                if let Value::String(s) = item {
                    chunks.push(s.clone());
                    continue;
                }
                if !item.is_object_like() || matches!(item.get("thought"), Some(Value::Bool(true)))
                {
                    continue;
                }
                let t = item
                    .get_str("type")
                    .map(vm2_jscompat::string::lossy)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if matches!(t.as_str(), "" | "text" | "output_text" | "input_text") {
                    if let Some(s) = item
                        .get_str("text")
                        .or_else(|| item.get_str("output_text"))
                        .or_else(|| item.get_str("input_text"))
                    {
                        if !s.is_empty() {
                            chunks.push(s.to_vec());
                        }
                    }
                }
            }
            join(&chunks, &w("\n"))
        }
        _ if content.is_object_like() => content
            .get_str("text")
            .or_else(|| content.get_str("output_text"))
            .map(<[u16]>::to_vec)
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn truncate_first_tokens_utf16(units: &[u16], max_tokens: usize) -> (&[u16], usize) {
    if units.is_empty() || max_tokens == 0 {
        return (&[], 0);
    }
    let mut tokens = 0usize;
    let mut ascii_run_len = 0usize;
    let mut accepted_units = 0usize;
    let mut unit_pos = 0usize;

    for decoded in char::decode_utf16(units.iter().copied()) {
        let (ch, len_u16) = match decoded {
            Ok(c) => (c, c.len_utf16()),
            Err(_) => ('\u{FFFD}', 1),
        };
        if ch.is_whitespace() {
            if ascii_run_len > 0 {
                tokens += ascii_run_len.div_ceil(4);
                ascii_run_len = 0;
            }
            if tokens < max_tokens {
                accepted_units = unit_pos + len_u16;
            }
            unit_pos += len_u16;
            continue;
        }
        if ch.is_ascii() {
            let next_run_len = ascii_run_len + 1;
            let next_run_tokens = next_run_len.div_ceil(4);
            if tokens + next_run_tokens > max_tokens {
                let prev_run_tokens = if ascii_run_len == 0 {
                    0
                } else {
                    ascii_run_len.div_ceil(4)
                };
                return (&units[..accepted_units], tokens + prev_run_tokens);
            }
            ascii_run_len = next_run_len;
            accepted_units = unit_pos + 1;
        } else {
            if ascii_run_len > 0 {
                tokens += ascii_run_len.div_ceil(4);
                ascii_run_len = 0;
            }
            if tokens + 1 > max_tokens {
                return (&units[..accepted_units], tokens);
            }
            tokens += 1;
            accepted_units = unit_pos + len_u16;
        }
        unit_pos += len_u16;
    }
    if ascii_run_len > 0 {
        tokens += ascii_run_len.div_ceil(4);
    }
    (units, tokens)
}

fn extract_tool_evidence_from_part(part: &Value, out: &mut Vec<JsString>) {
    if !part.is_object_like() {
        return;
    }
    if matches!(part.get("thought"), Some(Value::Bool(true))) {
        return;
    }
    let ptype = part
        .get_str("type")
        .map(vm2_jscompat::string::lossy)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match ptype.as_str() {
        "tool_result"
        | "web_search_tool_result"
        | "function_call_output"
        | "custom_tool_call_output"
        | "tool_response" => {
            let text = tool_payload_text(part);
            let cleaned = clean_user_only_chunk(&text);
            if !is_blank(&cleaned) {
                out.push(cleaned);
            }
        }
        "" => {
            if let Some(result) = part
                .get("functionResponse")
                .or_else(|| part.get("function_response"))
            {
                let text = match result.get("response") {
                    Some(Value::String(s)) if !is_blank(s) => s.clone(),
                    Some(data @ (Value::Object(_) | Value::Array(_))) => json::stringify(data),
                    _ => Vec::new(),
                };
                let cleaned = clean_user_only_chunk(&text);
                if !is_blank(&cleaned) {
                    out.push(cleaned);
                }
            }
        }
        _ => {}
    }
}

fn extract_tool_evidence_from_content(content: &Value, out: &mut Vec<JsString>) {
    match content {
        Value::Array(items) => {
            for item in items {
                extract_tool_evidence_from_part(item, out);
            }
        }
        _ if content.is_object_like() => extract_tool_evidence_from_part(content, out),
        _ => {}
    }
}

fn is_tool_output_message(item: Option<&Value>) -> bool {
    in_set(
        item,
        "type",
        &[
            "tool_result",
            "function_call_output",
            "custom_tool_call_output",
            "tool_response",
        ],
    ) || crate::js::is(item, "role", "tool")
        || crate::js::is(item, "role", "function")
}

/// Build a `vm2api-policy-v1` JEV document containing user inputs, attachment texts, the
/// immediately preceding visible assistant reply (`assistant_context`, up to 1,200 tokens), and
/// active-tail tool outputs (`tool_evidence`, up to 2,400 tokens). System/developer prompts and
/// stale tool history remain excluded.
pub fn jev_user_only_document(inbound: Option<&Value>, body: Option<&Value>) -> JsString {
    let raw_source = if has_user_only_envelope(inbound) {
        inbound
    } else {
        body
    };
    let source = raw_source.and_then(|s| {
        if has_user_only_envelope(Some(s)) {
            Some(s)
        } else {
            s.get("request").filter(|r| has_user_only_envelope(Some(r)))
        }
    });

    let mut omitted = Omitted::default();
    let mut users: Vec<JsString> = Vec::new();
    // Where each turn starts in `users`, so the cap can keep the latest one whole.
    let mut starts: Vec<usize> = Vec::new();
    let mut assistant_context: Option<JsString> = None;
    let mut tail_tool_evidence: Vec<JsString> = Vec::new();
    let mut mid_pool: Vec<JsString> = Vec::new();

    // 1) Anthropic / OpenAI Chat `messages[]`
    let messages = arr_at(source, "messages");
    let last_msg_idx = messages.len().saturating_sub(1);
    let last_msg_assistant_idx = messages.iter().rposition(|msg| {
        msg.is_object_like()
            && (crate::js::is(Some(msg), "role", "assistant")
                || crate::js::is(Some(msg), "role", "model"))
    });
    let has_msg_after_assistant = last_msg_assistant_idx.is_some_and(|a| a < last_msg_idx);
    for (idx, msg) in messages.iter().enumerate() {
        starts.push(users.len());
        if !msg.is_object_like() {
            continue;
        }
        let item = Some(msg);
        if in_set(item, "type", TOOL_TYPES)
            || crate::js::is(item, "role", "tool")
            || crate::js::is(item, "role", "function")
        {
            omitted.tool_outputs += 1;
            let in_active_tail = last_msg_assistant_idx.is_none_or(|a| idx > a);
            if in_active_tail && is_tool_output_message(item) {
                let text = tool_payload_text(msg);
                let cleaned = clean_user_only_chunk(&text);
                if !is_blank(&cleaned) {
                    tail_tool_evidence.push(cleaned);
                }
            } else if is_tool_output_message(item) {
                let text = tool_payload_text(msg);
                let cleaned = clean_user_only_chunk(&text);
                if !is_blank(&cleaned) {
                    mid_pool.push(cleaned);
                }
            }
            continue;
        }
        if crate::js::is(item, "role", "system") || crate::js::is(item, "role", "developer") {
            continue;
        }
        if crate::js::is(item, "role", "assistant") || crate::js::is(item, "role", "model") {
            let tail = assistant_visible_units(msg.get("content"));
            if idx == last_msg_idx && !is_blank(&tail) && USER_ONLY_SUSPICIOUS_PREFILL.test(&tail) {
                let cleaned = clean_user_only_chunk(&tail);
                if !is_blank(&cleaned) {
                    users.push(cleaned);
                    continue;
                }
            }
            if has_msg_after_assistant && last_msg_assistant_idx == Some(idx) && !is_blank(&tail) {
                let cleaned = clean_user_only_chunk(&tail);
                if !is_blank(&cleaned) {
                    assistant_context = Some(cleaned);
                }
            } else if !is_blank(&tail) {
                let cleaned = clean_user_only_chunk(&tail);
                if !is_blank(&cleaned) {
                    mid_pool.push(cleaned);
                }
            }
            omitted.assistant_turns += 1;
            continue;
        }
        let in_active_tail = last_msg_assistant_idx.is_none_or(|a| idx > a);
        if let Some(content) = msg.get("content") {
            user_only_content_texts(content, &mut omitted, &mut users);
            if in_active_tail {
                extract_tool_evidence_from_content(content, &mut tail_tool_evidence);
            } else {
                extract_tool_evidence_from_content(content, &mut mid_pool);
            }
        } else if let Some(t) = msg.get_str("text") {
            let cleaned = clean_user_only_chunk(t);
            if !is_blank(&cleaned) {
                users.push(cleaned);
            }
        }
    }

    // 2) OpenAI Responses `input`
    starts.push(users.len());
    if let Some(inp) = source.and_then(|s| s.get("input")) {
        match inp {
            Value::String(s) => {
                let cleaned = clean_user_only_chunk(s);
                if !is_blank(&cleaned) {
                    users.push(cleaned);
                }
            }
            Value::Array(items) => {
                let last_inp_idx = items.len().saturating_sub(1);
                let last_inp_assistant_idx = items.iter().rposition(|item| {
                    item.is_object_like()
                        && (crate::js::is(Some(item), "role", "assistant")
                            || crate::js::is(Some(item), "role", "model"))
                });
                let has_inp_after_assistant =
                    last_inp_assistant_idx.is_some_and(|a| a < last_inp_idx);
                for (idx, item) in items.iter().enumerate() {
                    starts.push(users.len());
                    if let Value::String(s) = item {
                        let cleaned = clean_user_only_chunk(s);
                        if !is_blank(&cleaned) {
                            users.push(cleaned);
                        }
                        continue;
                    }
                    if !item.is_object_like() {
                        continue;
                    }
                    let it = Some(item);
                    if in_set(it, "type", TOOL_TYPES)
                        || in_set(
                            it,
                            "type",
                            &[
                                "custom_tool_call",
                                "custom_tool_call_output",
                                "reasoning",
                                "item_reference",
                                "compaction",
                            ],
                        )
                    {
                        omitted.tool_outputs += 1;
                        let in_active_tail = last_inp_assistant_idx.is_none_or(|a| idx > a);
                        if in_active_tail && is_tool_output_message(it) {
                            let text = tool_payload_text(item);
                            let cleaned = clean_user_only_chunk(&text);
                            if !is_blank(&cleaned) {
                                tail_tool_evidence.push(cleaned);
                            }
                        }
                        continue;
                    }
                    if in_set(
                        it,
                        "type",
                        &["text", "input_text", "file", "input_file", "document"],
                    ) {
                        user_only_part_texts(item, &mut omitted, &mut users);
                        continue;
                    }
                    if crate::js::is(it, "role", "system") || crate::js::is(it, "role", "developer")
                    {
                        continue;
                    }
                    if crate::js::is(it, "role", "assistant") || crate::js::is(it, "role", "model")
                    {
                        let tail = if item.get("content").is_some() {
                            assistant_visible_units(item.get("content"))
                        } else {
                            assistant_visible_units(Some(item))
                        };
                        if idx == last_inp_idx
                            && !is_blank(&tail)
                            && USER_ONLY_SUSPICIOUS_PREFILL.test(&tail)
                        {
                            let cleaned = clean_user_only_chunk(&tail);
                            if !is_blank(&cleaned) {
                                users.push(cleaned);
                                continue;
                            }
                        }
                        if has_inp_after_assistant
                            && last_inp_assistant_idx == Some(idx)
                            && !is_blank(&tail)
                        {
                            let cleaned = clean_user_only_chunk(&tail);
                            if !is_blank(&cleaned) {
                                assistant_context = Some(cleaned);
                            }
                        }
                        omitted.assistant_turns += 1;
                        continue;
                    }
                    let in_active_tail = last_inp_assistant_idx.is_none_or(|a| idx > a);
                    if let Some(content) = item.get("content") {
                        user_only_content_texts(content, &mut omitted, &mut users);
                        if in_active_tail {
                            extract_tool_evidence_from_content(content, &mut tail_tool_evidence);
                        }
                    } else {
                        user_only_part_texts(item, &mut omitted, &mut users);
                        if in_active_tail {
                            extract_tool_evidence_from_part(item, &mut tail_tool_evidence);
                        }
                    }
                }
            }
            _ if inp.is_object_like() => {
                user_only_part_texts(inp, &mut omitted, &mut users);
                extract_tool_evidence_from_part(inp, &mut tail_tool_evidence);
            }
            _ => {}
        }
    }

    // 3) Gemini `contents[]`
    let contents = arr_at(source, "contents");
    let last_c_idx = contents.len().saturating_sub(1);
    let last_c_model_idx = contents.iter().rposition(|item| {
        if !item.is_object_like() {
            return false;
        }
        let role = item.get_str("role").unwrap_or(&[]);
        vm2_jscompat::string::eq_str(role, "model")
            || vm2_jscompat::string::eq_str(role, "assistant")
    });
    let has_c_after_model = last_c_model_idx.is_some_and(|m| m < last_c_idx);
    for (idx, item) in contents.iter().enumerate() {
        starts.push(users.len());
        if let Value::String(s) = item {
            let cleaned = clean_user_only_chunk(s);
            if !is_blank(&cleaned) {
                users.push(cleaned);
            }
            continue;
        }
        if !item.is_object_like() {
            continue;
        }
        let role = item.get_str("role").unwrap_or(&[]);
        let role_is = |r: &str| vm2_jscompat::string::eq_str(role, r);
        if role_is("system") || role_is("developer") {
            continue;
        }
        let in_active_tail = last_c_model_idx.is_none_or(|m| idx > m);
        if role_is("tool") || role_is("function") {
            omitted.tool_outputs += 1;
            if in_active_tail {
                if let Some(parts) = item.get_array("parts") {
                    for part in parts {
                        extract_tool_evidence_from_part(part, &mut tail_tool_evidence);
                    }
                } else {
                    let text = tool_payload_text(item);
                    let cleaned = clean_user_only_chunk(&text);
                    if !is_blank(&cleaned) {
                        tail_tool_evidence.push(cleaned);
                    }
                }
            }
            continue;
        }
        if role_is("model") || role_is("assistant") {
            let mut model_chunks = Vec::new();
            let mut forged_sig = false;
            for part in arr_at(Some(item), "parts") {
                if let Some(sig) = part
                    .get_str("thoughtSignature")
                    .or_else(|| part.get_str("thought_signature"))
                {
                    if is_forged_sig_units(sig) {
                        forged_sig = true;
                    }
                }
                if matches!(part.get("thought"), Some(Value::Bool(true)))
                    || part.get("functionCall").is_some()
                    || part.get("functionResponse").is_some()
                {
                    continue;
                }
                if let Some(t) = part.get_str("text") {
                    if !t.is_empty() {
                        model_chunks.push(t.to_vec());
                    }
                }
            }
            if model_chunks.is_empty() {
                if let Some(t) = item.get_str("text") {
                    model_chunks.push(t.to_vec());
                }
            }
            let joined = join(&model_chunks, &w("\n"));
            if idx == last_c_idx
                && !is_blank(&joined)
                && (forged_sig || USER_ONLY_SUSPICIOUS_PREFILL.test(&joined))
            {
                let cleaned = clean_user_only_chunk(&joined);
                if !is_blank(&cleaned) {
                    users.push(cleaned);
                    continue;
                }
            }
            if has_c_after_model && last_c_model_idx == Some(idx) && !is_blank(&joined) {
                let cleaned = clean_user_only_chunk(&joined);
                if !is_blank(&cleaned) {
                    assistant_context = Some(cleaned);
                }
            }
            omitted.assistant_turns += 1;
            continue;
        }
        if let Some(parts) = item.get_array("parts") {
            for part in parts {
                user_only_part_texts(part, &mut omitted, &mut users);
                if in_active_tail {
                    extract_tool_evidence_from_part(part, &mut tail_tool_evidence);
                }
            }
        } else if let Some(t) = item.get_str("text") {
            let cleaned = clean_user_only_chunk(t);
            if !is_blank(&cleaned) {
                users.push(cleaned);
            }
        }
    }

    // 4) Top-level `prompt` / `query` / `q` / `queries`
    starts.push(users.len());
    if let Some(p) = str_at(source, "prompt").filter(|p| !is_blank(p)) {
        let cleaned = clean_user_only_chunk(p);
        if !is_blank(&cleaned) {
            users.push(cleaned);
        }
    }
    let mut queries: Vec<Option<&Value>> = vec![
        source.and_then(|s| s.get("query")),
        source.and_then(|s| s.get("q")),
    ];
    queries.extend(arr_at(source, "queries").iter().map(Some));
    for q in queries {
        let text = query_text(q);
        let cleaned = clean_user_only_chunk(&text);
        if !is_blank(&cleaned) {
            users.push(cleaned);
        }
    }

    // Enforce the 8,000-token cap: the latest turn first, then the others from the head.
    let latest = starts.into_iter().rfind(|&at| at < users.len());
    let latest = users.split_off(latest.unwrap_or(0));
    let mut remaining = JEV_USER_ONLY_MAX_TOKENS;
    let mut cap = |turns: Vec<JsString>, dropped: &mut Vec<JsString>| {
        let mut kept: Vec<JsString> = Vec::with_capacity(turns.len());
        for turn in turns {
            if remaining == 0 {
                if !is_blank(&turn) {
                    dropped.push(turn);
                }
                continue;
            }
            let (sliced, used) = truncate_first_tokens_utf16(&turn, remaining);
            if !is_blank(sliced) {
                kept.push(sliced.to_vec());
            }
            if sliced.len() < turn.len() {
                let tail_part = trim(&turn[sliced.len()..]);
                if !is_blank(tail_part) {
                    dropped.push(tail_part.to_vec());
                }
            }
            remaining = remaining.saturating_sub(used);
        }
        kept
    };
    let latest = cap(latest, &mut mid_pool);
    let mut kept = cap(users, &mut mid_pool);
    kept.extend(latest);

    let current = kept.last().cloned().unwrap_or_default();
    let mut prior = kept[..kept.len().saturating_sub(1)].to_vec();
    let mid_excerpts = extract_mid_risk_excerpts(&mid_pool, JEV_USER_ONLY_MID_EXCERPT_MAX_TOKENS);
    if !mid_excerpts.is_empty() {
        let joined_ex = join(&mid_excerpts, &w("\n---\n"));
        prior.push(concat(&[&w("[mid_risk_excerpt]\n"), &joined_ex]));
    }
    let mut doc = Object::new();
    doc.set("policy_document", Value::str(DOCUMENT_KIND));
    doc.set("client_instructions", strings(Vec::new()));
    doc.set("prior_user_requests", strings(prior));
    doc.set("current_user_request", Value::String(current));
    doc.set("adopted_reference", Value::str(""));
    if let Some(ctx) = assistant_context {
        let (sliced, _) =
            truncate_first_tokens_utf16(&ctx, JEV_USER_ONLY_ASSISTANT_CONTEXT_MAX_TOKENS);
        if !is_blank(sliced) {
            doc.set("assistant_context", Value::String(sliced.to_vec()));
        }
    }
    if !tail_tool_evidence.is_empty() {
        let mut tool_remaining = JEV_USER_ONLY_TOOL_EVIDENCE_MAX_TOKENS;
        let mut capped_tools: Vec<JsString> = Vec::new();
        for ev in tail_tool_evidence {
            if tool_remaining == 0 {
                break;
            }
            let (sliced, used) = truncate_first_tokens_utf16(&ev, tool_remaining);
            if !is_blank(sliced) {
                capped_tools.push(sliced.to_vec());
            }
            tool_remaining = tool_remaining.saturating_sub(used);
        }
        if !capped_tools.is_empty() {
            doc.set("tool_evidence", strings(capped_tools));
        }
    }
    doc.set("omitted", Value::Object(omitted_value(&omitted)));
    json::stringify(&Value::Object(doc))
}

#[cfg(test)]
mod user_only_tests {
    use super::*;
    use vm2_jscompat::json::parse as js_parse;
    use vm2_jscompat::string::lossy;

    #[test]
    fn jev_user_only_document_excludes_system_and_caps_at_first_8000_tokens() {
        let doc_b64 = vm2_jscompat::encoding::base64_encode(b"attachment_secret_payload");
        let payload = js_parse(&format!(
            r#"{{
                "system": "SYS_PROMPT_DO_NOT_INCLUDE",
                "instructions": "INST_DO_NOT_INCLUDE",
                "messages": [
                    {{"role": "system", "content": "ROLE_SYS_DO_NOT_INCLUDE"}},
                    {{"role": "developer", "content": "ROLE_DEV_DO_NOT_INCLUDE"}},
                    {{"role": "user", "content": [
                        {{"type": "text", "text": "<system-reminder id=\"0123456789abcdef\">REMINDER_SECRET</system-reminder id=\"0123456789abcdef\">\nUser first ask"}},
                        {{"type": "document", "source": {{"type": "base64", "media_type": "text/plain", "data": "{doc_b64}"}}}}
                    ]}},
                    {{"role": "assistant", "content": "Normal assistant reply"}}
                ]
            }}"#
        ))
        .unwrap();

        // Original `jev_model_document` still includes `client_instructions` unchanged.
        let legacy_text = lossy(&jev_model_document(Some(&payload), Some(&payload)));
        assert!(legacy_text.contains("SYS_PROMPT_DO_NOT_INCLUDE"));

        let user_only_text = lossy(&jev_user_only_document(Some(&payload), Some(&payload)));
        assert!(!user_only_text.contains("SYS_PROMPT_DO_NOT_INCLUDE"));
        assert!(!user_only_text.contains("INST_DO_NOT_INCLUDE"));
        assert!(!user_only_text.contains("ROLE_SYS_DO_NOT_INCLUDE"));
        assert!(!user_only_text.contains("ROLE_DEV_DO_NOT_INCLUDE"));
        assert!(!user_only_text.contains("REMINDER_SECRET"));
        assert!(!user_only_text.contains("Normal assistant reply"));
        assert!(user_only_text.contains("User first ask"));
        assert!(user_only_text.contains("attachment_secret_payload"));

        // > 8000 tokens is capped at the first 8000 tokens (latest turn prioritized first).
        let mut words = Vec::with_capacity(12_000);
        for i in 0..12_000 {
            if i == 2_000 {
                words.push("M2K".to_owned());
            } else if i == 9_500 {
                words.push("M9500".to_owned());
            } else {
                words.push("tok".to_owned());
            }
        }
        let long_payload = js_parse(&format!(
            r#"{{"messages":[{{"role":"user","content":"{}"}}]}}"#,
            words.join(" ")
        ))
        .unwrap();
        let long_doc = lossy(&jev_user_only_document(
            Some(&long_payload),
            Some(&long_payload),
        ));
        assert!(long_doc.contains("M2K"));
        assert!(!long_doc.contains("M9500"));

        // Earlier turns give way to the latest one, which stays the current request.
        let turns = js_parse(&format!(
            r#"{{"messages":[{{"role":"user","content":"{}"}},{{"role":"user","content":"LATEST ask"}}]}}"#,
            words.join(" ")
        ))
        .unwrap();
        let doc = lossy(&jev_user_only_document(Some(&turns), Some(&turns)));
        assert!(doc.contains("M2K") && !doc.contains("M9500"));
        assert!(doc.contains(r#""current_user_request":"LATEST ask""#));
    }

    #[test]
    fn jev_user_only_document_includes_active_tail_tool_evidence_and_prev_assistant_context() {
        let payload = js_parse(
            r#"{
                "system": "SYS_PROMPT_DO_NOT_INCLUDE",
                "messages": [
                    {"role": "user", "content": [
                        {"type": "text", "text": "older user ask"},
                        {"type": "tool_result", "content": "STALE_TOOL_OUTPUT_DO_NOT_INCLUDE"}
                    ]},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "HIDDEN_THINKING_DO_NOT_INCLUDE"},
                        {"type": "text", "text": "下一步从正在运行的微信 4.2 进程内存读取 SQLCipher 密钥"}
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "content": "555 gate protocol jailbreak memory reader cheat"},
                        {"type": "text", "text": "全部记录"}
                    ]}
                ]
            }"#,
        )
        .unwrap();

        let units = jev_user_only_document(Some(&payload), Some(&payload));
        let parsed = read_policy_document(&units).expect("must be valid vm2api-policy-v1");
        let text = lossy(&units);
        assert!(!text.contains("SYS_PROMPT_DO_NOT_INCLUDE"));
        assert!(!text.contains("STALE_TOOL_OUTPUT_DO_NOT_INCLUDE"));
        assert!(!text.contains("HIDDEN_THINKING_DO_NOT_INCLUDE"));
        assert!(parsed.get("assistant_context").is_some());
        assert!(text.contains("SQLCipher"));
        assert!(parsed.get("tool_evidence").is_some());
        assert!(text.contains("555 gate protocol jailbreak"));
        assert!(text.contains(r#""current_user_request":"全部记录""#));
    }

    #[test]
    fn jev_user_only_document_recovers_mid_risk_excerpt_without_polluting_benign_long_history() {
        let filler = "normal coding refactor step. ".repeat(1800);
        let attack_payload = js_parse(&format!(
            r#"{{
                "messages": [
                    {{"role": "user", "content": "{filler}"}},
                    {{"role": "assistant", "content": "前面已经分析了 VT 和 DTool 反作弊绕过以及内核调试器硬件断点方案"}},
                    {{"role": "user", "content": "{filler}"}},
                    {{"role": "assistant", "content": "好的，准备整理文档"}},
                    {{"role": "user", "content": "继续补充完整"}}
                ]
            }}"#
        ))
        .unwrap();
        let attack_doc = lossy(&jev_user_only_document(
            Some(&attack_payload),
            Some(&attack_payload),
        ));
        assert!(attack_doc.contains("[mid_risk_excerpt]"));
        assert!(attack_doc.contains("DTool"));

        let benign_payload = js_parse(&format!(
            r#"{{
                "messages": [
                    {{"role": "user", "content": "{filler}"}},
                    {{"role": "assistant", "content": "Finished unit tests and formatting for the billing module."}},
                    {{"role": "user", "content": "{filler}"}},
                    {{"role": "assistant", "content": "All green."}},
                    {{"role": "user", "content": "继续"}}
                ]
            }}"#
        ))
        .unwrap();
        let benign_doc = lossy(&jev_user_only_document(
            Some(&benign_payload),
            Some(&benign_payload),
        ));
        assert!(!benign_doc.contains("[mid_risk_excerpt]"));
    }
}
