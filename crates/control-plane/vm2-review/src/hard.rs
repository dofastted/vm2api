use vm2_jscompat::regexp::Regex;
use vm2_jscompat::string::{JsString, collapse_space, eq_str, slice_head, trim, w};

use crate::document::{hard_policy_views, is_negated_policy_match, is_policy_term_discussion};
use crate::node_consts::BUILTIN_HARD_RULES;

pub const PATTERN_LEN: usize = 400;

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

pub fn builtin_hard_rules() -> Vec<HardRule> {
    BUILTIN_HARD_RULES
        .iter()
        .map(|(c, s)| HardRule::new(c, s))
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardMatch {
    pub category: JsString,
    pub evidence: JsString,
    pub keyword: JsString,
}

pub struct CompiledRule {
    pub category: JsString,
    pub source: JsString,
    re: Regex,
}

pub fn compile_rule(category: &[u16], source: &[u16]) -> Option<CompiledRule> {
    let text = trim(source);
    if text.is_empty() || text.len() > PATTERN_LEN {
        return None;
    }
    Regex::from_units(text, "i").ok()?;
    let re = Regex::from_units(text, "gi").ok()?;
    Some(CompiledRule {
        category: category.to_vec(),
        source: text.to_vec(),
        re,
    })
}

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

pub fn match_hard_policy(
    text: &[u16],
    extra: &[JsString],
    rules: Option<&[HardRule]>,
) -> Option<HardMatch> {
    match_compiled(text, &compile_rules(rules, extra))
}
