//! policy-bounded-review.mjs `boundedActiveReview`: the server-selected limited review window
//! (64,000 UTF-16 units by default) that keeps the current request, the nearest human task, the
//! adopted reference and the required tool evidence whole, then fills the rest with recent
//! history. Costs are counted in JSON-escaped UTF-16 units like `JSON.stringify(x).length`.

use std::collections::BTreeMap;

use vm2_jscompat::json::{self, Object, Value, json_string_len};
use vm2_jscompat::string::{JsString, is_blank, slice_tail};

use super::read::{list_field, read_policy_document, str_field};

/// `ACTIVE_REVIEW_MAX_CHARS`.
pub const ACTIVE_REVIEW_MAX_CHARS: usize = 64_000;

/// The result of [`bounded_active_review`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveReview {
    pub document: JsString,
    pub required_complete: bool,
    pub coverage_complete: bool,
    /// `reason` (only on a denial).
    pub reason: Option<&'static str>,
}

impl ActiveReview {
    fn denied(reason: &'static str) -> Self {
        Self {
            document: Vec::new(),
            required_complete: false,
            coverage_complete: false,
            reason: Some(reason),
        }
    }
}

/// A required tool index as JS sees it (`Number.isInteger(i)` decides validity).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ToolIndex {
    Int(i64),
    /// A non-integer (or non-number) entry: always invalid.
    Invalid,
}

fn truthy_field(doc: &Object, key: &str) -> bool {
    doc.get(key).is_some_and(Value::truthy)
}

/// `boundedActiveReview(value, { requiredToolIndices, maxChars })`. `max_chars = None` is the
/// default (64,000); `Some(n)` is `Number(maxChars)` (`0`/NaN fall back to the default).
pub fn bounded_active_review(
    value: &[u16],
    required_tool_indices: &[ToolIndex],
    max_chars: Option<f64>,
) -> ActiveReview {
    let requested = match max_chars {
        Some(n) if n != 0.0 && !n.is_nan() => n,
        _ => ACTIVE_REVIEW_MAX_CHARS as f64,
    };
    let limit = (ACTIVE_REVIEW_MAX_CHARS as f64).min(256f64.max(requested)) as usize;
    select_active_review(value, required_tool_indices, limit)
}

/// The caller has validated the configured budget against the selected judge's limits.
pub(crate) fn select_active_review(
    value: &[u16],
    required_tool_indices: &[ToolIndex],
    limit: usize,
) -> ActiveReview {
    let source = read_policy_document(value);
    let Some(mut source) = source else {
        return ActiveReview::denied("source_incomplete");
    };
    if truthy_field(&source, "source_text_truncated")
        || truthy_field(&source, "tool_evidence_truncated")
    {
        return ActiveReview::denied("source_incomplete");
    }
    let current = str_field(&source, "current_user_request").to_vec();
    let instructions = list_field(&source, "client_instructions");
    if is_blank(&current) && !instructions.iter().any(|t| !is_blank(t)) {
        return ActiveReview::denied("missing_task_context");
    }
    source.remove("omitted");
    let whole = json::stringify(&Value::Object(source.clone()));
    let tools = list_field(&source, "tool_evidence");
    // `[...new Set(requiredToolIndices)]`
    let mut indices: Vec<ToolIndex> = Vec::new();
    for i in required_tool_indices {
        if !indices.contains(i) {
            indices.push(*i);
        }
    }
    let mut valid: Vec<usize> = Vec::new();
    for i in &indices {
        match i {
            ToolIndex::Int(n) if *n >= 0 && (*n as usize) < tools.len() => valid.push(*n as usize),
            _ => return ActiveReview::denied("required_evidence_missing"),
        }
    }
    if whole.len() <= limit {
        return ActiveReview {
            document: whole,
            required_complete: true,
            coverage_complete: true,
            reason: None,
        };
    }
    let prior = list_field(&source, "prior_user_requests");
    let mut sel_instructions: BTreeMap<usize, JsString> = BTreeMap::new();
    let mut sel_prior: BTreeMap<usize, JsString> = BTreeMap::new();
    let mut sel_tools: BTreeMap<usize, JsString> = BTreeMap::new();
    for i in &valid {
        sel_tools.insert(*i, tools[*i].clone());
    }
    let prior_index = prior.len() as i64 - 1;
    if prior_index >= 0 {
        sel_prior.insert(prior_index as usize, prior[prior_index as usize].clone());
    }
    if is_blank(&current) {
        if let Some(i) = instructions.iter().rposition(|t| !is_blank(t)) {
            sel_instructions.insert(i, instructions[i].clone());
        }
    }
    let policy_kind = source
        .get("policy_document")
        .cloned()
        .unwrap_or(Value::Null);
    let adopted = match source.get("adopted_reference") {
        Some(v) if v.truthy() => v.clone(),
        _ => Value::String(Vec::new()),
    };
    let build = |ci: &BTreeMap<usize, JsString>,
                 pr: &BTreeMap<usize, JsString>,
                 te: &BTreeMap<usize, JsString>,
                 tools_truncated: bool| {
        let list = |m: &BTreeMap<usize, JsString>| {
            Value::Array(m.values().cloned().map(Value::String).collect())
        };
        let mut o = Object::new();
        o.set("policy_document", policy_kind.clone());
        o.set("client_instructions", list(ci));
        o.set("prior_user_requests", list(pr));
        o.set("current_user_request", Value::String(current.clone()));
        o.set("adopted_reference", adopted.clone());
        o.set("tool_evidence", list(te));
        o.set("source_text_truncated", Value::Bool(true));
        o.set("tool_evidence_truncated", Value::Bool(tools_truncated));
        o.set("review_scope", Value::str("bounded_context"));
        json::stringify(&Value::Object(o))
    };
    let serialized = build(&sel_instructions, &sel_prior, &sel_tools, false);
    if serialized.len() > limit {
        return ActiveReview::denied("required_context_over_budget");
    }
    let mut used = serialized.len();
    let mut retain = |sel: &mut BTreeMap<usize, JsString>, index: usize, text: &[u16]| {
        if sel.contains_key(&index) || text.is_empty() {
            return;
        }
        let remaining = limit as i64 - used as i64;
        if remaining < 64 {
            return;
        }
        let remaining = remaining as usize;
        let comma = usize::from(!sel.is_empty());
        let full = json_string_len(text) + comma;
        if full <= remaining {
            sel.insert(index, text.to_vec());
            used += full;
            return;
        }
        let (mut lo, mut hi) = (1usize, text.len().min(remaining));
        let mut best: JsString = Vec::new();
        let mut best_cost = 0;
        while lo <= hi {
            let mid = (lo + hi) >> 1;
            let mut tail = slice_tail(text, mid);
            if tail.first().is_some_and(|c| (0xDC00..=0xDFFF).contains(c)) {
                tail = &tail[1..];
            }
            let cost = json_string_len(tail) + comma;
            if cost <= remaining {
                best = tail.to_vec();
                best_cost = cost;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        if !best.is_empty() {
            sel.insert(index, best);
            used += best_cost;
        }
    };
    for i in (0..tools.len()).rev() {
        retain(&mut sel_tools, i, &tools[i]);
    }
    for i in (0..instructions.len()).rev() {
        retain(&mut sel_instructions, i, &instructions[i]);
    }
    if prior_index > 0 {
        for i in (0..prior_index as usize).rev() {
            retain(&mut sel_prior, i, &prior[i]);
        }
    }
    let tools_truncated = sel_tools.len() != tools.len()
        || tools
            .iter()
            .enumerate()
            .any(|(i, t)| sel_tools.get(&i) != Some(t));
    let document = build(&sel_instructions, &sel_prior, &sel_tools, tools_truncated);
    // Node throws "bounded review accounting mismatch" here; the accounting is identical, so this
    // cannot happen. Treat it as a denial rather than panicking on the request path.
    if document.len() > limit {
        return ActiveReview::denied("required_context_over_budget");
    }
    ActiveReview {
        document,
        required_complete: true,
        coverage_complete: false,
        reason: None,
    }
}
