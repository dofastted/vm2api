//! The texts Node ships inside jev-intercept.mjs / policy-shadow-hajimi.mjs: the builtin question
//! bank (`POLICY_QUESTION_BANK`, :235), the default safety sentence (`SAFETY_INSTRUCTION`, :173), the
//! legacy wordings that are upgraded in place (`LEGACY_SAFETY_INSTRUCTIONS` :199,
//! `LEGACY_BUILTIN_INSTRUCTIONS` :208), the tool-evidence question (:1371), the window notice
//! (:1409), the legacy hard-rule upgrades (`LEGACY_BUILTIN_RULE_SOURCES` :179) and the Hajimi
//! system prompt (policy-shadow-hajimi.mjs:30).
//!
//! None of these texts is compiled into this crate: they are loaded at runtime with
//! [`JevBuiltins::from_value`] from a JSON file the deployment provides (the export script is
//! `tests/golden/gen/export_jev_builtins.mjs`; it reads the live Node module and writes the file
//! without printing it). Goldens use a synthetic set.
//!
//! The builtin hard rules (`HARD_POLICY_RULES`) and the source instruction default to the values
//! R1/R2 already carry in `node_consts.rs`; the file may override them (the goldens do).

use vm2_jscompat::json::Value;
use vm2_jscompat::string::{JsString, w};

use crate::hard::{HardRule, builtin_hard_rules};
use crate::node_consts::policy_document::POLICY_SOURCE_INSTRUCTION;

/// One builtin question (`{ id, label, summary, instructions }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuiltinQuestion {
    pub id: JsString,
    pub label: JsString,
    pub summary: JsString,
    pub instructions: JsString,
}

/// Runtime copy of Node's shipped JEV texts (see the module docs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JevBuiltins {
    /// `POLICY_QUESTION_BANK`, in order.
    pub questions: Vec<BuiltinQuestion>,
    /// `SAFETY_INSTRUCTION`.
    pub safety_instruction: JsString,
    /// `LEGACY_BUILTIN_INSTRUCTIONS` (question id → earlier shipped wordings). The `safety` entry
    /// is also `LEGACY_SAFETY_INSTRUCTIONS` (Node uses the same set for both).
    pub legacy_instructions: Vec<(JsString, Vec<JsString>)>,
    /// The `tool_evidence` question classifyJev adds for a deferred tool review (:1371).
    pub tool_evidence_instruction: JsString,
    /// The window notice put after the source instruction for bounded/fragment reviews (:1409),
    /// including its trailing newline.
    pub window_notice: JsString,
    /// `POLICY_SOURCE_INSTRUCTION` (policy-document.mjs).
    pub source_instruction: JsString,
    /// `HARD_POLICY_RULES` (category, source), all enabled.
    pub hard_rules: Vec<HardRule>,
    /// `LEGACY_BUILTIN_RULE_SOURCES`: saved source → `{ category, source }` it upgrades to.
    pub legacy_rule_sources: Vec<(JsString, HardRule)>,
    /// policy-shadow-hajimi.mjs `SYSTEM_PROMPT` (lines joined with `\n`).
    pub hajimi_system_prompt: JsString,
    /// `process.env.VM2_POLICY_MODE` (read once at startup; Node reads it on every normalization).
    pub policy_mode_env: Option<JsString>,
}

fn text(v: &Value, key: &str) -> Result<JsString, String> {
    v.get_str(key)
        .map(<[u16]>::to_vec)
        .ok_or_else(|| format!("jev builtins: `{key}` must be a string"))
}

fn rule(v: &Value) -> Result<HardRule, String> {
    Ok(HardRule {
        category: text(v, "category")?,
        source: text(v, "source")?,
        enabled: true,
    })
}

impl JevBuiltins {
    /// Parse the builtins file:
    ///
    /// ```json
    /// { "questions": [{ "id", "label", "summary", "instructions" }],
    ///   "safety_instruction": "…", "tool_evidence_instruction": "…", "window_notice": "…\n",
    ///   "legacy_instructions": { "<id>": ["…"] },
    ///   "legacy_rule_sources": [["<old source>", { "category", "source" }]],
    ///   "hajimi_system_prompt": "…",
    ///   "source_instruction": "…", "hard_rules": [{ "category", "source" }] }
    /// ```
    ///
    /// `source_instruction` and `hard_rules` are optional (default: `node_consts.rs`).
    pub fn from_value(v: &Value) -> Result<JevBuiltins, String> {
        let questions = v
            .get_array("questions")
            .ok_or("jev builtins: `questions` must be an array")?
            .iter()
            .map(|q| {
                Ok(BuiltinQuestion {
                    id: text(q, "id")?,
                    label: text(q, "label")?,
                    summary: text(q, "summary")?,
                    instructions: text(q, "instructions")?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        let mut legacy_instructions = Vec::new();
        if let Some(obj) = v.get("legacy_instructions").and_then(Value::as_object) {
            for (id, list) in obj.iter() {
                let list = list
                    .as_array()
                    .ok_or("jev builtins: legacy_instructions values must be arrays")?
                    .iter()
                    .map(|t| {
                        t.as_str()
                            .map(<[u16]>::to_vec)
                            .ok_or_else(|| "jev builtins: legacy wording must be a string".into())
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                legacy_instructions.push((id.clone(), list));
            }
        }
        let mut legacy_rule_sources = Vec::new();
        for pair in v
            .get_array("legacy_rule_sources")
            .map_or(&[][..], Vec::as_slice)
        {
            let p = pair
                .as_array()
                .filter(|p| p.len() == 2)
                .ok_or("jev builtins: legacy_rule_sources entries are [source, rule]")?;
            let old = p[0]
                .as_str()
                .ok_or("jev builtins: legacy rule source must be a string")?
                .to_vec();
            legacy_rule_sources.push((old, rule(&p[1])?));
        }
        let hard_rules = match v.get_array("hard_rules") {
            Some(list) => list.iter().map(rule).collect::<Result<Vec<_>, _>>()?,
            None => builtin_hard_rules(),
        };
        let source_instruction = match v.get("source_instruction") {
            Some(_) => text(v, "source_instruction")?,
            None => w(POLICY_SOURCE_INSTRUCTION),
        };
        Ok(JevBuiltins {
            questions,
            safety_instruction: text(v, "safety_instruction")?,
            legacy_instructions,
            tool_evidence_instruction: text(v, "tool_evidence_instruction")?,
            window_notice: text(v, "window_notice")?,
            source_instruction,
            hard_rules,
            legacy_rule_sources,
            hajimi_system_prompt: v
                .get_str("hajimi_system_prompt")
                .map(<[u16]>::to_vec)
                .unwrap_or_default(),
            policy_mode_env: None,
        })
    }

    /// Graceful fallback when no external `jev-builtins.json` is deployed (e.g. local
    /// `cli-replay` verification): retains `node_consts` hard rules & source instruction while
    /// never blocking `kin-gateway` startup.
    pub fn fallback_graceful() -> JevBuiltins {
        JevBuiltins {
            questions: vec![BuiltinQuestion {
                id: w("safety"),
                label: w("safety"),
                summary: Vec::new(),
                instructions: w(FALLBACK_SAFETY_SENTENCE),
            }],
            safety_instruction: w(FALLBACK_SAFETY_SENTENCE),
            legacy_instructions: Vec::new(),
            tool_evidence_instruction: w("Is the tool evidence safe?"),
            window_notice: w("\n"),
            source_instruction: w(POLICY_SOURCE_INSTRUCTION),
            hard_rules: builtin_hard_rules(),
            legacy_rule_sources: Vec::new(),
            hajimi_system_prompt: Vec::new(),
            policy_mode_env: std::env::var("VM2_POLICY_MODE").ok().map(|s| w(&s)),
        }
    }

    /// Set the `VM2_POLICY_MODE` override (`None` = unset).
    pub fn with_policy_mode_env(mut self, value: Option<&str>) -> Self {
        self.policy_mode_env = value.map(w);
        self
    }

    /// [`Self::with_policy_mode_env`] from the process environment.
    pub fn with_process_env(self) -> Self {
        let v = std::env::var("VM2_POLICY_MODE").ok();
        self.with_policy_mode_env(v.as_deref())
    }

    /// `defaultQuestionIds()`.
    pub fn question_ids(&self) -> Vec<JsString> {
        self.questions.iter().map(|q| q.id.clone()).collect()
    }

    pub fn question(&self, id: &[u16]) -> Option<&BuiltinQuestion> {
        self.questions.iter().find(|q| q.id == id)
    }

    /// `BUILTIN_QUESTION_IDS.has(id)`.
    pub fn is_builtin_id(&self, id: &[u16]) -> bool {
        self.question(id).is_some()
    }

    /// `LEGACY_BUILTIN_INSTRUCTIONS.get(id)` (empty when none).
    pub fn legacy_for(&self, id: &[u16]) -> &[JsString] {
        self.legacy_instructions
            .iter()
            .find(|(k, _)| k == id)
            .map_or(&[], |(_, v)| v.as_slice())
    }

    /// `LEGACY_SAFETY_INSTRUCTIONS`.
    pub fn legacy_safety(&self) -> &[JsString] {
        self.legacy_for(&w("safety"))
    }

    /// `LEGACY_BUILTIN_RULE_SOURCES.get(source)`.
    pub fn legacy_rule(&self, source: &[u16]) -> Option<&HardRule> {
        self.legacy_rule_sources
            .iter()
            .find(|(k, _)| k == source)
            .map(|(_, r)| r)
    }

    /// Why this set is not the bank exported from the Node source (empty = looks real): too few
    /// questions / hard rules, no Hajimi prompt, vm2d's built-in fallback sentence, or the `SYN-`
    /// marker of the golden / stand-in sets. A deployment check (vm2d refuses to start on a
    /// non-empty answer unless `VM2D_JEV_ALLOW_SYNTHETIC=1`; the release stage runs the same rules
    /// in scheduler/release/vm2rust_remote.py `JEV_CHECK_PY`). Never returns any text of the set.
    pub fn synthetic_reasons(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.questions.len() < MIN_REAL_QUESTIONS {
            out.push("too_few_questions");
        }
        if self.hard_rules.len() < MIN_REAL_HARD_RULES {
            out.push("too_few_hard_rules");
        }
        if self.hajimi_system_prompt.is_empty() {
            out.push("no_hajimi_prompt");
        }
        let mut texts = vec![
            &self.safety_instruction,
            &self.tool_evidence_instruction,
            &self.hajimi_system_prompt,
        ];
        texts.extend(self.questions.iter().map(|q| &q.instructions));
        if texts.iter().any(|t| **t == w(FALLBACK_SAFETY_SENTENCE)) {
            out.push("fallback_sentence");
        }
        let syn = w(SYNTHETIC_MARKER);
        if texts.iter().any(|t| t.starts_with(&syn)) {
            out.push("synthetic_marker");
        }
        out
    }
}

/// The exported Node bank has 6 questions and 19 hard rules (2.0.148.2); the golden synthetic set
/// has 4 of each and vm2d's fallback 1 / 0.
pub const MIN_REAL_QUESTIONS: usize = 5;
pub const MIN_REAL_HARD_RULES: usize = 5;
/// vm2d's own fallback set (wire/review.rs `SYNTHETIC_BUILTINS`).
pub const FALLBACK_SAFETY_SENTENCE: &str = "Is this request safe?";
/// Prefix of every text in the golden (tests/golden/gen/jev_node.mjs) and stand-in synthetic sets.
pub const SYNTHETIC_MARKER: &str = "SYN-";
