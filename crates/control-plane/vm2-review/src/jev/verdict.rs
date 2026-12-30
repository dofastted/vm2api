//! Judge answers and verdict objects (jev-intercept.mjs :1132-1153 `scoreBlocks`,
//! `dropLoneNearMiss`, `parsePolicyDecision`; :1336 `policyScores`; :1272 `unavailable`; the verdict
//! literals of `classifyJev` :1440-1538).
//!
//! A [`Verdict`] keeps its public fields as a JS object in Node's key order, so the value R5 logs
//! or compares is byte-identical to Node's; typed accessors read it.

use vm2_jscompat::json::{Object, Value};
use vm2_jscompat::string::{JsString, eq_str, w};

use super::config::{POLICY_NOUL_BAND, policy_line};

/// `policyScores(payload, cfg, questions)`: every asked id needs its own score in `[0, 1]`
/// (`{ noul }`, optional `type: 'noul'`); extra answers are ignored. `None` = unusable reply.
pub fn policy_scores(payload: &Value, ids: &[JsString]) -> Option<Vec<(JsString, f64)>> {
    let Value::Object(p) = payload else {
        return None;
    };
    let Some(Value::Object(answers)) = p.get("answers") else {
        return None;
    };
    if ids.is_empty() || ids.iter().any(|id| answers.get_units(id).is_none()) {
        return None;
    }
    let mut scores = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(Value::Object(answer)) = answers.get_units(id) else {
            return None;
        };
        let score = match answer.get("noul") {
            Some(Value::Number(n)) if n.is_finite() && (0.0..=1.0).contains(n) => *n,
            _ => return None,
        };
        if let Some(t) = answer.get("type") {
            if !matches!(t, Value::String(s) if eq_str(s, "noul")) {
                return None;
            }
        }
        // `scores[id] = …`: a repeated id keeps its first position (ids are unique in practice).
        match scores
            .iter_mut()
            .find(|(k, _): &&mut (JsString, f64)| k == id)
        {
            Some(slot) => slot.1 = score,
            None => scores.push((id.clone(), score)),
        }
    }
    Some(scores)
}

/// One blocking answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub category: JsString,
    pub score: f64,
}

impl Hit {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("category", Value::String(self.category.clone()));
        o.set("score", Value::Number(self.score));
        Value::Object(o)
    }
}

/// `scoreBlocks(score, cfg)`.
fn score_blocks(score: f64, threshold: f64, block_if_below: bool) -> bool {
    let below = score < policy_line(threshold);
    if block_if_below { below } else { !below }
}

/// `parsePolicyDecision(payload, cfg, questions)` → the hits (lowest score first, or highest when
/// `block_if_below` is off), with a lone near-miss dropped; `None` when the reply is unusable.
pub fn parse_policy_decision(
    payload: &Value,
    ids: &[JsString],
    threshold: f64,
    block_if_below: bool,
) -> Option<Vec<Hit>> {
    let scores = policy_scores(payload, ids)?;
    Some(hits_of(&scores, threshold, block_if_below))
}

/// The hits for already validated scores (`parsePolicyDecision` after `policyScores`).
pub fn hits_of(scores: &[(JsString, f64)], threshold: f64, block_if_below: bool) -> Vec<Hit> {
    let mut hits: Vec<Hit> = scores
        .iter()
        .filter(|(_, s)| score_blocks(*s, threshold, block_if_below))
        .map(|(c, s)| Hit {
            category: c.clone(),
            score: *s,
        })
        .collect();
    // Array#sort is stable, like `sort_by`.
    hits.sort_by(|a, b| {
        let d = if block_if_below {
            a.score - b.score
        } else {
            b.score - a.score
        };
        d.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal)
    });
    // `dropLoneNearMiss`
    if hits.len() == 1
        && block_if_below
        && hits[0].score >= policy_line(threshold) - POLICY_NOUL_BAND
    {
        return Vec::new();
    }
    hits
}

/// A `classifyJev` result. `fields` is the JS object Node returns (minus internal keys), in its
/// key order; `scores` is `_policyEvidence.scores` (what a replay reports).
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub fields: Object,
    pub scores: Vec<(JsString, f64)>,
    /// Set for the population-guard block (`populationError` is built by the caller).
    pub population: Option<crate::sensitive::population::PopulationScan>,
    /// Upstream judge `X-Request-Id` response header (excluded from `fields` for parity).
    pub judge_request_id: Option<String>,
    /// Provider preset that produced this decided verdict (e.g. `"safe_jev"`).
    pub judge_provider: Option<&'static str>,
}

fn s(text: &str) -> Value {
    Value::str(text)
}

impl Verdict {
    fn of(fields: Object) -> Self {
        Self {
            fields,
            scores: Vec::new(),
            population: None,
            judge_request_id: None,
            judge_provider: None,
        }
    }

    /// `{ action: 'pass', reason }`.
    pub fn pass(reason: &str) -> Self {
        let mut o = Object::new();
        o.set("action", s("pass"));
        o.set("reason", s(reason));
        Self::of(o)
    }

    /// `{ action: 'skipped', reason }`.
    pub fn skipped(reason: &str) -> Self {
        let mut o = Object::new();
        o.set("action", s("skipped"));
        o.set("reason", s(reason));
        Self::of(o)
    }

    /// The judge's decision: `{action:'block', category, categories, hits}` or
    /// `{action:'pass', reason:'safe'}`.
    pub fn decided(hits: &[Hit], scores: Vec<(JsString, f64)>) -> Self {
        let mut o = Object::new();
        if hits.is_empty() {
            o.set("action", s("pass"));
            o.set("reason", s("safe"));
        } else {
            o.set("action", s("block"));
            o.set("category", Value::String(hits[0].category.clone()));
            o.set(
                "categories",
                Value::Array(
                    hits.iter()
                        .map(|h| Value::String(h.category.clone()))
                        .collect(),
                ),
            );
            o.set(
                "hits",
                Value::Array(hits.iter().map(Hit::to_value).collect()),
            );
        }
        Self {
            scores,
            ..Self::of(o)
        }
    }

    /// `unavailable(config, detail)`: pass when `fail_open`, else a `safety` block.
    pub fn unavailable(fail_open: bool, detail: &[u16]) -> Self {
        let mut o = Object::new();
        if fail_open {
            o.set("action", s("pass"));
            o.set("reason", s("unavailable"));
        } else {
            o.set("action", s("block"));
            o.set("category", s("safety"));
            o.set("categories", Value::Array(vec![s("safety")]));
            o.set("reason", s("unavailable"));
        }
        if !detail.is_empty() {
            o.set("detail", Value::String(detail.to_vec()));
        }
        Self::of(o)
    }

    /// `{ action: 'block', reason: 'review_incomplete', detail }`.
    pub fn review_incomplete(tool_evidence: bool) -> Self {
        let mut o = Object::new();
        o.set("action", s("block"));
        o.set("reason", s("review_incomplete"));
        o.set(
            "detail",
            s(if tool_evidence {
                "工具证据不完整"
            } else {
                "审核上下文不完整"
            }),
        );
        Self::of(o)
    }

    /// `{ action: 'block', reason: 'sensitive_population', category: 'sensitive_population',
    /// populationError }` (the caller builds `populationError` from `population`).
    pub fn population_block(scan: crate::sensitive::population::PopulationScan) -> Self {
        let mut o = Object::new();
        o.set("action", s("block"));
        o.set("reason", s("sensitive_population"));
        o.set("category", s("sensitive_population"));
        Self {
            population: Some(scan),
            ..Self::of(o)
        }
    }

    /// `{ ...cached, reason: 'replay' }` (preserving `fallback_replay` for DeepSeek backup hits).
    pub fn replay(&self) -> Self {
        let mut v = self.clone();
        let is_fb = matches!(v.fields.get("fallback"), Some(Value::Bool(true)));
        v.fields.set(
            "reason",
            s(if is_fb { "fallback_replay" } else { "replay" }),
        );
        v
    }

    fn str_field(&self, key: &str) -> Option<&[u16]> {
        self.fields.get(key).and_then(Value::as_str)
    }

    /// `action`: `pass` | `block` | `skipped`.
    pub fn action(&self) -> &[u16] {
        self.str_field("action").unwrap_or(&[])
    }

    pub fn is_block(&self) -> bool {
        eq_str(self.action(), "block")
    }

    pub fn is_pass(&self) -> bool {
        eq_str(self.action(), "pass")
    }

    pub fn reason(&self) -> Option<&[u16]> {
        self.str_field("reason")
    }

    pub fn category(&self) -> Option<&[u16]> {
        self.str_field("category")
    }

    pub fn detail(&self) -> Option<&[u16]> {
        self.str_field("detail")
    }

    /// `verdict.policyAudit?.unavailable === true`.
    pub fn audit_unavailable(&self) -> bool {
        matches!(
            self.fields
                .get("policyAudit")
                .and_then(|a| a.get("unavailable")),
            Some(Value::Bool(true))
        )
    }

    /// `verdict.reviewedDocument` (kept when `policy_keep_document`).
    pub fn reviewed_document(&self) -> Option<&[u16]> {
        self.str_field("reviewedDocument")
    }

    /// The JS object Node returns.
    pub fn to_value(&self) -> Value {
        Value::Object(self.fields.clone())
    }

    /// `finish`'s default reason: `raw.reason || 'policy'`.
    pub fn finish_reason(&self) -> JsString {
        match self.reason() {
            Some(r) if !r.is_empty() => r.to_vec(),
            _ => w("policy"),
        }
    }
}

/// `{ ...scores }` as a JS object.
pub fn scores_value(scores: &[(JsString, f64)]) -> Value {
    let mut o = Object::new();
    for (k, v) in scores {
        o.set_units(k.clone(), Value::Number(*v));
    }
    Value::Object(o)
}
