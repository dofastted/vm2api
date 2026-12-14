//! jev-intercept.mjs:1071 `matchHardPolicy`: the hard regex layer over the prepared document's
//! views. Rules are passed in (from settings `jev_intercept.rules` / `patterns`); the shipped
//! defaults are [`builtin_hard_rules`].

use vm2_jscompat::regexp::Regex;
use vm2_jscompat::string::{JsString, collapse_space, eq_str, slice_head, trim, w};

use crate::document::{hard_policy_views, is_negated_policy_match, is_policy_term_discussion};
use crate::node_consts::BUILTIN_HARD_RULES;

/// Longest rule source accepted (jev-intercept.mjs:101 `PATTERN_LEN`).
pub const PATTERN_LEN: usize = 400;

/// One configured rule (`{ category, source, enabled }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardRule {
    pub category: JsString,
    pub source: JsString,
    pub enabled: bool,
}

impl HardRule {
    pub fn new(category: &str, source: &str) -> Self {
        Self {
            category: w(category),
            source: w(source),
            enabled: true,
        }
    }
}

/// jev-intercept.mjs:438 `builtinHardRules()`.
pub fn builtin_hard_rules() -> Vec<HardRule> {
    BUILTIN_HARD_RULES
        .iter()
        .map(|(c, s)| HardRule::new(c, s))
        .collect()
}

/// The result of a hard-rule hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardMatch {
    pub category: JsString,
    /// The rule source, first 120 units.
    pub evidence: JsString,
    /// The matched text, whitespace collapsed, first 40 units (or the category).
    pub keyword: JsString,
}

/// A rule compiled once (`cleanPattern` + `new RegExp(source, 'gi')`).
pub struct CompiledRule {
    pub category: JsString,
    pub source: JsString,
    re: Regex,
}

/// jev-intercept.mjs:446 `cleanPattern` + :1065 `compileRule`: trimmed, ≤ 400 units, must compile.
pub fn compile_rule(category: &[u16], source: &[u16]) -> Option<CompiledRule> {
    let text = trim(source);
    if text.is_empty() || text.len() > PATTERN_LEN {
        return None;
    }
    // `new RegExp(text, 'i')` must succeed; matching uses the same source with 'gi'.
    Regex::from_units(text, "i").ok()?;
    let re = Regex::from_units(text, "gi").ok()?;
    Some(CompiledRule {
        category: category.to_vec(),
        source: text.to_vec(),
        re,
    })
}

/// The compiled rule list as `matchHardPolicy(text, extra, rules)` builds it: `rules = None`
/// means the builtin list; disabled rules are dropped; `extra` patterns are category `custom`.
pub fn compile_rules(rules: Option<&[HardRule]>, extra: &[JsString]) -> Vec<CompiledRule> {
    let builtin;
    let base: &[HardRule] = match rules {
        Some(r) => r,
        None => {
            builtin = builtin_hard_rules();
            &builtin
        }
    };
    let custom = w("custom");
    let mut out = Vec::new();
    for rule in base.iter().filter(|r| rules.is_none() || r.enabled) {
        let category = if rule.category.is_empty() {
            custom.clone()
        } else {
            rule.category.clone()
        };
        if let Some(c) = compile_rule(&category, &rule.source) {
            out.push(c);
        }
    }
    for source in extra {
        if let Some(c) = compile_rule(&custom, source) {
            out.push(c);
        }
    }
    out
}

/// Run compiled rules over the views of `text` (the loop of :1083).
pub fn match_compiled(text: &[u16], compiled: &[CompiledRule]) -> Option<HardMatch> {
    let views = hard_policy_views(text);
    for rule in compiled {
        for view in &views {
            let hay = &view.text;
            for found in rule.re.iter(hay) {
                if found.end() <= view.current_start {
                    continue;
                }
                if is_negated_policy_match(hay, found.start()) {
                    continue;
                }
                if eq_str(&rule.category, "crack")
                    && is_policy_term_discussion(hay, found.start(), found.text(hay))
                {
                    continue;
                }
                let keyword = slice_head(trim(&collapse_space(found.text(hay))), 40).to_vec();
                return Some(HardMatch {
                    category: rule.category.clone(),
                    evidence: slice_head(&rule.source, 120).to_vec(),
                    keyword: if keyword.is_empty() {
                        rule.category.clone()
                    } else {
                        keyword
                    },
                });
            }
        }
    }
    None
}

/// `matchHardPolicy(text, extra, rules)`.
pub fn match_hard_policy(
    text: &[u16],
    extra: &[JsString],
    rules: Option<&[HardRule]>,
) -> Option<HardMatch> {
    match_compiled(text, &compile_rules(rules, extra))
}
