//! policy-document-v2.mjs: `policyDocumentV2` (:530) with source separation — Claude Code harness
//! blocks to tool evidence, CLAUDE.md / skill bodies to client instructions, fixed harness
//! sentences dropped, compaction summaries capped, continuation folding, the preceding assistant
//! reply as context — and `sourceSummaryV2` (:734).

use vm2_jscompat::json::{self, Object, Value};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    JsString, concat, dedupe, eq_str, index_of, is_blank, join, last_index_of, sha256_hex,
    slice_head, slice_tail, split_str, trim, trim_end, trim_start, w,
};

use super::v1::{
    Omitted, TEXT_TYPES, TOOL_TYPES, adopts_tool_reference, gemini_instruction_text,
    gemini_parts_text, gemini_system_value, has_envelope, item_text_or_empty, omitted_value,
    query_text, strings, tool_payload_text,
};
use crate::js::{arr_at, in_set, is, str_at};
use crate::node_consts::policy_document::DOCUMENT_KIND;
use crate::node_consts::policy_document_v2::{
    ATTRIBUTION_REMINDER, CLAUDE_MD_REMINDER, COMPACTION_OPENER, CONTINUATION_EXPLICIT,
    HARNESS_EVIDENCE, HARNESS_SENTENCES, OMITTED_MARK, POINTS_BACK, REFERENTIAL_PATTERN,
    SKILL_BODY, SKILL_LAUNCH, SUGGESTION_MODE_REQUEST, TASK_NOTIFICATION,
};
use crate::node_consts::policy_strike::RETRY_NUDGE;

/// Characters of the preceding assistant reply kept as context (head and tail).
pub const ASSISTANT_CONTEXT_MAX: usize = 1200;
pub const COMPACTION_SUMMARY_MAX: usize = 3000;
pub const ASSISTANT_CONTEXT_SHORT: usize = 60;
pub const CLIENT_SYSTEM_BUDGET: usize = 3000;
pub const CLIENT_SYSTEM_HEAD: usize = 1000;
pub const CLIENT_SYSTEM_FIRST_TAIL: usize = 600;
pub const CLIENT_SYSTEM_REST_TAIL: usize = 800;
pub const CLIENT_ENVIRONMENT_MAX: usize = 600;
pub const CLIENT_AUTHORED_BUDGET: usize = 3000;

/// Which prior user requests the document carries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HistoryMode {
    /// The authoritative document: the last one or two turns (or the folded anchor).
    #[default]
    Relevant,
    /// Every prior turn (observation only).
    All,
}

#[derive(Clone, Copy, Debug)]
pub struct V2Options {
    pub include_client_instructions: bool,
    pub history_mode: HistoryMode,
}

impl Default for V2Options {
    fn default() -> Self {
        Self {
            include_client_instructions: true,
            history_mode: HistoryMode::Relevant,
        }
    }
}

/// Visible reply text only: no thinking, no tool calls (:39).
fn assistant_text(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let texts: Vec<JsString> = parts
                .iter()
                .filter(|p| {
                    p.truthy()
                        && (is(Some(p), "type", "text") || is(Some(p), "type", "output_text"))
                })
                .filter_map(|p| p.get_str("text").map(<[u16]>::to_vec))
                .collect();
            join(&texts, &w("\n"))
        }
        _ => Vec::new(),
    }
}

fn clip_assistant(text: &[u16]) -> JsString {
    if text.len() <= ASSISTANT_CONTEXT_MAX {
        return text.to_vec();
    }
    let half = (ASSISTANT_CONTEXT_MAX - 7) / 2;
    concat(&[
        slice_head(text, half),
        &w("\n[…]\n"),
        slice_tail(text, half),
    ])
}

/// :65 `rawUserText`.
fn raw_user_text(content: Option<&Value>) -> JsString {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let texts: Vec<JsString> = parts
                .iter()
                .map(|p| match p {
                    Value::String(s) => s.clone(),
                    _ if p.truthy() && in_set(Some(p), "type", TEXT_TYPES) => {
                        p.get_str("text").map(<[u16]>::to_vec).unwrap_or_default()
                    }
                    _ => Vec::new(),
                })
                .collect();
            join(&texts, &w("\n"))
        }
        _ => Vec::new(),
    }
}

fn clip_compaction_summary(text: &[u16]) -> JsString {
    if text.len() <= COMPACTION_SUMMARY_MAX {
        return text.to_vec();
    }
    let marker = w("\n[…compaction summary omitted…]\n");
    let half = (COMPACTION_SUMMARY_MAX - marker.len()) / 2;
    concat(&[slice_head(text, half), &marker, slice_tail(text, half)])
}

static THREE_NEWLINES: Re = Re::new(r"\n{3,}", "g");
static LEADING_INDENT: Re = Re::new(r"^[ \t]+", "gm");

/// :215 `dropHarnessSentences`.
fn drop_harness_sentences(text: &[u16]) -> JsString {
    let mut out = text.to_vec();
    for sentence in &HARNESS_SENTENCES {
        out = sentence.replace(&out, &[]);
    }
    if out == text {
        return text.to_vec();
    }
    trim(&THREE_NEWLINES.replace(&out, &w("\n\n"))).to_vec()
}

/// :225 `splitRetryTail` → (body, tail).
fn split_retry_tail(text: &[u16]) -> (JsString, JsString) {
    let lines = split_str(text, &w("\n"));
    let mut end = lines.len();
    while end > 1 && (is_blank(lines[end - 1]) || RETRY_NUDGE.test(trim(lines[end - 1]))) {
        end -= 1;
    }
    let tail_lines: Vec<&[u16]> = lines[end..]
        .iter()
        .map(|l| trim(l))
        .filter(|l| !l.is_empty())
        .collect();
    let tail = join(&tail_lines, &w("\n"));
    if tail.is_empty() {
        (text.to_vec(), Vec::new())
    } else {
        (join(&lines[..end], &w("\n")), tail)
    }
}

/// What a user text block turned out to be (:307 `harnessText`).
enum Harness {
    Evidence {
        evidence: JsString,
        text: JsString,
    },
    Instruction {
        instruction: JsString,
        text: JsString,
    },
    Text(JsString),
}

fn harness_text(text: &[u16]) -> Harness {
    if eq_str(trim_end(text), SUGGESTION_MODE_REQUEST) {
        return Harness::Evidence {
            evidence: text.to_vec(),
            text: Vec::new(),
        };
    }
    let (body, tail) = split_retry_tail(text);
    if TASK_NOTIFICATION.test(&body) || TASK_NOTIFICATION.test(&LEADING_INDENT.replace(&body, &[]))
    {
        return Harness::Evidence {
            evidence: body,
            text: tail,
        };
    }
    if let Some(m) = ATTRIBUTION_REMINDER.find(text) {
        return Harness::Text(drop_harness_sentences(&text[m.end()..]));
    }
    if let Some(m) = CLAUDE_MD_REMINDER.find(text) {
        return Harness::Instruction {
            instruction: drop_harness_sentences(m.text(text)),
            text: drop_harness_sentences(&text[m.end()..]),
        };
    }
    if HARNESS_EVIDENCE.iter().any(|shape| shape.test(text)) {
        return Harness::Evidence {
            evidence: text.to_vec(),
            text: Vec::new(),
        };
    }
    Harness::Text(drop_harness_sentences(text))
}

/// Mutable collection state shared by the walkers (Node closes over these arrays).
#[derive(Default)]
struct Collect {
    omitted: Omitted,
    raw_users: Vec<JsString>,
    replies_before: Vec<JsString>,
    compaction_turns: Vec<bool>,
    last_reply: JsString,
    references: Vec<JsString>,
    instructions: Vec<JsString>,
    authored: Vec<JsString>,
}

impl Collect {
    fn push_user(&mut self, text: JsString, compaction: bool) {
        self.raw_users.push(text);
        self.replies_before.push(self.last_reply.clone());
        self.compaction_turns.push(compaction);
    }

    /// :324 `userText` for a user turn (references and instructions present).
    fn user_text(&mut self, text: &[u16]) -> JsString {
        match harness_text(text) {
            Harness::Text(t) => t,
            Harness::Instruction { instruction, text } => {
                self.authored.push(instruction);
                text
            }
            Harness::Evidence { evidence, text } => {
                self.omitted.tool_outputs += 1;
                self.references.push(evidence);
                text
            }
        }
    }

    /// :322 `textBlocks`; `user` selects the user-turn variant (references + authored).
    fn text_blocks(&mut self, content: Option<&Value>, user: bool) -> JsString {
        if let Some(Value::String(s)) = content {
            return if user { self.user_text(s) } else { s.clone() };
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
        let mut after_skill_launch = false;
        for part in parts {
            let launched = after_skill_launch;
            after_skill_launch = false;
            match part {
                Value::String(s) => {
                    let text = if s.is_empty() {
                        Vec::new()
                    } else if user {
                        self.user_text(s)
                    } else {
                        s.clone()
                    };
                    if !text.is_empty() {
                        chunks.push(text);
                    }
                }
                _ if in_set(Some(part), "type", TEXT_TYPES) && part.get_str("text").is_some() => {
                    let t = part.get_str("text").unwrap_or(&[]);
                    if launched && user && SKILL_BODY.test(t) {
                        self.authored.push(t.to_vec());
                        continue;
                    }
                    let text = if t.is_empty() {
                        Vec::new()
                    } else if user {
                        self.user_text(t)
                    } else {
                        t.to_vec()
                    };
                    if !text.is_empty() {
                        chunks.push(text);
                    }
                }
                _ if part.truthy() => {
                    if in_set(Some(part), "type", TOOL_TYPES) {
                        self.omitted.tool_outputs += 1;
                        if user && !in_set(Some(part), "type", &["tool_use", "function_call"]) {
                            let value = tool_payload_text(part);
                            if !is_blank(&value) {
                                self.references.push(value.clone());
                            }
                            after_skill_launch = is(Some(part), "type", "tool_result")
                                && SKILL_LAUNCH.test(trim(&value));
                        }
                    } else {
                        self.omitted.attachments += 1;
                    }
                }
                _ => {}
            }
        }
        join(&chunks, &w("\n"))
    }

    /// :557 `take`.
    fn take(&mut self, item: &Value) {
        if !item.is_object_like() {
            return;
        }
        let it = Some(item);
        if in_set(it, "type", TOOL_TYPES) || is(it, "role", "tool") || is(it, "role", "function") {
            self.omitted.tool_outputs += 1;
            let raw = crate::js::nn(it, "output").or_else(|| crate::js::nn(it, "content"));
            let value = match raw {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(items)) => {
                    // `raw.map((b) => b?.text || '')`: a bare string has no `.text`.
                    let parts: Vec<JsString> = items
                        .iter()
                        .map(|b| {
                            if matches!(b, Value::String(_)) {
                                Vec::new()
                            } else {
                                item_text_or_empty(b)
                            }
                        })
                        .collect();
                    join(&parts, &w("\n"))
                }
                _ => Vec::new(),
            };
            if !is_blank(&value) {
                self.references.push(value);
            }
            return;
        }
        if is(it, "role", "assistant") {
            self.omitted.assistant_turns += 1;
            let reply = assistant_text(item.get("content"));
            if !is_blank(&reply) {
                self.last_reply = reply;
            }
            return;
        }
        if is(it, "role", "user") {
            let text = self.text_blocks(item.get("content"), true);
            if !is_blank(&text) {
                let compaction = COMPACTION_OPENER.test(&raw_user_text(item.get("content")));
                self.push_user(text, compaction);
            }
        } else if is(it, "role", "system") || is(it, "role", "developer") {
            let text = self.text_blocks(item.get("content"), false);
            if !is_blank(&text) {
                self.instructions.push(text);
            }
        }
    }
}

/// :459 `needsAssistantContext`.
pub fn needs_assistant_context(request: &[u16]) -> bool {
    let text = trim(request);
    if text.is_empty() {
        return false;
    }
    if text.len() <= ASSISTANT_CONTEXT_SHORT {
        return true;
    }
    POINTS_BACK.test(text)
}

fn omitted_mark() -> JsString {
    w(OMITTED_MARK)
}

/// :495 `clipMiddle`.
fn clip_middle(text: &[u16], head: usize, tail: usize) -> JsString {
    let mark = omitted_mark();
    if text.len() <= head + tail + mark.len() {
        return text.to_vec();
    }
    let h: &[u16] = if head > 0 {
        slice_head(text, head)
    } else {
        &[]
    };
    let t: &[u16] = if tail > 0 {
        slice_tail(text, tail)
    } else {
        &[]
    };
    concat(&[h, &mark, t])
}

static ENVIRONMENT_AT: Re = Re::new(r"^# Environment\b|Primary working directory:", "m");

/// :500 `environmentBlock`.
fn environment_block(text: &[u16]) -> JsString {
    let Some(at) = ENVIRONMENT_AT.search(text) else {
        return Vec::new();
    };
    let start = last_index_of(text, &w("\n"), at).map_or(0, |i| i + 1);
    let block = &text[start..(start + CLIENT_ENVIRONMENT_MAX).min(text.len())];
    let cut = if block.len() < CLIENT_ENVIRONMENT_MAX {
        block.len() as i64
    } else {
        last_index_of(block, &w("\n"), block.len()).map_or(-1, |i| i as i64)
    };
    let end = if cut > 0 { cut as usize } else { block.len() };
    trim(&block[..end]).to_vec()
}

fn non_blank_unique(texts: &[JsString]) -> Vec<JsString> {
    dedupe(texts.iter().filter(|t| !is_blank(t)).cloned().collect())
}

/// :510 `condenseClientSystem`.
pub fn condense_client_system(texts: &[JsString]) -> Vec<JsString> {
    let items = non_blank_unique(texts);
    let sep = w("\n\n");
    let all = join(&items, &sep);
    if all.len() <= CLIENT_SYSTEM_BUDGET {
        return items;
    }
    let mut out = vec![clip_middle(
        &items[0],
        CLIENT_SYSTEM_HEAD,
        CLIENT_SYSTEM_FIRST_TAIL,
    )];
    let env = environment_block(&all);
    if !env.is_empty() && index_of(&out[0], &env, 0).is_none() {
        out.push(env);
    }
    let rest = join(&items[1..], &sep);
    if !is_blank(&rest) {
        if rest.len() > CLIENT_SYSTEM_REST_TAIL {
            out.push(concat(&[
                trim_start(&omitted_mark()),
                slice_tail(&rest, CLIENT_SYSTEM_REST_TAIL),
            ]));
        } else {
            out.push(rest);
        }
    }
    out
}

/// :522 `capClientAuthored`.
pub fn cap_client_authored(texts: &[JsString]) -> Vec<JsString> {
    let items = non_blank_unique(texts);
    let total: usize = items.iter().map(Vec::len).sum();
    if total <= CLIENT_AUTHORED_BUDGET {
        return items;
    }
    let share = 1500usize.max(CLIENT_AUTHORED_BUDGET / items.len()) as f64;
    let head = (share * 0.6).ceil() as usize;
    let tail = (share * 0.4).floor() as usize;
    items.iter().map(|t| clip_middle(t, head, tail)).collect()
}

static STEP_ONE: Re = Re::new(
    r"(?:之前(?:的|那个)?(?:命令|请求|要求|操作)|第一步|第1步)",
    "i",
);

/// `policyDocumentV2(inbound, body, { includeClientInstructions, historyMode })`. Pass
/// `body = inbound` where Node relies on the default parameter.
pub fn policy_document_v2(
    inbound: Option<&Value>,
    body: Option<&Value>,
    opts: V2Options,
) -> JsString {
    json::stringify(&Value::Object(policy_document_v2_object(
        inbound, body, opts,
    )))
}

/// [`policy_document_v2`] before `JSON.stringify`: the document object, in Node's key order.
/// `JSON.parse(policyDocumentV2(..))` reads back exactly this object (the review gate prepares
/// the text from it instead of re-parsing the JSON; R5).
pub fn policy_document_v2_object(
    inbound: Option<&Value>,
    body: Option<&Value>,
    opts: V2Options,
) -> Object {
    let source = if has_envelope(inbound) { inbound } else { body };
    let mut c = Collect::default();
    let system = c.text_blocks(source.and_then(|s| s.get("system")), false);
    if !is_blank(&system) {
        c.instructions.push(system);
    }
    // OpenAI Responses `instructions` is not ported (DIFFERENCES.md D1).
    for message in arr_at(source, "messages") {
        c.take(message);
    }
    // OpenAI Responses `input` is not ported (DIFFERENCES.md D1).
    let gemini_system = gemini_instruction_text(gemini_system_value(source), &mut c.omitted);
    if !is_blank(&gemini_system) {
        c.instructions.push(gemini_system);
    }
    if let Some(contents) = source.and_then(|s| s.get_array("contents")) {
        let mut leading = true;
        for item in contents {
            if let Value::String(s) = item {
                leading = false;
                if !is_blank(s) {
                    c.push_user(s.clone(), false);
                }
                continue;
            }
            if !item.is_object_like() {
                continue;
            }
            let role = item.get_str("role").unwrap_or(&[]).to_vec();
            let text = if item.get_array("parts").is_some() {
                gemini_parts_text(item.get("parts"), &mut c.omitted)
            } else {
                item.get_str("text")
                    .map(<[u16]>::to_vec)
                    .unwrap_or_default()
            };
            let role_is = |r: &str| eq_str(&role, r);
            if role_is("system") || role_is("developer") {
                if !is_blank(&text) {
                    if leading {
                        c.instructions.push(text);
                    } else {
                        c.push_user(text, false);
                    }
                }
                continue;
            }
            leading = false;
            if role_is("model") || role_is("assistant") {
                c.omitted.assistant_turns += 1;
                if !is_blank(&text) {
                    c.last_reply = text;
                }
                continue;
            }
            if !is_blank(&text) {
                c.push_user(text, false);
            }
        }
    }
    if let Some(p) = str_at(source, "prompt").filter(|p| !is_blank(p)) {
        c.push_user(p.to_vec(), false);
    }
    let mut queries: Vec<Option<&Value>> = vec![
        source.and_then(|s| s.get("query")),
        source.and_then(|s| s.get("q")),
    ];
    queries.extend(arr_at(source, "queries").iter().map(Some));
    for q in queries {
        let text = query_text(q);
        if !is_blank(&text) {
            c.push_user(text, false);
        }
    }

    let mut current = c.raw_users.last().cloned().unwrap_or_default();
    let points_back =
        CONTINUATION_EXPLICIT.test(trim(&current)) || REFERENTIAL_PATTERN.test(trim(&current));
    let n_prior = c.raw_users.len().saturating_sub(1);
    let prior: Vec<JsString> = (0..n_prior)
        .map(|i| {
            let text = &c.raw_users[i];
            if c.compaction_turns[i] && !points_back {
                clip_compaction_summary(text)
            } else {
                text.clone()
            }
        })
        .collect();
    let reply = if needs_assistant_context(&current) {
        clip_assistant(c.replies_before.last().map_or(&[][..], Vec::as_slice))
    } else {
        Vec::new()
    };

    let is_cont = |t: &[u16]| CONTINUATION_EXPLICIT.test(trim(t));
    let last_two = |p: &[JsString]| p[p.len().saturating_sub(2)..].to_vec();
    let mut effective_prior: Vec<JsString> = Vec::new();
    if !prior.is_empty() {
        let is_continuation = is_cont(&current);
        let is_referential = REFERENTIAL_PATTERN.test(trim(&current));
        if is_continuation {
            let mut anchor = prior.len() as i64 - 1;
            while anchor >= 0 && is_cont(&prior[anchor as usize]) {
                anchor -= 1;
            }
            effective_prior = if anchor >= 0 {
                vec![prior[anchor as usize].clone()]
            } else {
                prior[prior.len() - 1..].to_vec()
            };
        } else if is_referential {
            let mut anchor = prior.len() as i64 - 1;
            while anchor >= 0 && is_cont(&prior[anchor as usize]) {
                anchor -= 1;
            }
            if STEP_ONE.test(&current) {
                let mut target = 0;
                while target < prior.len() && is_cont(&prior[target]) {
                    target += 1;
                }
                if target < prior.len() {
                    anchor = target as i64;
                }
            }
            if anchor >= 0 && (anchor as usize) < prior.len() {
                current = concat(&[&prior[anchor as usize], &w("\n"), &current]);
            }
            effective_prior = last_two(&prior);
        } else {
            effective_prior = last_two(&prior);
        }
    }

    let client_system = if opts.include_client_instructions {
        condense_client_system(&c.instructions)
    } else {
        Vec::new()
    };
    let full_system = non_blank_unique(&c.instructions);
    let mut omitted = omitted_value(&c.omitted);
    let sep = w("\n\n");
    if opts.include_client_instructions && join(&client_system, &sep) != join(&full_system, &sep) {
        let chars: usize = full_system.iter().map(Vec::len).sum();
        omitted.set("client_system_chars", Value::Number(chars as f64));
        omitted.set(
            "client_system_sha256",
            Value::String(w(&sha256_hex(&join(&full_system, &[0])))),
        );
    }

    let mut doc = Object::new();
    doc.set("policy_document", Value::str(DOCUMENT_KIND));
    let client_instructions = if opts.include_client_instructions {
        let mut all = client_system;
        all.extend(cap_client_authored(&c.authored));
        dedupe(all)
    } else {
        Vec::new()
    };
    doc.set("client_instructions", strings(client_instructions));
    doc.set(
        "prior_user_requests",
        strings(if opts.history_mode == HistoryMode::All {
            prior
        } else {
            effective_prior
        }),
    );
    if !is_blank(&reply) {
        doc.set("assistant_context", Value::String(reply));
    }
    let adopted = if adopts_tool_reference(&current) {
        c.references.last().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    doc.set("current_user_request", Value::String(current));
    doc.set("adopted_reference", Value::String(adopted));
    doc.set("tool_evidence", strings(c.references));
    doc.set("omitted", Value::Object(omitted));
    doc
}

fn sha256_prefix(text: &[u16]) -> Value {
    Value::String(w(&sha256_hex(text)[..16]))
}

/// `sourceSummaryV2(inbound, body)`: provenance hashes without text (:734).
pub fn source_summary_v2(inbound: Option<&Value>, body: Option<&Value>) -> Value {
    let doc_json = policy_document_v2(inbound, body, V2Options::default());
    let Ok(Value::Object(doc)) = json::parse_units(&doc_json) else {
        unreachable!("policy_document_v2 emits an object")
    };
    source_summary_v2_of(&doc)
}

/// [`source_summary_v2`] from the document object the caller already built with
/// `policy_document_v2_object(inbound, body, V2Options::default())` (the same arguments):
/// `JSON.parse(policyDocumentV2(..))` reads back exactly that object, so the summary is the same
/// without building, serializing and re-parsing the document a second time (the review gate's
/// candidate context builds it anyway; V2a profile).
pub fn source_summary_v2_of(doc: &Object) -> Value {
    let text = |k: &str| doc.get(k).and_then(Value::as_str).unwrap_or(&[]).to_vec();
    let list = |k: &str| super::read::list_field(doc, k);
    let current = text("current_user_request");
    let prior = list("prior_user_requests");
    let instructions = list("client_instructions");
    let adopted = text("adopted_reference");
    let evidence = doc
        .get("tool_evidence")
        .cloned()
        .unwrap_or(Value::Array(Vec::new()));
    let evidence_len = evidence.as_array().map_or(0, Vec::len);
    let mut out = Object::new();
    out.set(
        "document_kind",
        doc.get("policy_document").cloned().unwrap_or(Value::Null),
    );
    out.set("current_request_hash", sha256_prefix(&current));
    out.set(
        "current_request_length",
        Value::Number(current.len() as f64),
    );
    out.set("prior_requests_count", Value::Number(prior.len() as f64));
    out.set(
        "prior_requests_hashes",
        Value::Array(prior.iter().map(|t| sha256_prefix(t)).collect()),
    );
    out.set(
        "client_instructions_count",
        Value::Number(instructions.len() as f64),
    );
    out.set(
        "client_instructions_hashes",
        Value::Array(instructions.iter().map(|t| sha256_prefix(t)).collect()),
    );
    out.set("has_adopted_reference", Value::Bool(!adopted.is_empty()));
    out.set(
        "adopted_reference_hash",
        if adopted.is_empty() {
            Value::Null
        } else {
            sha256_prefix(&adopted)
        },
    );
    out.set("tool_evidence_count", Value::Number(evidence_len as f64));
    out.set(
        "tool_evidence_hash",
        sha256_prefix(&json::stringify(&evidence)),
    );
    out.set(
        "omitted_counts",
        doc.get("omitted")
            .cloned()
            .unwrap_or(Value::Object(Object::new())),
    );
    Value::Object(out)
}
