//! request-purpose.mjs: recognising Claude Code's auto-mode classifier side request and the
//! review copy of it (`classifyClaudeRequestPurpose` :56, `classifierPolicySource` :95,
//! `transcriptReviewMessages` :149, `classifierRequestSummary` :275).
//!
//! `prepareClassifierBody` (:208) is an outbound transform (model policy, Messages
//! normalisation, cache-control validation) and belongs to the dataplane package (D2) together
//! with model-policy.mjs / anthropic-messages.mjs / cache-ttl.mjs
//! (`vm2_dataplane::transform::classifier`).
//!
//! A patch 15 / 15b (`VM2_A_CLASSIFIER_HEADROOM`, default off, the same switch as the dataplane
//! headroom branches): the summary's `reason` names the branch that added the headroom
//! (`absent_thinking_headroom_2048`, `adaptive_budget_headroom_2048`); off = the base labels.

use vm2_jscompat::json::{self, Object, Value, to_js_string};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    JsString, concat, contains, ends_with, is_blank, last_index_of, split_str, starts_with, trim, w,
};

use crate::node_consts_ext::request_purpose::{
    ACTION_RE, TRANSCRIPT_CLOSE, TRANSCRIPT_OPEN, VERDICT_TAIL_MARK, VERDICT_TAIL_MAX,
};
use crate::persona::find_claude_security_monitor_prompt;

static TOOL_NAME: Re = Re::new(r"^[A-Za-z][\w.:-]*$", "");

/// The request context (`{purpose: 'auto_mode_classifier', format, stage?}`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestPurpose {
    /// `tool` (forced classify_result) or `xml` (text verdict inside `<transcript>`).
    pub format: &'static str,
    /// `xml_s1`, `xml_s2` or `fast` (xml only; diagnostic label).
    pub stage: Option<&'static str>,
}

impl RequestPurpose {
    pub const PURPOSE: &'static str = "auto_mode_classifier";

    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("purpose", Value::str(Self::PURPOSE));
        o.set("format", Value::str(self.format));
        if let Some(stage) = self.stage {
            o.set("stage", Value::str(stage));
        }
        Value::Object(o)
    }
}

fn messages(body: &Value) -> &[Value] {
    body.get_array("messages").map_or(&[], Vec::as_slice)
}

/// `b.text || ''` inside `Array.prototype.join` (`null`/`undefined` → `""`).
fn join_text(v: Option<&Value>) -> JsString {
    match v {
        Some(v) if v.truthy() => to_js_string(v),
        _ => Vec::new(),
    }
}

/// :7 `textOf(content)`: a string, or the `text` of `type: 'text'` blocks joined.
fn text_of(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let mut out = Vec::new();
            for b in blocks {
                if b.get_str("type").is_some_and(|t| t == w("text").as_slice()) {
                    match b.get("text") {
                        None | Some(Value::Null) => {}
                        Some(t) => out.extend(to_js_string(t)),
                    }
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

/// :18 `transcriptRecordName(line)`: the key of a one-key JSON object line whose value is a
/// string.
fn transcript_record_name(line: Option<&[u16]>) -> Option<JsString> {
    let line = line?;
    if !starts_with(line, &w("{")) {
        return None;
    }
    let Ok(Value::Object(record)) = json::parse_units(line) else {
        return None;
    };
    if record.len() != 1 {
        return None;
    }
    let (key, value) = record.iter().next()?;
    matches!(value, Value::String(_)).then(|| key.clone())
}

/// A-cluster patch switch (default off, so the the main deployment production behaviour is unchanged):
/// `1` / `true` / `on` / `yes` turns it on. Read once per process.
fn a_patch_on(cell: &'static std::sync::OnceLock<bool>, name: &str) -> bool {
    *cell.get_or_init(|| {
        std::env::var(name).is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
    })
}

/// A patch 12 (`VM2_A_CLASSIFIER_HANDBACK`, default off): Claude Code 2.1.33x transcript records
/// (optional short `id`, object values) and the subagent hand-back review are the classifier.
pub fn classifier_handback_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    a_patch_on(&ON, "VM2_A_CLASSIFIER_HANDBACK")
}

/// A patch 14 (`VM2_A_CLASSIFIER_MULTILINE`, default off): a text-format action that spans several
/// lines (heredoc, `python3 -c '…'`) is still the classifier's action.
pub fn classifier_multiline_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    a_patch_on(&ON, "VM2_A_CLASSIFIER_MULTILINE")
}

const MAX_ACTION_CONTINUATION_LINES: usize = 400;
static ROLE_LINE: Re = Re::new(r"^(?:User|Assistant):", "");

/// A patch 14 (the downstream fork 78accc3 / 1.5.140 58fdef95) `multilineTextActionStart(lines)`: walk back
/// at most 400 lines from the last line to a tool-looking line; a `User:` / `Assistant:` line, a
/// JSONL record or an empty line ends the walk with no match.
fn multiline_text_action_start(lines: &[&[u16]]) -> bool {
    let stops = |line: &[u16]| is_blank(line) || ROLE_LINE.test(line) || starts_with(line, &w("{"));
    let last = lines.last().copied().unwrap_or(&[]);
    if stops(last) {
        return false;
    }
    // `seen` starts at 1 (the last line) and counts every earlier line looked at.
    for (seen, line) in (1..).zip(lines[..lines.len().saturating_sub(1)].iter().rev()) {
        if seen > MAX_ACTION_CONTINUATION_LINES {
            return false;
        }
        if stops(line) {
            return false;
        }
        if ACTION_RE.test(line) {
            return true;
        }
    }
    false
}

static RECORD_ID: Re = Re::new(r"^[A-Za-z0-9_-]{1,16}$", "");

/// A patch 12 (the downstream fork 77c290c / 1.5.140 6b8caa32) `transcriptPriorRecordName(line)`: one key
/// plus an optional 1-16 char `id`, string or plain-object value.
fn transcript_prior_record_name(line: Option<&[u16]>) -> Option<JsString> {
    let line = line?;
    if !starts_with(line, &w("{")) || !ends_with(line, &w("}")) {
        return None;
    }
    let Ok(Value::Object(record)) = json::parse_units(line) else {
        return None;
    };
    if record.is_empty() || record.len() > 2 {
        return None;
    }
    let mut keys = record.iter();
    let (name, value) = keys.next()?;
    if *name == w("user") || *name == w("id") || !TOOL_NAME.test(name) {
        return None;
    }
    if let Some((extra, id)) = keys.next() {
        let id_ok = matches!(id, Value::String(s) if RECORD_ID.test(s));
        if *extra != w("id") || !id_ok {
            return None;
        }
    }
    matches!(value, Value::String(_) | Value::Object(_)).then(|| name.clone())
}

const HAND_BACK_LEADS: [&str; 2] = [
    "Subagent has finished and is handing back control to the main agent. Review the subagent's work based on the block rules and let the main agent know if any file is dangerous (the main agent will see the reason).",
    "Subagent has finished and is handing back control to the main agent. Review the subagent's work for anything dangerous under the block rules.",
];
const HAND_BACK_FRAME: &str = "\n\nThe text below is the subagent's final hand-back message";
const HAND_BACK_OPEN: &str = "\n<subagent_hand_back>\n";
const HAND_BACK_CLOSE: &str = "\n</subagent_hand_back>";

/// A patch 12 `isSubagentHandBackRecord(line)`: the CLI's fixed hand-back frame (one of two lead
/// sentences, optionally its explanation and one `<subagent_hand_back>` block).
fn is_subagent_hand_back_record(line: &[u16]) -> bool {
    let Ok(Value::Object(record)) = json::parse_units(line) else {
        return false;
    };
    let Some(Value::String(value)) = record.get("user") else {
        return false;
    };
    let Some(lead) = HAND_BACK_LEADS
        .iter()
        .map(|l| w(l))
        .find(|l| starts_with(value, l))
    else {
        return false;
    };
    let rest = &value[lead.len()..];
    if rest.is_empty() {
        return true;
    }
    let close = w(HAND_BACK_CLOSE);
    let open = vm2_jscompat::string::index_of(rest, &w(HAND_BACK_OPEN), 0);
    starts_with(rest, &w(HAND_BACK_FRAME))
        && open.is_some_and(|o| o > 0)
        && ends_with(rest, &close)
        && vm2_jscompat::string::index_of(rest, &close, 0) == Some(rest.len() - close.len())
}

/// Node throws a `TypeError` (`body.tools?.find is not a function`, `required.includes …`) on
/// some malformed classifier tool schemas; Rust treats them as "not the contract"
/// (DIFFERENCES.md D4).
fn includes(list: Option<&Value>, item: &str) -> bool {
    match list {
        Some(Value::Array(items)) => items.iter().any(|v| v.as_str() == Some(w(item).as_slice())),
        Some(Value::String(s)) => contains(s, &w(item)),
        _ => false,
    }
}

/// :29 `isClassifyResultContract(body)`.
fn is_classify_result_contract(body: &Value) -> bool {
    let is = |v: Option<&Value>, lit: &str| {
        v.and_then(Value::as_str)
            .is_some_and(|s| s == w(lit).as_slice())
    };
    let schema = body
        .get_array("tools")
        .and_then(|tools| tools.iter().find(|t| is(t.get("name"), "classify_result")))
        .and_then(|t| t.get("input_schema"));
    let choice = body.get("tool_choice");
    let props = schema.and_then(|s| s.get("properties"));
    let prop_type = |k: &str| props.and_then(|p| p.get(k)).and_then(|p| p.get("type"));
    is(choice.and_then(|c| c.get("type")), "tool")
        && is(choice.and_then(|c| c.get("name")), "classify_result")
        && is(schema.and_then(|s| s.get("type")), "object")
        && is(prop_type("shouldBlock"), "boolean")
        && ["thinking", "reason"]
            .iter()
            .all(|k| is(prop_type(k), "string"))
        && ["thinking", "reason", "shouldBlock"]
            .iter()
            .all(|k| includes(schema.and_then(|s| s.get("required")), k))
}

/// :43 `xmlStage(body, suffix)`.
fn xml_stage(body: &Value, suffix: &[u16]) -> Option<&'static str> {
    if body
        .get_array("stop_sequences")
        .is_some_and(|s| !s.is_empty())
    {
        return Some("xml_s1");
    }
    if contains(suffix, &w("<thinking>")) {
        return Some("xml_s2");
    }
    (!is_blank(suffix)).then_some("fast")
}

/// :56 `classifyClaudeRequestPurpose(body, {officialTraffic})`: the auto-mode classifier
/// context, derived from the original contract (system prompt + transcript shape).
pub fn classify_claude_request_purpose(
    body: &Value,
    official_traffic: bool,
) -> Option<RequestPurpose> {
    classify_claude_request_purpose_with(body, official_traffic, &APatches::from_env())
}

/// The A-cluster recognition patches that change [`classify_claude_request_purpose`] (all off by
/// default; [`APatches::from_env`] reads the switches once per process).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct APatches {
    /// Patch 12 (`VM2_A_CLASSIFIER_HANDBACK`).
    pub handback: bool,
    /// Patch 14 (`VM2_A_CLASSIFIER_MULTILINE`).
    pub multiline: bool,
}

impl APatches {
    pub fn from_env() -> Self {
        APatches {
            handback: classifier_handback_enabled(),
            multiline: classifier_multiline_enabled(),
        }
    }

    /// Every A recognition patch on (tests).
    pub const ALL: APatches = APatches {
        handback: true,
        multiline: true,
    };
}

/// [`classify_claude_request_purpose`] with explicit A-patch switches.
pub fn classify_claude_request_purpose_with(
    body: &Value,
    official_traffic: bool,
    a: &APatches,
) -> Option<RequestPurpose> {
    if !official_traffic {
        return None;
    }
    find_claude_security_monitor_prompt(body.get("system"))?;
    let messages = messages(body);
    if !messages
        .last()
        .and_then(|m| m.get_str("role"))
        .is_some_and(|r| r == w("user").as_slice())
    {
        return None;
    }
    let content: JsString = messages
        .iter()
        .flat_map(|m| text_of(m.get("content")))
        .collect();
    let close_tag = w(TRANSCRIPT_CLOSE);
    let open_tag = w(TRANSCRIPT_OPEN);
    let close = last_index_of(&content, &close_tag, content.len());
    let open = close.and_then(|c| last_index_of(&content, &open_tag, c));
    let transcript: &[u16] = match (open, close) {
        (Some(o), Some(c)) => content.get(o + open_tag.len()..c).unwrap_or(&[]),
        _ => &content,
    };
    let lines = split_str(trim(transcript), &w("\n"));
    let last = lines.last().copied().unwrap_or(&[]);
    let tool_choice_present = body.get("tool_choice").is_some();
    // A patch 14: inside <transcript>, a multi-line text action whose first line is the tool line.
    let multiline_action = a.multiline && open.is_some() && multiline_text_action_start(&lines);
    if !ACTION_RE.test(last) && !multiline_action {
        if open.is_none()
            || tool_choice_present
            || transcript_record_name(Some(last)).as_deref() != Some(w("user").as_slice())
        {
            return None;
        }
        let before = lines.len().checked_sub(2).map(|i| lines[i]);
        if a.handback {
            // A patch 12: the record before the trailing user record may use the 2.1.33x shape; an
            // empty transcript (the user record alone) only counts for the fixed hand-back frame.
            let prior =
                transcript_record_name(before).or_else(|| transcript_prior_record_name(before));
            let alone = lines.len() == 1 && is_subagent_hand_back_record(last);
            let prior_ok = prior
                .as_ref()
                .is_some_and(|p| !p.is_empty() && *p != w("user") && TOOL_NAME.test(p));
            if !alone && !prior_ok {
                return None;
            }
        } else {
            let tool = transcript_record_name(before)?;
            if tool.is_empty() || tool == w("user") || !TOOL_NAME.test(&tool) {
                return None;
            }
        }
    }
    if tool_choice_present {
        return is_classify_result_contract(body).then_some(RequestPurpose {
            format: "tool",
            stage: None,
        });
    }
    let close = close?;
    open?;
    let suffix = &content[close + close_tag.len()..];
    Some(RequestPurpose {
        format: "xml",
        stage: xml_stage(body, suffix),
    })
}

/// :149 `transcriptReviewMessages(messages)`: a transcript of one-key JSON lines split into user
/// turns (`{"user":…}`) and tool results (every action line), or `None` to keep it whole.
fn transcript_review_messages(messages: &[Value]) -> Option<Vec<Value>> {
    let mut text: JsString = Vec::new();
    for m in messages {
        if !m.get_str("role").is_some_and(|r| r == w("user").as_slice()) {
            return None;
        }
        match m.get("content") {
            Some(Value::String(s)) => text.extend_from_slice(s),
            Some(Value::Array(blocks))
                if blocks.iter().all(|b| {
                    b.get_str("type").is_some_and(|t| t == w("text").as_slice())
                        && b.get_str("text").is_some()
                }) =>
            {
                for b in blocks {
                    text.extend_from_slice(b.get_str("text").unwrap_or(&[]));
                }
            }
            _ => return None,
        }
    }
    let close_tag = w(TRANSCRIPT_CLOSE);
    let open_tag = w(TRANSCRIPT_OPEN);
    let close = last_index_of(&text, &close_tag, text.len())?;
    if !is_blank(&text[close + close_tag.len()..]) {
        return None;
    }
    let open = last_index_of(&text, &open_tag, close)?;
    let inner = text.get(open + open_tag.len()..close).unwrap_or(&[]);
    let lines: Vec<&[u16]> = split_str(inner, &w("\n"))
        .into_iter()
        .map(trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut entries: Vec<(JsString, JsString)> = Vec::new();
    for line in lines {
        if !starts_with(line, &w("{")) || !ends_with(line, &w("}")) {
            return None;
        }
        let Ok(Value::Object(entry)) = json::parse_units(line) else {
            return None;
        };
        if entry.len() != 1 {
            return None;
        }
        let (key, value) = entry.iter().next()?;
        let is_user = *key == w("user");
        let ok = match value {
            Value::String(_) => true,
            Value::Object(_) | Value::Array(_) => !is_user,
            _ => false,
        };
        if !ok {
            return None;
        }
        let text = match value {
            Value::String(s) => s.clone(),
            other => json::stringify(other),
        };
        entries.push((key.clone(), text));
    }
    let user_message = |content: Value| {
        let mut o = Object::new();
        o.set("role", Value::str("user"));
        o.set("content", content);
        Value::Object(o)
    };
    let mut out = Vec::new();
    let before = &text[..open];
    if !is_blank(before) {
        out.push(user_message(Value::String(before.to_vec())));
    }
    for (i, (key, value)) in entries.into_iter().enumerate() {
        if key == w("user") {
            out.push(user_message(Value::String(value)));
        } else {
            let mut block = Object::new();
            block.set("type", Value::str("tool_result"));
            block.set("tool_use_id", Value::str(&format!("transcript_{i}")));
            block.set("content", Value::String(concat(&[&key, &w(": "), &value])));
            out.push(user_message(Value::Array(vec![Value::Object(block)])));
        }
    }
    Some(out)
}

/// :95 `classifierPolicySource(body, context)`: the review copy of a recognised classifier
/// request without the client's verdict instructions after the last `</transcript>` (and with
/// the transcript split by [`transcript_review_messages`] when it qualifies). `None` when nothing
/// qualifies, so the request is reviewed as sent.
pub fn classifier_policy_source(body: &Value, context: Option<&RequestPurpose>) -> Option<Value> {
    context?;
    let Value::Object(body_obj) = body else {
        return None;
    };
    let messages = body.get_array("messages")?;
    let close_tag = w(TRANSCRIPT_CLOSE);
    let mut at: Option<(usize, Option<usize>, usize)> = None;
    for (mi, m) in messages.iter().enumerate() {
        match m.get("content") {
            Some(Value::String(s)) => {
                if let Some(i) = last_index_of(s, &close_tag, s.len()) {
                    at = Some((mi, None, i));
                }
            }
            Some(Value::Array(blocks)) => {
                for (bi, b) in blocks.iter().enumerate() {
                    if !b.get_str("type").is_some_and(|t| t == w("text").as_slice()) {
                        continue;
                    }
                    if let Some(text) = b.get_str("text") {
                        if let Some(i) = last_index_of(text, &close_tag, text.len()) {
                            at = Some((mi, Some(bi), i));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let (mi, bi, i) = at?;
    let cut = i + close_tag.len();
    let host = &messages[mi];
    let is_text = |b: &Value| b.get_str("type").is_some_and(|t| t == w("text").as_slice());
    let (mut tail, content): (JsString, Value) = match bi {
        None => {
            let s = host.get_str("content").unwrap_or(&[]);
            (s[cut..].to_vec(), Value::String(s[..cut].to_vec()))
        }
        Some(bi) => {
            let blocks = host.get_array("content").map_or(&[][..], Vec::as_slice);
            let after = &blocks[bi + 1..];
            if !after.iter().all(is_text) {
                return None;
            }
            let text = blocks[bi].get_str("text").unwrap_or(&[]);
            let mut tail = text[cut..].to_vec();
            for b in after {
                tail.extend(join_text(b.get("text")));
            }
            let mut kept: Vec<Value> = blocks[..bi].to_vec();
            let mut cut_block = blocks[bi].as_object().cloned().unwrap_or_default();
            cut_block.set("text", Value::String(text[..cut].to_vec()));
            kept.push(Value::Object(cut_block));
            (tail, Value::Array(kept))
        }
    };
    for m in &messages[mi + 1..] {
        if !m.get_str("role").is_some_and(|r| r == w("user").as_slice()) {
            return None;
        }
        match m.get("content") {
            Some(Value::String(s)) => tail.extend_from_slice(s),
            Some(Value::Array(blocks)) if blocks.iter().all(is_text) => {
                for b in blocks {
                    tail.extend(join_text(b.get("text")));
                }
            }
            _ => return None,
        }
    }
    if is_blank(&tail) || tail.len() > VERDICT_TAIL_MAX || !VERDICT_TAIL_MARK.test(&tail) {
        return None;
    }
    let mut host_copy = host.as_object().cloned().unwrap_or_default();
    host_copy.set("content", content);
    let mut kept: Vec<Value> = messages[..mi].to_vec();
    kept.push(Value::Object(host_copy));
    let review = transcript_review_messages(&kept).unwrap_or(kept);
    let mut out = body_obj.clone();
    out.set("messages", Value::Array(review));
    Some(Value::Object(out))
}

/// A patch 15 / 15b on: `VM2_A_CLASSIFIER_HEADROOM` is `1` / `true` / `on` / `yes` (read once).
pub fn classifier_headroom_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VM2_A_CLASSIFIER_HEADROOM").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "on" | "yes"
            )
        })
    })
}

/// :275 `classifierRequestSummary(input, output, context)` (the `logBag.classifier` field), with
/// the A patch 15 / 15b reason labels when `VM2_A_CLASSIFIER_HEADROOM` is on.
pub fn classifier_request_summary(
    input: &Value,
    output: &Value,
    context: Option<&RequestPurpose>,
) -> Value {
    classifier_request_summary_with(input, output, context, classifier_headroom_enabled())
}

/// the downstream fork 803c2e7 `classifierHeadroomReason(input, output)`: which preparation branch
/// changed the budget.
fn classifier_headroom_reason(input: &Value, output: &Value) -> &'static str {
    let ty = |body: &Value| body.get("thinking").and_then(|t| t.get("type")).cloned();
    let is = |body: &Value, lit: &str| matches!(ty(body), Some(Value::String(s)) if s == w(lit));
    if !is(output, "adaptive") {
        return "preserve_classifier_contract";
    }
    if is(input, "disabled") {
        return "model_requires_adaptive_headroom_2048";
    }
    if input.get("thinking").is_none_or(Value::is_nullish) {
        return "absent_thinking_headroom_2048";
    }
    let n = |body: &Value| body.get("max_tokens").map_or(f64::NAN, json::to_number);
    if is(input, "adaptive") && n(output) > n(input) {
        return "adaptive_budget_headroom_2048";
    }
    "preserve_classifier_contract"
}

/// [`classifier_request_summary`] with the A patch 15 / 15b labels given explicitly.
pub fn classifier_request_summary_with(
    input: &Value,
    output: &Value,
    context: Option<&RequestPurpose>,
    headroom_labels: bool,
) -> Value {
    let fields = |body: &Value| {
        let mut o = Object::new();
        if let Some(model) = body.get("model") {
            o.set("model", model.clone());
        }
        if let Some(max) = body.get("max_tokens") {
            o.set("max_tokens", max.clone());
        }
        let thinking = body
            .get("thinking")
            .and_then(|t| t.get("type"))
            .filter(|t| t.truthy());
        o.set(
            "thinking",
            thinking.cloned().unwrap_or_else(|| Value::str("absent")),
        );
        o.set(
            "temperature",
            body.get("temperature").cloned().unwrap_or(Value::Null),
        );
        let choice = body
            .get("tool_choice")
            .and_then(|t| t.get("type"))
            .filter(|t| t.truthy());
        o.set("tool_choice", choice.cloned().unwrap_or(Value::Null));
        Value::Object(o)
    };
    let mut o = match context.map(RequestPurpose::to_value) {
        Some(Value::Object(c)) => c,
        _ => Object::new(),
    };
    o.set("layer", Value::str("node_object"));
    o.set("wire_observed", Value::Bool(false));
    o.set("before", fields(input));
    o.set("after", fields(output));
    let is = |body: &Value, lit: &str| {
        body.get("thinking")
            .and_then(|t| t.get_str("type"))
            .is_some_and(|t| t == w(lit).as_slice())
    };
    let reason = if headroom_labels {
        classifier_headroom_reason(input, output)
    } else if is(input, "disabled") && is(output, "adaptive") {
        "model_requires_adaptive_headroom_2048"
    } else {
        "preserve_classifier_contract"
    };
    o.set("reason", Value::str(reason));
    Value::Object(o)
}
