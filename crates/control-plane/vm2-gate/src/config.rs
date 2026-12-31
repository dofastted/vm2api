use std::sync::Arc;

use vm2_jscompat::json::Value;
use vm2_review::distill::{DistillRules, normalize_distill_rules};
use vm2_review::hard::{CompiledRule, HardRule, compile_rules};
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::config::{JevConfig, read_jev_config};
use vm2_review::jev::strike::{PolicyMode, resolve_policy_mode};
use vm2_risk::policy::RefusalPolicy;

pub struct CompiledHard {
    pub with_distill: Vec<CompiledRule>,
    pub without_distill: Vec<CompiledRule>,
    pub scanned_with: bool,
    pub scanned_without: bool,
}

pub struct GateConfig {
    pub jev_value: Value,
    pub jev: JevConfig,
    pub distill_on: bool,
    pub distill: DistillRules,
    pub policy: RefusalPolicy,
    pub mode: PolicyMode,
    pub hard: CompiledHard,
    pub a: crate::a_jev_helper::APatches,
}

fn hard_for(
    builtins: &JevBuiltins,
    jev: &JevConfig,
    distill_on: bool,
    distill: bool,
) -> (Vec<CompiledRule>, bool) {
    let hard_on = jev.hard_regex_enabled;
    let base: &[HardRule] = jev.rules.as_deref().unwrap_or(&builtins.hard_rules);
    let rules: Vec<HardRule> = base
        .iter()
        .filter(|r| r.enabled)
        .filter(|r| {
            if vm2_jscompat::string::eq_str(&r.category, "distill") {
                distill_on && distill
            } else {
                hard_on
            }
        })
        .cloned()
        .collect();
    let extra: &[Vec<u16>] = if hard_on { &jev.patterns } else { &[] };
    let scanned = !rules.is_empty() || !extra.is_empty();
    (compile_rules(Some(&rules), extra), scanned)
}

impl GateConfig {
    pub fn new(
        builtins: &JevBuiltins,
        stored_jev: Option<&Value>,
        distill_raw: Option<&Value>,
        factory: &DistillRules,
        policy: RefusalPolicy,
        env_policy_mode: Option<&str>,
    ) -> Arc<GateConfig> {
        let jev_value = read_jev_config(builtins, stored_jev);
        Self::from_normalized(
            builtins,
            jev_value,
            distill_raw,
            factory,
            policy,
            env_policy_mode,
        )
    }

    pub fn from_normalized(
        builtins: &JevBuiltins,
        jev_value: Value,
        distill_raw: Option<&Value>,
        factory: &DistillRules,
        policy: RefusalPolicy,
        env_policy_mode: Option<&str>,
    ) -> Arc<GateConfig> {
        let jev = JevConfig::from_normalized(&jev_value);
        let distill_on = !matches!(
            distill_raw.and_then(|d| d.get("enabled")),
            Some(Value::Bool(false))
        );
        let distill = normalize_distill_rules(distill_raw, Some(factory));
        let (with_distill, scanned_with) = hard_for(builtins, &jev, distill_on, true);
        let (without_distill, scanned_without) = hard_for(builtins, &jev, distill_on, false);
        let mode = resolve_policy_mode(jev_value.get("policy_mode"), env_policy_mode);
        Arc::new(GateConfig {
            jev_value,
            jev,
            distill_on,
            distill,
            policy,
            mode,
            hard: CompiledHard {
                with_distill,
                without_distill,
                scanned_with,
                scanned_without,
            },
            a: crate::a_jev_helper::APatches::from_env(),
        })
    }
}
