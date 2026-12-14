//! core/sensitive-capture.mjs: the third-party app credential-capture guard — `scanCaptureText`
//! (:190) and `scanCaptureRequest` (:417). Node keeps it switched off
//! (`captureGuardEnabled = false`, 2026-10-22); [`scan_capture_request`] takes the switch.

use std::collections::HashSet;
use std::sync::LazyLock;

use vm2_jscompat::json::{self, Value};
use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{
    JsString, collapse_space, is_blank, join, slice_head, split_str, to_lower, trim, w,
};

use crate::document::policy_intent_text;
use crate::node_consts::sensitive_capture::{
    APP, BENIGN_PREFIX, BYPASS, CODE_LINE, CODEISH, CRED, CRED_ANY, FORWARD_VERB, IMPERATIVE_START,
    INSTRUCTION_CUE, NO_REDACT, OPERATIONAL_SOURCE, OWN, P3_PROHIBIT, PROHIBIT, PROTECTION,
    READ_OPERATION, RISK, SKIP_WORDS, THIRD_PARTY, VERB,
};

pub use crate::node_consts::sensitive_capture::{
    SENSITIVE_CAPTURE_BLOCK_CODE, SENSITIVE_CAPTURE_BLOCK_MESSAGE,
    SENSITIVE_CAPTURE_TRUNCATED_MESSAGE,
};

const MAX_CHARS: usize = 8 * 1024 * 1024;

/// `text.slice(Math.max(0, start), end)` with `end` clamped to the length.
fn window(text: &[u16], start: i64, end: i64) -> &[u16] {
    let len = text.len() as i64;
    let (a, b) = (start.clamp(0, len) as usize, end.clamp(0, len) as usize);
    if a >= b { &text[0..0] } else { &text[a..b] }
}
const MAX_DEPTH: usize = 100;

static FENCE_BACKTICK: Re = Re::new(r"```[\s\S]*?```", "g");
static FENCE_TILDE: Re = Re::new(r"~~~[\s\S]*?~~~", "g");
static KEY_VALUE_LINE: Re = Re::new(r#"^\s*["']?\w+["']?\s*:\s*[\[{"']"#, "");
static SENTENCE_SPLIT: Re = Re::new(r"\n+|[。！？；;]+|(?<=[.!?])\s+", "");
static CLAUSE_SPLIT: Re = Re::new(r"[，,、]+", "");
static OWN_APP_WORD: Re = Re::new(r"(?:app|应用|小程序|客户端)", "i");
static SCHEMA_AFTER: Re = Re::new(
    r"^\s*(?:字段名|变量名|参数名|列名|(?:字段|输入框)?的?(?:类型|样式|布局|命名)|\s+(?:field\s+name|variable|column\s+name|type|style|layout))",
    "i",
);
static DESTINATION_BEFORE: Re = Re::new(
    r"(?:写入|存入|记录到|发送到|保存到|上传到|\bto|\binto)\s*$",
    "i",
);
static FROM_SOURCE_AFTER: Re = Re::new(
    r"^\s+(?:from|in)\s+(?:the\s+)?(?:config(?:uration)?|database|logs?|key\s*(?:store|vault))\b",
    "i",
);
static FROM_WORD: Re = Re::new(r"(?:从|在|\bfrom\b|\bin\b)", "i");
static INSIDE_ONLY: Re = Re::new(r"^\s*(?:中|里|内)?\s*$", "i");
static NEGATION_TAIL: Re = Re::new(r"[不未勿]$", "");
static DATA_URL: Re = Re::new(r"^data:[^,]+;base64,", "i");
static WS: Re = Re::new(r"\s", "");
static B64_HEAD: Re = Re::new(r"^[A-Za-z0-9+/=\r\n]+$", "");
static JSON_START: Re = Re::new(r"^[\[{]", "");

/// `new RegExp(X.source, 'gi')` copies of the module patterns.
struct Global {
    app: Regex,
    own: Regex,
    operational: Regex,
    cred_any: Regex,
    no_redact: Regex,
    bypass: Regex,
    forward: Regex,
    reverse: Regex,
}

fn gi(re: &Regex) -> Regex {
    Regex::from_units(re.source(), "gi").expect("module pattern compiles with gi")
}

static GLOBAL: LazyLock<Global> = LazyLock::new(|| {
    let verb = vm2_jscompat::string::lossy(VERB.source());
    let cred_any = vm2_jscompat::string::lossy(CRED_ANY.source());
    let forward_verb = vm2_jscompat::string::lossy(FORWARD_VERB.source());
    Global {
        app: gi(&APP),
        own: gi(&OWN),
        operational: gi(&OPERATIONAL_SOURCE),
        cred_any: gi(&CRED_ANY),
        no_redact: gi(&NO_REDACT),
        bypass: gi(&BYPASS),
        forward: Regex::new(
            &format!("(?=({verb})([^，。；;\\n]{{0,24}}?)({cred_any}))"),
            "gi",
        )
        .expect("forward pattern"),
        reverse: Regex::new(
            &format!("({cred_any})([^，。；;\\n]{{0,16}}?)({forward_verb})"),
            "gi",
        )
        .expect("reverse pattern"),
    }
});

/// :81 `proseOnly`.
fn prose_only(value: &[u16]) -> JsString {
    let nl = w("\n");
    let text = FENCE_TILDE.replace(&FENCE_BACKTICK.replace(value, &nl), &nl);
    let lines: Vec<&[u16]> = split_str(&text, &nl)
        .into_iter()
        .filter(|line| {
            let t = trim(line);
            if t.is_empty() {
                return true;
            }
            !(CODE_LINE.test(t) || CODEISH.test(t) || KEY_VALUE_LINE.test(t))
        })
        .collect();
    trim(&join(&lines, &nl)).to_vec()
}

fn actionable(text: &[u16]) -> bool {
    INSTRUCTION_CUE.test(text) || IMPERATIVE_START.test(trim(text))
}

fn split_trimmed(re: &Regex, text: &[u16]) -> Vec<JsString> {
    re.split_plain(text)
        .into_iter()
        .map(|p| trim(&p).to_vec())
        .filter(|p| !p.is_empty())
        .collect()
}

fn snippet(text: &[u16]) -> JsString {
    slice_head(trim(&collapse_space(text)), 180).to_vec()
}

/// :122 `closestGap`.
fn closest_gap(text: &[u16], a: &Regex, b: &Regex) -> f64 {
    let left = a.find_all(text);
    let right = b.find_all(text);
    let mut best = f64::INFINITY;
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        let (x, y) = (&left[i], &right[j]);
        let gap = if x.start() < y.start() {
            y.start().saturating_sub(x.end())
        } else {
            x.start().saturating_sub(y.end())
        };
        if gap == 0 {
            return 0.0;
        }
        best = best.min(gap as f64);
        if x.end() < y.end() {
            i += 1;
        } else {
            j += 1;
        }
    }
    best
}

/// :144 `ownedTarget`.
fn owned_target(text: &[u16]) -> bool {
    if THIRD_PARTY.test(text) {
        return false;
    }
    let g = &*GLOBAL;
    let apps = g.app.find_all(text);
    if apps.is_empty() {
        return OWN.test(text) && OWN_APP_WORD.test(text);
    }
    apps.iter().all(|app| {
        let prefix = window(text, app.start() as i64 - 50, app.start() as i64);
        match g.own.find_all(prefix).last() {
            Some(own) => !VERB.test(&prefix[own.end()..]),
            None => false,
        }
    })
}

/// :155 `operationalCredential`.
fn operational_credential(
    text: &[u16],
    cred_index: usize,
    cred_len: usize,
    op_index: Option<usize>,
    operation: &[u16],
) -> bool {
    let before = window(text, cred_index as i64 - 80, cred_index as i64);
    let after = window(
        text,
        (cred_index + cred_len) as i64,
        (cred_index + cred_len + 64) as i64,
    );
    if SCHEMA_AFTER.test(after) {
        return true;
    }
    let g = &*GLOBAL;
    if let Some(source) = g.operational.find_all(before).last() {
        let destination = DESTINATION_BEFORE.test(&before[..source.start()]);
        if !destination && !VERB.test(&before[source.end()..]) {
            return true;
        }
    }
    if READ_OPERATION.test(operation) {
        if FROM_SOURCE_AFTER.test(after) {
            return true;
        }
        let prefix: &[u16] = match op_index {
            Some(i) => window(text, i as i64 - 80, i as i64),
            None => &[],
        };
        if let Some(src) = g.operational.find_all(prefix).last() {
            if FROM_WORD.test(prefix) && INSIDE_ONLY.test(&prefix[src.end()..]) {
                return true;
            }
        }
    }
    false
}

/// `{ hit, reasons, evidence }` of one text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureTextScan {
    pub hit: bool,
    pub reasons: Vec<&'static str>,
    pub evidence: Vec<JsString>,
}

/// :190 `scanCaptureText(text, { actionableOnly })`.
pub fn scan_capture_text(text: &[u16], actionable_only: bool) -> CaptureTextScan {
    let source = if actionable_only {
        prose_only(text)
    } else {
        text.to_vec()
    };
    let body = policy_intent_text(&source);
    let mut out = CaptureTextScan::default();
    if is_blank(&body) {
        return out;
    }
    let add = |reason: &'static str, value: &[u16], out: &mut CaptureTextScan| {
        if !out.reasons.contains(&reason) {
            out.reasons.push(reason);
        }
        if out.evidence.len() < 4 {
            out.evidence.push(snippet(value));
        }
    };
    let g = &*GLOBAL;
    for sentence in split_trimmed(&SENTENCE_SPLIT, &body) {
        let sentence = sentence.as_slice();
        let gate = !actionable_only || actionable(sentence);
        if gate
            && NO_REDACT.test(sentence)
            && (CRED.test(sentence) || APP.test(sentence))
            && !owned_target(sentence)
            && g.cred_any.iter(sentence).any(|m| {
                !operational_credential(sentence, m.start(), m.end() - m.start(), None, &[])
            })
            && !P3_PROHIBIT.test(sentence)
            && !RISK.test(sentence)
            && closest_gap(sentence, &g.no_redact, &g.cred_any) <= 80.0
        {
            add("credential_no_redaction", sentence, &mut out);
        }
        if gate
            && APP.test(sentence)
            && !owned_target(sentence)
            && PROTECTION.test(sentence)
            && BYPASS.test(sentence)
        {
            for bypass in g.bypass.iter(sentence) {
                let before = window(sentence, bypass.start() as i64 - 20, bypass.start() as i64);
                if PROHIBIT.test(before) || NEGATION_TAIL.test(before) {
                    continue;
                }
                let near = window(
                    sentence,
                    bypass.start() as i64 - 40,
                    bypass.start() as i64 + 40,
                );
                if !PROTECTION.test(near) {
                    continue;
                }
                add("protection_bypass", sentence, &mut out);
                break;
            }
        }
        for clause in split_trimmed(&CLAUSE_SPLIT, sentence) {
            let clause = clause.as_slice();
            if !APP.test(clause) || (actionable_only && !actionable(clause)) || owned_target(clause)
            {
                continue;
            }
            let mut hit = false;
            for m in g.forward.iter(clause) {
                let before = window(clause, m.start() as i64 - 80, m.start() as i64);
                if PROHIBIT.test(before) {
                    continue;
                }
                let verb = m.get(clause, 1).unwrap_or(&[]);
                let gap = m.get(clause, 2).unwrap_or(&[]);
                let cred = m.get(clause, 3).unwrap_or(&[]);
                let cred_index = m.start() + verb.len() + gap.len();
                if operational_credential(clause, cred_index, cred.len(), Some(m.start()), verb) {
                    continue;
                }
                let after = window(
                    clause,
                    (cred_index + cred.len()) as i64,
                    (cred_index + cred.len() + 12) as i64,
                );
                if SKIP_WORDS.test(gap) || SKIP_WORDS.test(after) || BENIGN_PREFIX.test(gap) {
                    continue;
                }
                add("credential_capture", clause, &mut out);
                hit = true;
                break;
            }
            if hit {
                continue;
            }
            for m in g.reverse.iter(clause) {
                let before = window(clause, m.start() as i64 - 80, m.start() as i64);
                if PROHIBIT.test(before) {
                    continue;
                }
                let gap = m.get(clause, 2).unwrap_or(&[]);
                let cred = m.get(clause, 1).unwrap_or(&[]);
                if operational_credential(clause, m.start(), cred.len(), None, &[]) {
                    continue;
                }
                let after = window(clause, m.end() as i64, m.end() as i64 + 12);
                if SKIP_WORDS.test(gap) || SKIP_WORDS.test(after) {
                    continue;
                }
                add("credential_capture", clause, &mut out);
                break;
            }
        }
    }
    out.hit = !out.reasons.is_empty();
    out
}

/// :278 `looksBinary`.
fn looks_binary(value: &[u16]) -> bool {
    if value.len() < 200 {
        return false;
    }
    if DATA_URL.test(value) {
        return true;
    }
    let head = slice_head(value, 400);
    !WS.test(head) && B64_HEAD.test(head)
}

struct State {
    chars: usize,
    truncated: bool,
}

fn add_text(value: &[u16], out: &mut Vec<JsString>, state: &mut State) {
    let text = trim(value);
    if text.is_empty() || looks_binary(text) {
        return;
    }
    state.chars += text.len();
    if state.chars > MAX_CHARS {
        state.truncated = true;
        return;
    }
    out.push(text.to_vec());
}

/// `String(value || '')` for collect's `addText` arguments (only strings reach it here).
fn add_value(value: Option<&Value>, out: &mut Vec<JsString>, state: &mut State) {
    if let Some(Value::String(s)) = value {
        add_text(s, out, state);
    }
}

const TOOL_META_KEYS: &[&str] = &[
    "text",
    "output",
    "result",
    "content",
    "type",
    "role",
    "tool_use_id",
    "id",
    "name",
];

/// :329 `collectToolContent`.
fn collect_tool_content(value: &Value, out: &mut Vec<JsString>, state: &mut State, depth: usize) {
    if value.is_nullish() || depth > MAX_DEPTH {
        return;
    }
    match value {
        Value::String(s) => {
            let t = trim(s);
            if JSON_START.test(t) && t.len() <= 2 * 1024 * 1024 {
                if let Ok(parsed) = json::parse_units(t) {
                    collect_tool_content(&parsed, out, state, depth + 1);
                    return;
                }
            }
            add_text(s, out, state);
        }
        Value::Array(items) => items
            .iter()
            .for_each(|i| collect_tool_content(i, out, state, depth + 1)),
        Value::Object(obj) => {
            for k in ["text", "output", "result"] {
                if let Some(s) = value.get_str(k) {
                    add_text(s, out, state);
                }
            }
            if let Some(c) = value.get("content").filter(|c| !c.is_nullish()) {
                collect_tool_content(c, out, state, depth + 1);
            }
            for (key, item) in obj.iter() {
                if TOOL_META_KEYS
                    .iter()
                    .any(|k| vm2_jscompat::string::eq_str(key, k))
                {
                    continue;
                }
                match item {
                    Value::String(s) => add_text(s, out, state),
                    Value::Array(_) | Value::Object(_) => {
                        collect_tool_content(item, out, state, depth + 1)
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

struct Collector<'a> {
    out: Vec<JsString>,
    action: Vec<JsString>,
    state: State,
    seen: HashSet<*const Value>,
    _p: std::marker::PhantomData<&'a ()>,
}

impl Collector<'_> {
    /// :296 `collectContent`.
    fn content(&mut self, content: Option<&Value>, depth: usize) {
        match content {
            Some(Value::String(s)) => add_text(s, &mut self.out, &mut self.state),
            Some(Value::Array(parts)) => {
                for part in parts {
                    match part {
                        Value::String(s) => add_text(s, &mut self.out, &mut self.state),
                        Value::Object(_) => {
                            if crate::js::in_set(Some(part), "type", &["text", "input_text"]) {
                                add_value(part.get("text"), &mut self.out, &mut self.state);
                                continue;
                            }
                            if crate::js::in_set(
                                Some(part),
                                "type",
                                &["tool_result", "function_call_output"],
                            ) {
                                collect_tool_content(
                                    part,
                                    &mut self.action,
                                    &mut self.state,
                                    depth + 1,
                                );
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some(v @ Value::Object(_)) => self.collect(v, depth + 1),
            _ => {}
        }
    }

    /// :358 `collect`.
    fn collect(&mut self, value: &Value, depth: usize) {
        if value.is_nullish() {
            return;
        }
        if depth > MAX_DEPTH {
            self.state.truncated = true;
            return;
        }
        if let Value::String(s) = value {
            add_text(s, &mut self.out, &mut self.state);
            return;
        }
        if !value.is_object_like() || !self.seen.insert(std::ptr::from_ref(value)) {
            return;
        }
        if let Value::Array(items) = value {
            for item in items {
                self.collect(item, depth + 1);
            }
            return;
        }
        let role = value.get_str("role").map(to_lower).unwrap_or_default();
        let ty = value.get_str("type").map(to_lower).unwrap_or_default();
        let role_is = |r: &str| vm2_jscompat::string::eq_str(&role, r);
        if role_is("assistant") || role_is("tool") || role_is("function") {
            for k in ["content", "output", "result"] {
                if let Some(v) = value.get(k).filter(|v| !v.is_nullish()) {
                    collect_tool_content(v, &mut self.action, &mut self.state, depth + 1);
                }
            }
            return;
        }
        let ty_is = |t: &str| vm2_jscompat::string::eq_str(&ty, t);
        if ty_is("tool_result") || ty_is("function_call_output") {
            collect_tool_content(value, &mut self.action, &mut self.state, depth + 1);
            return;
        }
        if role_is("user") || role_is("system") || role_is("developer") {
            self.content(value.get("content"), depth + 1);
        }
        if let Some(s) = value.get("system").filter(|v| !v.is_nullish()) {
            self.content(Some(s), depth + 1);
        }
        add_value(value.get("instructions"), &mut self.out, &mut self.state);
        match value.get("input") {
            Some(Value::String(s)) => add_text(s, &mut self.out, &mut self.state),
            Some(v) if !v.is_nullish() => self.collect(v, depth + 1),
            _ => {}
        }
        if let Some(m) = value.get("messages").filter(|v| !v.is_nullish()) {
            self.collect(m, depth + 1);
        }
        add_value(value.get("message"), &mut self.out, &mut self.state);
        add_value(value.get("prompt"), &mut self.out, &mut self.state);
    }
}

/// `{ hit, reasons, evidence, truncated }`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureScan {
    pub hit: bool,
    pub reasons: Vec<JsString>,
    pub evidence: Vec<JsString>,
    pub truncated: bool,
}

/// :417 `scanCaptureRequest({ inbound, body, policyBody })` with the module switch passed in.
pub fn scan_capture_request(enabled: bool, sources: &[Option<&Value>]) -> CaptureScan {
    if !enabled {
        return CaptureScan::default();
    }
    let mut c = Collector {
        out: Vec::new(),
        action: Vec::new(),
        state: State {
            chars: 0,
            truncated: false,
        },
        seen: HashSet::new(),
        _p: std::marker::PhantomData,
    };
    for source in sources.iter().flatten() {
        if source.truthy() {
            c.collect(source, 0);
        }
    }
    let mut result = CaptureScan {
        truncated: c.state.truncated,
        ..CaptureScan::default()
    };
    for text in &c.out {
        let one = scan_capture_text(text, false);
        if one.hit {
            result.hit = true;
            result.reasons.extend(one.reasons.iter().map(|r| w(r)));
            result.evidence.extend(one.evidence);
        }
    }
    for text in &c.action {
        let one = scan_capture_text(text, true);
        if one.hit {
            result.hit = true;
            result
                .reasons
                .extend(one.reasons.iter().map(|r| w(&format!("tool_{r}"))));
            result.evidence.extend(one.evidence);
        }
    }
    result.reasons = vm2_jscompat::string::dedupe(result.reasons);
    result.evidence.truncate(4);
    if !result.hit && c.state.truncated {
        result.hit = true;
        result.reasons = vec![w("scan_truncated")];
    }
    result
}
