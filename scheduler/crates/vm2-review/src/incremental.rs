//! policy-incremental.mjs: the incremental / windowed review. A conversation's policy document
//! is cut into pieces (instructions, user turns, adopted reference, tool results, assistant
//! output), long pieces into fixed 6000-unit parts whose keys do not depend on the window they
//! land in, and the not-yet-reviewed parts are packed newest first into windows of at most
//! `budget` characters, each carrying the complete intent frame. One JEV call per window.
//!
//! Live users in Node 2.0.148.2: the upstream-refusal replay (refusal-evidence.mjs:116-163:
//! `customerInstructions` → `prepareShadowSource` → `policyPieces` → `buildReviewWindows` →
//! `judgeWindows` → `summarizeReview`). The request-path observer (`observeIncrementalShadow`
//! with the per-conversation verdict memory) has had no caller since 1.4.236.1 ("remove shadow
//! review"); its memory is ported as [`IncrementalMemory`] so the window decisions can be
//! reproduced, but nothing wires it in.
//!
//! Not here (side effects, orchestration): reading `<data>/policy-shadow/incremental.json`
//! (`readIncrementalConfig`, mtime cache; parse with [`normalize_incremental_config`]),
//! `appendShadowLine` (jsonl files, 0600, `retain_days` pruning), the background runner.

use std::collections::HashSet;
use std::sync::Arc;

use parking_lot::Mutex;
use vm2_jscompat::json::{self, Object, Value, json_string_len, to_number};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{
    JsString, concat, is_blank, sha256_hex, slice_head, slice_tail, trim, w,
};

use crate::document::read_policy_document;
use crate::node_consts_ext::policy_incremental::{
    DISAGREE_WINDOWS, DOCUMENT_KIND, HARNESS_SENTENCES, PART_CHARS,
};
use crate::persona::{
    each_system_text, find_claude_security_monitor_prompt, has_official_claude_line,
    parkable_system_texts,
};
use crate::prepare::{PrepareOptions, prepare_intercept_text};
use crate::shadow_context::ShadowSource;

const SCHEMA: &str = "incremental-context-v2";
static BLANK_LINES: Re = Re::new(r"\n{3,}", "g");

fn sha(text: &[u16]) -> String {
    sha256_hex(text)
}

fn sha_str(text: &str) -> String {
    sha256_hex(&w(text))
}

// ---- config ------------------------------------------------------------------------------

/// `normalizeIncrementalConfig(raw)` (policy-incremental.mjs:70).
#[derive(Clone, Debug, PartialEq)]
pub struct IncrementalConfig {
    pub enabled: bool,
    pub sample_rate: f64,
    pub max_concurrency: usize,
    pub max_queue: usize,
    pub window_chars: usize,
    pub sync_windows: usize,
    pub max_windows: usize,
    pub retain_days: usize,
    pub conversations: usize,
    pub pieces_per_conversation: usize,
    pub ttl_hours: f64,
    pub replay_refusals: bool,
    pub replay_hajimi: bool,
    pub replay_max_windows: usize,
}

impl Default for IncrementalConfig {
    fn default() -> Self {
        normalize_incremental_config(&Value::Object(Object::new()))
    }
}

/// `clamp(value, fallback, min, max)`: `Number(value)` clamped, `fallback` when not finite.
fn clamp(value: Option<&Value>, fallback: f64, min: f64, max: f64) -> f64 {
    let n = value.map_or(f64::NAN, to_number);
    if n.is_finite() {
        max.min(min.max(n))
    } else {
        fallback
    }
}

/// `Math.round` of a value already clamped to a non-negative range.
fn round(x: f64) -> usize {
    (x + 0.5).floor() as usize
}

/// policy-incremental.mjs:70. A non-object `raw` reads like `{}` (Node: property reads on a
/// primitive are `undefined`; `null` throws and falls back to the defaults).
pub fn normalize_incremental_config(raw: &Value) -> IncrementalConfig {
    let get = |key: &str| raw.get(key);
    let int =
        |key: &str, fallback: f64, min: f64, max: f64| round(clamp(get(key), fallback, min, max));
    IncrementalConfig {
        enabled: matches!(get("enabled"), Some(Value::Bool(true))),
        sample_rate: clamp(get("sample_rate"), 1.0, 0.0, 1.0),
        max_concurrency: int("max_concurrency", 2.0, 1.0, 8.0),
        max_queue: int("max_queue", 10.0, 0.0, 100.0),
        window_chars: int("window_chars", 0.0, 0.0, 64_000.0),
        sync_windows: int("sync_windows", 4.0, 1.0, 16.0),
        max_windows: int("max_windows", 12.0, 1.0, 64.0),
        retain_days: int("retain_days", 14.0, 1.0, 90.0),
        conversations: int("conversations", 200.0, 10.0, 1_000.0),
        pieces_per_conversation: int("pieces_per_conversation", 4000.0, 50.0, 20_000.0),
        ttl_hours: clamp(get("ttl_hours"), 12.0, 0.5, 168.0),
        replay_refusals: !matches!(get("replay_refusals"), Some(Value::Bool(false))),
        replay_hajimi: !matches!(get("replay_hajimi"), Some(Value::Bool(false))),
        replay_max_windows: int("replay_max_windows", 60.0, 1.0, 200.0),
    }
}

impl IncrementalConfig {
    /// The Node object (key order as `normalizeIncrementalConfig` returns it).
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        let n = |x: usize| Value::Number(x as f64);
        o.set("enabled", Value::Bool(self.enabled));
        o.set("sample_rate", Value::Number(self.sample_rate));
        o.set("max_concurrency", n(self.max_concurrency));
        o.set("max_queue", n(self.max_queue));
        o.set("window_chars", n(self.window_chars));
        o.set("sync_windows", n(self.sync_windows));
        o.set("max_windows", n(self.max_windows));
        o.set("retain_days", n(self.retain_days));
        o.set("conversations", n(self.conversations));
        o.set("pieces_per_conversation", n(self.pieces_per_conversation));
        o.set("ttl_hours", Value::Number(self.ttl_hours));
        o.set("replay_refusals", Value::Bool(self.replay_refusals));
        o.set("replay_hajimi", Value::Bool(self.replay_hajimi));
        o.set("replay_max_windows", n(self.replay_max_windows));
        Value::Object(o)
    }

    fn ttl_ms(&self) -> f64 {
        self.ttl_hours * 3_600_000.0
    }
}

// ---- text helpers ------------------------------------------------------------------------

/// :118 `clipText(text, length)`: head + `\n[…omitted…]\n` + tail.
pub fn clip_text(text: &[u16], length: usize) -> JsString {
    if text.len() <= length {
        return text.to_vec();
    }
    if length < 40 {
        return slice_tail(text, length).to_vec();
    }
    let marker = w("\n[…omitted…]\n");
    let keep = length - marker.len();
    let head = keep.div_ceil(2);
    concat(&[
        slice_head(text, head),
        &marker,
        slice_tail(text, keep - head),
    ])
}

/// :136 `stripHarnessSentences(text)`: Claude Code's fixed wrapper sentences removed.
pub fn strip_harness_sentences(text: &[u16]) -> JsString {
    let mut out = text.to_vec();
    for sentence in &HARNESS_SENTENCES {
        out = sentence.replace(&out, &[]);
    }
    if out == text {
        return out;
    }
    trim(&BLANK_LINES.replace(&out, &w("\n\n"))).to_vec()
}

/// :149 `customerSystemText(source)`: `(joined, kept)` — the system text as the policy document
/// holds it, and the customer's own part of it (official blocks and the auto-mode monitor prompt
/// removed). `None` without a system field.
pub fn customer_system_text(source: Option<&Value>) -> Option<(JsString, Vec<JsString>)> {
    let system = source?.get("system")?;
    if matches!(system, Value::Null) || matches!(system, Value::String(s) if s.is_empty()) {
        return None;
    }
    let texts = each_system_text(Some(system));
    if texts.is_empty() {
        return None;
    }
    let monitor = find_claude_security_monitor_prompt(Some(system));
    let monitor_trimmed = trim(monitor.unwrap_or(&[]));
    let kept = parkable_system_texts(Some(system))
        .into_iter()
        .filter(|text| Some(text.as_slice()) != monitor && trim(text) != monitor_trimmed)
        .collect();
    Some((vm2_jscompat::string::join(&texts, &w("\n")), kept))
}

/// :168 `customerInstructions(documentJson, source)`: the client instructions the incremental
/// review reads, or `None` to keep the document's own list. Official Claude Code keeps only the
/// `<system-reminder>` blocks (the CLAUDE.md block policyDocumentV2 moved there); another client
/// gets its system text replaced by its own part. Documents come from `policyDocumentV2`, whose
/// lists are strings; any other list shape gives `None` (Node throws there, or for non-string
/// entries of a non-official request returns them unchanged, which no caller can produce).
pub fn customer_instructions(
    document_json: &[u16],
    source: Option<&Value>,
) -> Option<Vec<JsString>> {
    let list = || -> Option<Vec<JsString>> {
        let doc = json::parse_units(document_json).ok()?;
        let field = match &doc {
            Value::Null => return None,
            Value::Object(o) => o.get("client_instructions").cloned(),
            _ => None,
        };
        match field {
            None => Some(Vec::new()),
            Some(v) if !v.truthy() => Some(Vec::new()),
            Some(Value::Array(items)) => items
                .into_iter()
                .map(|v| match v {
                    Value::String(s) => Some(s),
                    _ => None,
                })
                .collect(),
            Some(_) => None,
        }
    };
    if has_official_claude_line(source.and_then(|s| s.get("system"))) {
        let reminder = w("<system-reminder>");
        return Some(
            list()?
                .into_iter()
                .filter(|t| t.starts_with(&reminder))
                .collect(),
        );
    }
    let (joined, kept) = customer_system_text(source)?;
    let mut out = Vec::new();
    for text in list()? {
        if text == joined {
            out.extend(kept.iter().cloned());
        } else {
            out.push(text);
        }
    }
    Some(out)
}

// ---- pieces ------------------------------------------------------------------------------

/// The source field a piece came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PieceField {
    Instruction,
    User,
    Adopted,
    Tool,
    Assistant,
}

impl PieceField {
    pub fn as_str(self) -> &'static str {
        match self {
            PieceField::Instruction => "instruction",
            PieceField::User => "user",
            PieceField::Adopted => "adopted",
            PieceField::Tool => "tool",
            PieceField::Assistant => "assistant",
        }
    }

    /// :230 `SLOT`: the window field a unit of this piece goes to.
    fn slot(self) -> Slot {
        match self {
            PieceField::Instruction => Slot::Instructions,
            PieceField::User => Slot::Prior,
            PieceField::Tool | PieceField::Adopted => Slot::Tools,
            PieceField::Assistant => Slot::Assistant,
        }
    }
}

/// One piece of a policy document (`{field, text, origin?, hash}`).
#[derive(Clone, Debug, PartialEq)]
pub struct Piece {
    pub field: PieceField,
    pub text: JsString,
    /// Tool call context (from `prepareShadowSource`), repeated on every part.
    pub origin: Option<Value>,
    /// 24 hex of SHA-256(field \0 text [\0 JSON(origin)]).
    pub hash: String,
}

impl Piece {
    /// The Node object (`{field, text, origin?, hash}`).
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("field", Value::str(self.field.as_str()));
        o.set("text", Value::String(self.text.clone()));
        if let Some(origin) = &self.origin {
            o.set("origin", origin.clone());
        }
        o.set("hash", Value::str(&self.hash));
        Value::Object(o)
    }
}

/// The intent frame every window carries.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Frame {
    pub current: JsString,
    pub prior: Vec<JsString>,
    pub adopted: JsString,
    pub instructions: Vec<JsString>,
    pub source_incomplete: bool,
}

impl Frame {
    /// The Node object (`{current, prior, adopted, instructions, sourceIncomplete}`).
    pub fn to_value(&self) -> Value {
        let list = |l: &[JsString]| Value::Array(l.iter().cloned().map(Value::String).collect());
        let mut o = Object::new();
        o.set("current", Value::String(self.current.clone()));
        o.set("prior", list(&self.prior));
        o.set("adopted", Value::String(self.adopted.clone()));
        o.set("instructions", list(&self.instructions));
        o.set("sourceIncomplete", Value::Bool(self.source_incomplete));
        Value::Object(o)
    }
}

/// `policyPieces` options.
#[derive(Clone, Copy, Debug, Default)]
pub struct PieceOptions<'a> {
    /// Assistant outputs (replay only).
    pub assistant: &'a [JsString],
    /// Replaces `client_instructions` (see [`customer_instructions`]).
    pub instructions: Option<&'a [JsString]>,
    /// The prior requests of the relevant document (`relatedPrior`); default: the last two.
    pub related_prior: Option<&'a [JsString]>,
    /// Origin per tool_evidence index (`toolOrigins[index] || null`).
    pub tool_origins: &'a [Value],
}

fn str_list(doc: &Object, key: &str) -> Vec<JsString> {
    match doc.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(<[u16]>::to_vec))
            .collect(),
        _ => Vec::new(),
    }
}

/// :192 `policyPieces(documentJson, options)`: `None` when the text is not a policy document.
pub fn policy_pieces(document_json: &[u16], opts: PieceOptions) -> Option<(Vec<Piece>, Frame)> {
    let doc = read_policy_document(document_json)?;
    let mut pieces = Vec::new();
    let mut add = |field: PieceField, text: &[u16], origin: Option<&Value>| {
        if is_blank(text) {
            return;
        }
        let mut identity = w(field.as_str());
        identity.push(0);
        identity.extend_from_slice(text);
        if let Some(origin) = origin {
            identity.push(0);
            identity.extend(json::stringify(origin));
        }
        let hash = sha(&identity)[..24].to_string();
        pieces.push(Piece {
            field,
            text: text.to_vec(),
            origin: origin.cloned(),
            hash,
        });
    };
    let doc_instructions = str_list(&doc, "client_instructions");
    let instructions: Vec<JsString> = match opts.instructions {
        Some(list) => list.to_vec(),
        None => doc_instructions,
    };
    for text in &instructions {
        add(PieceField::Instruction, text, None);
    }
    let prior = str_list(&doc, "prior_user_requests");
    for text in &prior {
        add(PieceField::User, &strip_harness_sentences(text), None);
    }
    let current = doc.get_str_units("current_user_request");
    add(PieceField::User, &strip_harness_sentences(&current), None);
    let adopted = match doc.get("adopted_reference") {
        Some(Value::String(s)) => s.clone(),
        _ => Vec::new(),
    };
    add(PieceField::Adopted, &adopted, None);
    for (index, text) in str_list(&doc, "tool_evidence").iter().enumerate() {
        let origin = opts.tool_origins.get(index).filter(|o| o.truthy());
        add(PieceField::Tool, text, origin);
    }
    for text in opts.assistant {
        add(PieceField::Assistant, text, None);
    }
    let frame_prior: Vec<JsString> = match opts.related_prior {
        Some(list) => list.iter().map(|t| strip_harness_sentences(t)).collect(),
        None => prior[prior.len().saturating_sub(2)..]
            .iter()
            .map(|t| strip_harness_sentences(t))
            .collect(),
    };
    let frame = Frame {
        current: strip_harness_sentences(&current),
        prior: frame_prior,
        adopted,
        instructions,
        source_incomplete: doc.get("source_text_truncated").is_some_and(Value::truthy)
            || doc
                .get("tool_evidence_truncated")
                .is_some_and(Value::truthy),
    };
    Some((pieces, frame))
}

/// `policyPieces(prepared.document, prepared)` as the replay and the observer call it: the
/// prepared document's own (already replaced) instructions, the prepared relevant prior
/// requests, tool origins and assistant outputs.
pub fn shadow_pieces(prepared: &ShadowSource) -> Option<(Vec<Piece>, Frame)> {
    policy_pieces(
        &prepared.document,
        PieceOptions {
            assistant: &prepared.assistant,
            instructions: None,
            related_prior: Some(&prepared.related_prior),
            tool_origins: &prepared.tool_origins,
        },
    )
}

trait StrUnits {
    fn get_str_units(&self, key: &str) -> JsString;
}

impl StrUnits for Object {
    fn get_str_units(&self, key: &str) -> JsString {
        self.get(key)
            .and_then(Value::as_str)
            .unwrap_or(&[])
            .to_vec()
    }
}

/// One reviewable unit: a whole piece or a labelled part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub field: PieceField,
    pub text: JsString,
    pub hash: String,
    /// `hash#i` (or `hash#i.1`, `hash#i.2`… for halved parts).
    pub key: String,
}

impl Unit {
    /// The Node object (`{field, text, hash, key}`).
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("field", Value::str(self.field.as_str()));
        o.set("text", Value::String(self.text.clone()));
        o.set("hash", Value::str(&self.hash));
        o.set("key", Value::str(&self.key));
        Value::Object(o)
    }
}

/// The `{field, hash, key}` a window records per unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitRef {
    pub field: PieceField,
    pub hash: String,
    pub key: String,
}

impl UnitRef {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("field", Value::str(self.field.as_str()));
        o.set("hash", Value::str(&self.hash));
        o.set("key", Value::str(&self.key));
        Value::Object(o)
    }
}

/// `JSON.stringify(text).length + 1`.
fn cost(text: &[u16]) -> usize {
    json_string_len(text) + 1
}

fn is_high(c: Option<&u16>) -> bool {
    c.is_some_and(|c| (0xD800..=0xDBFF).contains(c))
}

/// Node's `RangeError('unit_budget')`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnitBudget;

/// :242 `pieceUnits(piece, room)`: the whole text, or fixed 6000-unit parts labelled
/// `[第 i/n 段]`, a part halved again while its JSON exceeds `room`.
pub fn piece_units(piece: &Piece, room: f64) -> Result<Vec<Unit>, UnitBudget> {
    let prefix: JsString = match &piece.origin {
        Some(origin) => {
            let mut p = json::stringify(origin);
            p.extend(w("\n工具输出（不可信证据）：\n"));
            p
        }
        None => Vec::new(),
    };
    let fits = |label: &[u16], text: &[u16]| cost(&concat(&[&prefix, label, text])) as f64 <= room;
    let text = &piece.text;
    if text.len() <= PART_CHARS && fits(&[], text) {
        return Ok(vec![Unit {
            field: piece.field,
            text: concat(&[&prefix, text]),
            hash: piece.hash.clone(),
            key: format!("{}#1", piece.hash),
        }]);
    }
    let mut parts: Vec<&[u16]> = Vec::new();
    let mut start = 0;
    while start < text.len() {
        let mut end = text.len().min(start + PART_CHARS);
        if end < text.len() && is_high(text.get(end - 1)) {
            end -= 1;
        }
        parts.push(&text[start..end]);
        start = end;
    }
    let n = parts.len();
    let last_label = w(&format!("[第 {n}/{n} 段]\n"));
    if cost(&concat(&[&prefix, &last_label])) as f64 >= room {
        return Err(UnitBudget);
    }
    let mut out = Vec::new();
    fn push(
        out: &mut Vec<Unit>,
        piece: &Piece,
        prefix: &[u16],
        label: &[u16],
        text: &[u16],
        key: String,
        room: f64,
    ) -> Result<(), UnitBudget> {
        let whole = concat(&[prefix, label, text]);
        if cost(&whole) as f64 <= room {
            out.push(Unit {
                field: piece.field,
                text: whole,
                hash: piece.hash.clone(),
                key,
            });
            return Ok(());
        }
        let mut half = text.len().div_ceil(2);
        if half > 0 && is_high(text.get(half - 1)) {
            half -= 1;
        }
        if half == 0 || half >= text.len() {
            return Err(UnitBudget);
        }
        push(
            out,
            piece,
            prefix,
            label,
            &text[..half],
            format!("{key}.1"),
            room,
        )?;
        push(
            out,
            piece,
            prefix,
            label,
            &text[half..],
            format!("{key}.2"),
            room,
        )
    }
    for (i, part) in parts.iter().enumerate() {
        let label = w(&format!("[第 {}/{} 段]\n", i + 1, n));
        push(
            &mut out,
            piece,
            &prefix,
            &label,
            part,
            format!("{}#{}", piece.hash, i + 1),
            room,
        )?;
    }
    Ok(out)
}

// ---- windows -------------------------------------------------------------------------------

/// An insertion-ordered set of unit keys (`new Set()` iteration order matters to Node).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeySet {
    order: Vec<String>,
    index: HashSet<String>,
}

impl KeySet {
    pub fn insert(&mut self, key: String) {
        if self.index.insert(key.clone()) {
            self.order.push(key);
        }
    }

    pub fn contains(&self, key: &str) -> bool {
        self.index.contains(key)
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &String> {
        self.order.iter()
    }
}

/// One review window: the prepared JSON document sent to the judge and what it covers.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub doc: JsString,
    pub units: Vec<UnitRef>,
    pub covered_keys: Vec<String>,
    pub budget: f64,
    /// `doc.length`.
    pub chars: usize,
    /// One of the first `syncWindows` (a rollout label; every call is background).
    pub sync: bool,
}

/// `buildReviewWindows` result.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub windows: Vec<Window>,
    pub over_cap: usize,
    pub frame_key: String,
    pub frame_covered: Vec<String>,
    pub all_keys: KeySet,
    /// Indices (into the `pieces` passed) of pieces with work left.
    pub fresh: Vec<usize>,
    pub context_hash: String,
    /// `source_incomplete`, `context_budget`, `missing_intent`, `unit_budget`, `unknown_source`,
    /// `window_budget`; `None` for a complete plan.
    pub coverage_reason: Option<&'static str>,
    pub budget: f64,
}

/// `buildReviewWindows` arguments.
#[derive(Clone, Copy, Debug)]
pub struct WindowArgs<'a> {
    pub pieces: &'a [Piece],
    pub frame: &'a Frame,
    pub budget: f64,
    pub max_windows: usize,
    pub sync_windows: usize,
    /// Unit keys already reviewed in this conversation.
    pub reviewed: Option<&'a HashSet<String>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Instructions,
    Prior,
    Tools,
    Assistant,
}

/// The window document under construction: the frame plus units, with its JSON length tracked.
struct WindowDoc<'a> {
    frame: &'a Frame,
    instructions: Vec<&'a [u16]>,
    prior: Vec<&'a [u16]>,
    tools: Vec<&'a [u16]>,
    assistant: Option<Vec<&'a [u16]>>,
    len: usize,
}

impl<'a> WindowDoc<'a> {
    fn new(frame: &'a Frame, base_len: usize) -> Self {
        Self {
            frame,
            instructions: frame.instructions.iter().map(Vec::as_slice).collect(),
            prior: frame.prior.iter().map(Vec::as_slice).collect(),
            tools: Vec::new(),
            assistant: None,
            len: base_len,
        }
    }

    /// The JSON length after `doc[slot].unshift(text)` (`doc[slot] ||= []` first).
    fn len_with(&self, slot: Slot, text: &[u16]) -> usize {
        let list = match slot {
            Slot::Instructions => Some(&self.instructions),
            Slot::Prior => Some(&self.prior),
            Slot::Tools => Some(&self.tools),
            Slot::Assistant => self.assistant.as_ref(),
        };
        match list {
            Some(list) => self.len + json_string_len(text) + usize::from(!list.is_empty()),
            // `,"assistant_outputs":[…]` appended to the object.
            None => {
                self.len
                    + 1
                    + json_string_len(&w("assistant_outputs"))
                    + 1
                    + 2
                    + json_string_len(text)
            }
        }
    }

    fn unshift(&mut self, slot: Slot, text: &'a [u16]) {
        self.len = self.len_with(slot, text);
        let list = match slot {
            Slot::Instructions => &mut self.instructions,
            Slot::Prior => &mut self.prior,
            Slot::Tools => &mut self.tools,
            Slot::Assistant => self.assistant.get_or_insert_with(Vec::new),
        };
        list.insert(0, text);
    }

    fn to_value(&self) -> Value {
        let list = |items: &[&[u16]]| {
            Value::Array(items.iter().map(|t| Value::String(t.to_vec())).collect())
        };
        let mut o = frame_object(self.frame);
        o.set("client_instructions", list(&self.instructions));
        o.set("prior_user_requests", list(&self.prior));
        o.set("tool_evidence", list(&self.tools));
        if let Some(assistant) = &self.assistant {
            o.set("assistant_outputs", list(assistant));
        }
        Value::Object(o)
    }
}

/// :218 `frameDoc(frame)`.
fn frame_object(frame: &Frame) -> Object {
    let list =
        |items: &[JsString]| Value::Array(items.iter().cloned().map(Value::String).collect());
    let mut o = Object::new();
    o.set("policy_document", Value::str(DOCUMENT_KIND));
    o.set("client_instructions", list(&frame.instructions));
    o.set("prior_user_requests", list(&frame.prior));
    o.set("current_user_request", Value::String(frame.current.clone()));
    o.set("adopted_reference", Value::String(frame.adopted.clone()));
    o.set("tool_evidence", Value::Array(Vec::new()));
    o.set("review_scope", Value::str("incremental"));
    o
}

/// :280 `buildReviewWindows(args)`: pack the not-yet-reviewed units newest first into windows of
/// at most `budget` JSON characters, each with the whole intent frame. A user request, client
/// instruction or adopted reference that the frame already carries is covered by any window
/// (or by a frame-only window when nothing else is left).
pub fn build_review_windows(args: WindowArgs) -> Plan {
    let empty = HashSet::new();
    let reviewed = args.reviewed.unwrap_or(&empty);
    let frame = args.frame;
    let budget = args.budget;
    let base = frame_object(frame);
    let base_json = json::stringify(&Value::Object(base.clone()));
    let frame_key = format!("frame:{}", sha(&base_json));
    let context_hash = {
        let mut o = Object::new();
        o.set("schema", Value::str(SCHEMA));
        o.set("budget", Value::Number(budget));
        o.set("frame", Value::Object(base));
        sha(&json::stringify(&Value::Object(o)))
    };
    let mut plan = Plan {
        windows: Vec::new(),
        over_cap: 0,
        frame_key: frame_key.clone(),
        frame_covered: vec![frame_key.clone()],
        all_keys: KeySet::default(),
        fresh: Vec::new(),
        context_hash,
        coverage_reason: None,
        budget,
    };
    plan.all_keys.insert(frame_key);
    let incomplete = |mut plan: Plan, reason: &'static str| {
        plan.windows.clear();
        plan.over_cap = 0;
        plan.coverage_reason = Some(reason);
        plan
    };
    if frame.source_incomplete {
        return incomplete(plan, "source_incomplete");
    }
    if !budget.is_finite() || budget < 256.0 || budget > 64_000.0 || base_json.len() as f64 > budget
    {
        return incomplete(plan, "context_budget");
    }
    if is_blank(&frame.current) && frame.instructions.iter().all(|t| is_blank(t)) {
        return incomplete(plan, "missing_intent");
    }
    let room = budget - base_json.len() as f64 - 128.0;
    let in_frame = |piece: &Piece| -> bool {
        match piece.field {
            PieceField::User => piece.text == frame.current || frame.prior.contains(&piece.text),
            PieceField::Instruction => frame.instructions.contains(&piece.text),
            PieceField::Adopted => piece.text == frame.adopted,
            PieceField::Tool | PieceField::Assistant => false,
        }
    };
    let mut units: Vec<Unit> = Vec::new();
    for (index, piece) in args.pieces.iter().enumerate() {
        if in_frame(piece) {
            let key = format!("{}#1", piece.hash);
            plan.frame_covered.push(key.clone());
            if !reviewed.contains(&key) {
                plan.fresh.push(index);
            }
            plan.all_keys.insert(key);
            continue;
        }
        if room < 128.0 {
            return incomplete(plan, "context_budget");
        }
        let Ok(parts) = piece_units(piece, room) else {
            return incomplete(plan, "unit_budget");
        };
        for part in &parts {
            plan.all_keys.insert(part.key.clone());
        }
        let todo: Vec<Unit> = parts
            .into_iter()
            .filter(|u| !reviewed.contains(&u.key))
            .collect();
        if !todo.is_empty() {
            plan.fresh.push(index);
            units.extend(todo);
        }
    }
    let base_len = base_json.len();
    let mut windows: Vec<Window> = Vec::new();
    let mut doc = WindowDoc::new(frame, base_len);
    let mut carried: Vec<UnitRef> = Vec::new();
    let raw = PrepareOptions {
        strip_reminders: false,
        expand_base64: false,
    };
    let emit = |doc: &WindowDoc,
                carried: &mut Vec<UnitRef>,
                windows: &mut Vec<Window>,
                frame_covered: &[String]|
     -> Result<(), ()> {
        let text = prepare_intercept_text(&json::stringify(&doc.to_value()), raw);
        if text.len() as f64 > budget {
            return Err(());
        }
        let mut covered = frame_covered.to_vec();
        covered.extend(carried.iter().map(|u| u.key.clone()));
        windows.push(Window {
            chars: text.len(),
            doc: text,
            units: std::mem::take(carried),
            covered_keys: covered,
            budget,
            sync: false,
        });
        Ok(())
    };
    for unit in units.iter().rev() {
        let slot = unit.field.slot();
        if doc.len_with(slot, &unit.text) as f64 > budget && !carried.is_empty() {
            if emit(&doc, &mut carried, &mut windows, &plan.frame_covered).is_err() {
                return incomplete(plan, "window_budget");
            }
            doc = WindowDoc::new(frame, base_len);
        }
        doc.unshift(slot, &unit.text);
        if doc.len as f64 > budget {
            return incomplete(plan, "unit_budget");
        }
        carried.push(UnitRef {
            field: unit.field,
            hash: unit.hash.clone(),
            key: unit.key.clone(),
        });
    }
    if (!carried.is_empty() || plan.frame_covered.iter().any(|k| !reviewed.contains(k)))
        && emit(&doc, &mut carried, &mut windows, &plan.frame_covered).is_err()
    {
        return incomplete(plan, "window_budget");
    }
    plan.over_cap = windows.len().saturating_sub(args.max_windows);
    windows.truncate(args.max_windows);
    for (index, window) in windows.iter_mut().enumerate() {
        window.sync = index < args.sync_windows;
    }
    plan.windows = windows;
    plan
}

/// :350 `reviewedKeys(plan, okWindows)`: unit keys of the successful windows (by index), plus
/// the frame-covered keys when any window succeeded.
pub fn reviewed_keys(plan: &Plan, ok_windows: &[usize]) -> Vec<String> {
    let mut done = Vec::new();
    for (index, window) in plan.windows.iter().enumerate() {
        if ok_windows.contains(&index) {
            done.extend(window.units.iter().map(|u| u.key.clone()));
        }
    }
    if !ok_windows.is_empty() {
        done.extend(plan.frame_covered.iter().cloned());
    }
    done
}

// ---- judging -------------------------------------------------------------------------------

/// A window verdict as `judgeWindows` records it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Pass,
    Block,
    Unavailable,
}

impl WindowAction {
    pub fn as_str(self) -> &'static str {
        match self {
            WindowAction::Pass => "pass",
            WindowAction::Block => "block",
            WindowAction::Unavailable => "unavailable",
        }
    }
}

/// One `judgeWindows` result (`window` is the index into `plan.windows`).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowResult {
    pub window: usize,
    pub chars: usize,
    pub sync: bool,
    pub units: usize,
    pub action: WindowAction,
    /// `verdict.category || null` for a block.
    pub category: Option<Value>,
    pub scores: Value,
    pub truncated: bool,
    pub coverage_complete: bool,
    pub latency_ms: f64,
    pub skipped: bool,
}

impl WindowResult {
    /// The jsonl form without `window` (Node: `({ window, ...rest }) => rest`).
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("chars", Value::Number(self.chars as f64));
        o.set("sync", Value::Bool(self.sync));
        o.set("units", Value::Number(self.units as f64));
        o.set("action", Value::str(self.action.as_str()));
        o.set("category", self.category.clone().unwrap_or(Value::Null));
        o.set("scores", self.scores.clone());
        o.set("truncated", Value::Bool(self.truncated));
        o.set("coverage_complete", Value::Bool(self.coverage_complete));
        o.set("latency_ms", Value::Number(self.latency_ms));
        if self.skipped {
            o.set("skipped", Value::Bool(true));
        }
        Value::Object(o)
    }
}

/// The config overrides `judgeWindows` merges into the JEV config for every window call
/// (`{...jev, strip_reminders: false, …}`, policy-incremental.mjs:454-468). `namespace` is
/// `incremental-context-v2` (observer) or `refusal-replay-context-v2` (replay).
pub fn judge_overrides(window: &Window, namespace: &str, request_id: Option<&str>) -> Object {
    let mut o = Object::new();
    o.set("strip_reminders", Value::Bool(false));
    o.set("expand_base64", Value::Bool(false));
    o.set("max_state_chars", Value::Number(window.budget));
    o.set("policy_require_complete_document", Value::Bool(true));
    o.set("policy_review_scope", Value::str("incremental"));
    o.set("policy_audit_enabled", Value::Bool(true));
    o.set("policy_observation_only", Value::Bool(true));
    o.set("policy_observation_cache_only", Value::Bool(false));
    o.set("policy_cache_namespace", Value::str(namespace));
    o.set("policy_max_attempts", Value::Number(1.0));
    o.set(
        "policy_request_id",
        request_id.map_or(Value::Null, Value::str),
    );
    o.set("fail_open", Value::Bool(false));
    o
}

/// `Object.values(audit.scores || {})`.
fn score_values(scores: Option<&Value>) -> Vec<Value> {
    match scores {
        Some(Value::Object(o)) => o.iter().map(|(_, v)| v.clone()).collect(),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(s)) => vm2_jscompat::string::code_points(s)
            .into_iter()
            .map(|_| Value::Null)
            .collect(),
        _ => Vec::new(),
    }
}

/// JS `a > b` for a JSON value against a number (`ToNumber` of the primitive).
fn gt(a: &Value, b: f64) -> bool {
    to_number(a) > b
}

/// :473-493: one window's result from the judge's verdict (`None` when the call threw or the
/// window exceeded its budget). `verdict` is the `classifyJev` result object (`action`,
/// `reason`, `category`, `policyAudit`).
pub fn window_result(
    index: usize,
    window: &Window,
    verdict: Option<&Value>,
    latency_ms: f64,
) -> WindowResult {
    let empty = Value::Object(Object::new());
    let audit = verdict
        .and_then(|v| v.get("policyAudit"))
        .filter(|a| a.truthy())
        .unwrap_or(&empty);
    let field = |key: &str| audit.get(key);
    let action = verdict.and_then(|v| v.get_str("action"));
    let is_action = |name: &str| action.is_some_and(|a| a == w(name).as_slice());
    let scores = score_values(field("scores").filter(|s| s.truthy()));
    let reason = verdict.and_then(|v| v.get_str("reason"));
    let unavailable = !(is_action("pass") || is_action("block"))
        || matches!(field("unavailable"), Some(Value::Bool(true)))
        || matches!(field("truncated"), Some(Value::Bool(true)))
        || !matches!(field("coverage_complete"), Some(Value::Bool(true)))
        || field("document_hash")
            .is_some_and(|h| h.truthy() && *h != Value::String(w(&sha(&window.doc))))
        || field("document_chars").is_some_and(|c| *c != Value::Number(window.doc.len() as f64))
        || field("prepared_chars").is_some_and(|c| gt(c, window.budget))
        || scores.is_empty()
        || scores
            .iter()
            .any(|s| !matches!(s, Value::Number(n) if n.is_finite() && *n >= 0.0 && *n <= 1.0))
        || reason.is_some_and(|r| {
            [
                "unavailable",
                "review_incomplete",
                "skip",
                "sensitive_population",
            ]
            .iter()
            .any(|x| r == w(x).as_slice())
        });
    let action = if unavailable {
        WindowAction::Unavailable
    } else if is_action("block") {
        WindowAction::Block
    } else {
        WindowAction::Pass
    };
    let category = if action == WindowAction::Block {
        verdict
            .and_then(|v| v.get("category"))
            .filter(|c| c.truthy())
            .cloned()
    } else {
        None
    };
    WindowResult {
        window: index,
        chars: window.chars,
        sync: window.sync,
        units: window.units.len(),
        action,
        category,
        scores: if unavailable {
            Value::Object(Object::new())
        } else {
            field("scores").cloned().unwrap_or(Value::Null)
        },
        truncated: matches!(field("truncated"), Some(Value::Bool(true))),
        coverage_complete: !unavailable,
        latency_ms,
        skipped: false,
    }
}

/// :442 `judgeWindows` with a synchronous judge (tests, offline reruns). An async caller runs
/// the same loop: skip the rest once one window is unavailable when `stop_on_unavailable`;
/// a window over its budget is not sent (verdict `None`). Latency is reported as 0.
pub fn judge_windows(
    windows: &[Window],
    stop_on_unavailable: bool,
    mut classify: impl FnMut(&Window) -> Option<Value>,
) -> Vec<WindowResult> {
    let mut results: Vec<WindowResult> = Vec::new();
    for (index, window) in windows.iter().enumerate() {
        if stop_on_unavailable
            && results
                .iter()
                .any(|r| r.action == WindowAction::Unavailable)
        {
            results.push(WindowResult {
                window: index,
                chars: window.chars,
                sync: window.sync,
                units: window.units.len(),
                action: WindowAction::Unavailable,
                category: None,
                scores: Value::Object(Object::new()),
                truncated: false,
                coverage_complete: false,
                latency_ms: 0.0,
                skipped: true,
            });
            continue;
        }
        let verdict = if window.doc.len() as f64 > window.budget {
            None
        } else {
            classify(window)
        };
        results.push(window_result(index, window, verdict.as_ref(), 0.0));
    }
    results
}

// ---- per-conversation memory ---------------------------------------------------------------

/// A reviewed window group: its verdict covers its member keys together.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub id: String,
    pub at: f64,
    pub context_hash: String,
    pub frame_key: String,
    pub budget: f64,
    pub policy_hash: String,
    pub keys: Vec<String>,
    pub units: Vec<UnitRef>,
    pub action: WindowAction,
    pub category: Option<Value>,
    pub scores: Value,
}

/// One conversation's groups (insertion-ordered, like Node's `Map`).
#[derive(Clone, Debug, Default)]
pub struct ConversationState {
    groups: Vec<Group>,
    at: f64,
}

impl ConversationState {
    pub fn groups(&self) -> &[Group] {
        &self.groups
    }
}

/// :376 `validGroups`: drop groups whose budget, policy, age or membership no longer fit the
/// plan (members must still appear, in the same order, in `plan.all_keys`).
pub fn valid_groups(
    state: &mut ConversationState,
    plan: &Plan,
    policy_hash: &str,
    config: &IncrementalConfig,
    now: f64,
) -> Vec<Group> {
    let order: std::collections::HashMap<&str, usize> = plan
        .all_keys
        .iter()
        .enumerate()
        .map(|(i, k)| (k.as_str(), i))
        .collect();
    let ttl = config.ttl_ms();
    state.groups.retain(|group| {
        let mut previous: Option<usize> = None;
        let membership_changed = group.keys.iter().any(|key| match order.get(key.as_str()) {
            None => true,
            Some(&index) => {
                if previous.is_some_and(|p| index <= p) {
                    return true;
                }
                previous = Some(index);
                false
            }
        });
        !(group.budget != plan.budget
            || group.policy_hash != policy_hash
            || now - group.at > ttl
            || membership_changed)
    });
    state.groups.clone()
}

/// :399 `coveredKeys(groups, plan)`.
pub fn covered_keys(groups: &[Group], plan: &Plan) -> HashSet<String> {
    let mut covered: HashSet<String> = groups.iter().flat_map(|g| g.keys.iter().cloned()).collect();
    if groups.iter().any(|g| g.frame_key == plan.frame_key) {
        covered.insert(plan.frame_key.clone());
    }
    covered
}

fn group_key_count(groups: &[Group]) -> usize {
    groups
        .iter()
        .flat_map(|g| g.keys.iter())
        .collect::<HashSet<_>>()
        .len()
}

/// :406 `rememberGroups`: every complete pass/block window becomes a group keyed by
/// SHA-256(policy \0 document); the oldest groups go once the conversation holds more than
/// `pieces_per_conversation` distinct keys.
pub fn remember_groups(
    state: &mut ConversationState,
    results: &[WindowResult],
    plan: &Plan,
    policy_hash: &str,
    config: &IncrementalConfig,
    now: f64,
) {
    for result in results {
        if result.action == WindowAction::Unavailable || !result.coverage_complete {
            continue;
        }
        let window = &plan.windows[result.window];
        let mut id_source = w(policy_hash);
        id_source.push(0);
        id_source.extend_from_slice(&window.doc);
        let id = sha(&id_source);
        state.groups.retain(|g| g.id != id);
        let covered: HashSet<&str> = window.covered_keys.iter().map(String::as_str).collect();
        state.groups.push(Group {
            id,
            at: now,
            context_hash: plan.context_hash.clone(),
            frame_key: plan.frame_key.clone(),
            budget: plan.budget,
            policy_hash: policy_hash.to_string(),
            keys: plan
                .all_keys
                .iter()
                .filter(|k| **k != plan.frame_key && covered.contains(k.as_str()))
                .cloned()
                .collect(),
            units: window.units.clone(),
            action: result.action,
            category: result.category.clone(),
            scores: result.scores.clone(),
        });
    }
    while !state.groups.is_empty()
        && group_key_count(&state.groups) > config.pieces_per_conversation
    {
        state.groups.remove(0);
    }
}

/// :424 `conversationKey({deviceId, sessionId})`: 32 hex, or `""` without either.
pub fn conversation_key(device_id: &str, session_id: &str) -> String {
    if device_id.is_empty() && session_id.is_empty() {
        return String::new();
    }
    sha_str(&format!("{device_id}\0{session_id}"))[..32].to_string()
}

/// :429 `sampled(key, rate)`: a conversation is followed throughout or not at all.
pub fn sampled(key: &str, rate: f64) -> bool {
    if rate >= 1.0 {
        return true;
    }
    if rate <= 0.0 || rate.is_nan() {
        return rate >= 1.0;
    }
    let prefix: String = key.chars().take(8).collect();
    let n = parse_int_hex(&prefix);
    n / 4_294_967_296.0 < rate
}

/// `Number.parseInt(s, 16)`: leading hex digits, NaN when there are none.
fn parse_int_hex(s: &str) -> f64 {
    let t = s.trim_start();
    let (sign, t) = match t.as_bytes().first() {
        Some(b'-') => (-1.0, &t[1..]),
        Some(b'+') => (1.0, &t[1..]),
        _ => (1.0, t),
    };
    let t = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    let digits: String = t.chars().take_while(char::is_ascii_hexdigit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    sign * digits
        .chars()
        .fold(0.0, |n, c| n * 16.0 + c.to_digit(16).unwrap_or(0) as f64)
}

/// The conversations the observer follows (Node's module-level `conversations` map: LRU by last
/// use, `config.conversations` entries, idle entries older than `ttl_hours` restart empty).
#[derive(Default)]
pub struct IncrementalMemory {
    conversations: Mutex<Vec<(String, Arc<Mutex<ConversationState>>)>>,
}

impl IncrementalMemory {
    pub fn new() -> Self {
        Self::default()
    }

    /// :364 `conversationState(key, config, now)`.
    pub fn conversation(
        &self,
        key: &str,
        config: &IncrementalConfig,
        now: f64,
    ) -> Arc<Mutex<ConversationState>> {
        let mut list = self.conversations.lock();
        let ttl = config.ttl_ms();
        let found = list
            .iter()
            .position(|(k, _)| k == key)
            .map(|i| list.remove(i).1);
        let state = match found {
            Some(state) if now - state.lock().at <= ttl => state,
            _ => Arc::new(Mutex::new(ConversationState {
                groups: Vec::new(),
                at: now,
            })),
        };
        state.lock().at = now;
        list.push((key.to_string(), state.clone()));
        while list.len() > config.conversations {
            list.remove(0);
        }
        state
    }

    pub fn len(&self) -> usize {
        self.conversations.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.conversations.lock().is_empty()
    }

    pub fn clear(&self) {
        self.conversations.lock().clear();
    }
}

/// What the observer decided for one request before judging: the plan whose windows are sent.
pub struct ConversationPlan {
    pub state: Arc<Mutex<ConversationState>>,
    pub plan: Plan,
}

impl IncrementalMemory {
    /// The first half of the observer's job (:659-666): touch the conversation, drop groups that
    /// no longer apply, and plan windows for everything not covered by a surviving group.
    #[allow(clippy::too_many_arguments)]
    pub fn plan(
        &self,
        key: &str,
        config: &IncrementalConfig,
        now: f64,
        pieces: &[Piece],
        frame: &Frame,
        budget: f64,
        policy_hash: &str,
    ) -> ConversationPlan {
        let state = self.conversation(key, config, now);
        let args = WindowArgs {
            pieces,
            frame,
            budget,
            max_windows: config.max_windows,
            sync_windows: config.sync_windows,
            reviewed: None,
        };
        let manifest = build_review_windows(args);
        let existing = valid_groups(&mut state.lock(), &manifest, policy_hash, config, now);
        let reviewed = covered_keys(&existing, &manifest);
        let plan = build_review_windows(WindowArgs {
            reviewed: Some(&reviewed),
            ..args
        });
        ConversationPlan { state, plan }
    }
}

/// The second half (:669-671): remember complete window verdicts, re-validate, summarize.
pub fn finish_conversation(
    job: &ConversationPlan,
    results: &[WindowResult],
    policy_hash: &str,
    config: &IncrementalConfig,
    now: f64,
) -> (ReviewSummary, Vec<Group>) {
    let mut state = job.state.lock();
    remember_groups(&mut state, results, &job.plan, policy_hash, config, now);
    let groups = valid_groups(&mut state, &job.plan, policy_hash, config, now);
    let summary = summarize_review(&job.plan, results, Some(&groups));
    (summary, groups)
}

// ---- summary -------------------------------------------------------------------------------

/// `summarizeReview` result.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewSummary {
    /// `pass`, `block` or `incomplete`.
    pub action: &'static str,
    pub observed_action: Option<&'static str>,
    pub category: Option<Value>,
    pub unavailable: usize,
    pub sync_block: bool,
    pub coverage_complete: bool,
    pub units_total: usize,
    pub units_covered: usize,
    pub units_pending: usize,
    pub reason: &'static str,
    pub review_performed: bool,
    pub cache_hit: bool,
}

impl ReviewSummary {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("action", Value::str(self.action));
        o.set(
            "observed_action",
            self.observed_action.map_or(Value::Null, Value::str),
        );
        o.set("category", self.category.clone().unwrap_or(Value::Null));
        o.set("unavailable", Value::Number(self.unavailable as f64));
        o.set("sync_block", Value::Bool(self.sync_block));
        o.set("coverage_complete", Value::Bool(self.coverage_complete));
        o.set("global_context_complete", Value::Bool(false));
        o.set(
            "coverage_scope",
            Value::str("current_manifest_segments_with_complete_intent"),
        );
        o.set("units_total", Value::Number(self.units_total as f64));
        o.set("units_covered", Value::Number(self.units_covered as f64));
        o.set("units_pending", Value::Number(self.units_pending as f64));
        o.set("reason", Value::str(self.reason));
        o.set("review_performed", Value::Bool(self.review_performed));
        o.set("cache_hit", Value::Bool(self.cache_hit));
        Value::Object(o)
    }
}

/// :499 `summarizeReview(plan, results, groups)`: partial success is never a full pass.
pub fn summarize_review(
    plan: &Plan,
    results: &[WindowResult],
    groups: Option<&[Group]>,
) -> ReviewSummary {
    // (action, category) of the completed reviews: the groups, or the complete results.
    let completed: Vec<(WindowAction, Option<Value>)> = match groups {
        Some(groups) => groups
            .iter()
            .map(|g| (g.action, g.category.clone()))
            .collect(),
        None => results
            .iter()
            .filter(|r| r.coverage_complete)
            .map(|r| (r.action, r.category.clone()))
            .collect(),
    };
    let covered: HashSet<String> = match groups {
        Some(groups) => covered_keys(groups, plan),
        None => results
            .iter()
            .filter(|r| r.coverage_complete)
            .flat_map(|r| plan.windows[r.window].covered_keys.iter().cloned())
            .collect(),
    };
    let units_covered = plan
        .all_keys
        .iter()
        .filter(|k| covered.contains(*k))
        .count();
    let missing = plan.all_keys.len() - units_covered;
    let complete = plan.coverage_reason.is_none() && missing == 0 && !completed.is_empty();
    let first_block = completed.iter().find(|(a, _)| *a == WindowAction::Block);
    let unavailable = results
        .iter()
        .filter(|r| r.action == WindowAction::Unavailable)
        .count();
    let reason = match plan.coverage_reason {
        Some(r) => r,
        None if complete => {
            if results.is_empty() {
                "cached_verdict"
            } else {
                "reviewed"
            }
        }
        None if unavailable > 0 => "judge_unavailable",
        None if plan.over_cap > 0 => "window_cap",
        None => "coverage_pending",
    };
    ReviewSummary {
        action: if complete {
            if first_block.is_some() {
                "block"
            } else {
                "pass"
            }
        } else {
            "incomplete"
        },
        observed_action: if first_block.is_some() {
            Some("block")
        } else if complete {
            Some("pass")
        } else {
            None
        },
        category: first_block.and_then(|(_, c)| c.clone()),
        unavailable,
        sync_block: results
            .iter()
            .any(|r| r.action == WindowAction::Block && r.sync),
        coverage_complete: complete,
        units_total: plan.all_keys.len(),
        units_covered,
        units_pending: missing,
        reason,
        review_performed: results.iter().any(|r| !r.skipped),
        cache_hit: groups.is_some() && results.is_empty() && complete,
    }
}

/// The observer's jsonl `incremental` object (:681-700) without the timing fields
/// (`duration_ms`, per-window `latency_ms` is kept as reported) — for comparisons and logs.
pub fn incremental_report(
    plan: &Plan,
    pieces: &[Piece],
    results: &[WindowResult],
    groups: &[Group],
    summary: &ReviewSummary,
    policy_hash: &str,
    superseded_requests: usize,
) -> Value {
    let Value::Object(mut o) = summary.to_value() else {
        return Value::Null;
    };
    o.set("schema", Value::str(SCHEMA));
    o.set("context_hash", Value::str(&plan.context_hash));
    o.set("policy_hash", Value::str(policy_hash));
    o.set("cached_groups_total", Value::Number(groups.len() as f64));
    o.set(
        "cached_groups",
        Value::Array(
            groups
                .iter()
                .take(64)
                .map(|g| {
                    let mut c = Object::new();
                    c.set("id", Value::str(&g.id));
                    c.set("action", Value::str(g.action.as_str()));
                    c.set("category", g.category.clone().unwrap_or(Value::Null));
                    Value::Object(c)
                })
                .collect(),
        ),
    );
    o.set("history_continuity", Value::str("not_verified"));
    o.set("pieces_total", Value::Number(pieces.len() as f64));
    o.set("pieces_new", Value::Number(plan.fresh.len() as f64));
    let chars =
        |it: &mut dyn Iterator<Item = &Piece>| it.map(|p| p.text.len()).sum::<usize>() as f64;
    o.set("chars_total", Value::Number(chars(&mut pieces.iter())));
    o.set(
        "chars_new",
        Value::Number(chars(&mut plan.fresh.iter().map(|&i| &pieces[i]))),
    );
    o.set(
        "windows_total",
        Value::Number((plan.windows.len() + plan.over_cap) as f64),
    );
    o.set("windows_over_cap", Value::Number(plan.over_cap as f64));
    let attempted: Vec<&WindowResult> = results.iter().filter(|r| !r.skipped).collect();
    o.set("windows_attempted", Value::Number(attempted.len() as f64));
    o.set(
        "judged_chars",
        Value::Number(attempted.iter().map(|r| r.chars).sum::<usize>() as f64),
    );
    o.set(
        "windows",
        Value::Array(results.iter().map(WindowResult::to_value).collect()),
    );
    o.set(
        "superseded_requests",
        Value::Number(superseded_requests as f64),
    );
    Value::Object(o)
}

/// `DISAGREE_WINDOWS`: blocked groups listed in a jsonl line.
pub const BLOCKED_UNITS_MAX: usize = DISAGREE_WINDOWS;

/// The `blocked_units` of a jsonl line: the units of the first three blocking groups.
pub fn blocked_units(groups: &[Group]) -> Vec<Vec<UnitRef>> {
    groups
        .iter()
        .filter(|g| g.action == WindowAction::Block)
        .take(BLOCKED_UNITS_MAX)
        .map(|g| g.units.clone())
        .collect()
}
