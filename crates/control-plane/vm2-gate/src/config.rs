//! One settings snapshot of the gate: the normalized JEV config (`readJevConfig`), the distill
//! rules (`cfg.distill`, normalized against the factory once instead of on every call), the
//! refusal-guard policy and the hard rules compiled once (Node compiles them on every request).

use std::sync::Arc;

use vm2_jscompat::json::Value;
use vm2_review::distill::{DistillRules, normalize_distill_rules};
use vm2_review::hard::{CompiledRule, HardRule, compile_rules};
use vm2_review::jev::builtins::JevBuiltins;
use vm2_review::jev::config::{JevConfig, read_jev_config};
use vm2_review::jev::strike::{PolicyMode, resolve_policy_mode};
use vm2_risk::policy::RefusalPolicy;

/// What `hardRulesFor` + `matchHardPolicy` compile, for both answers of "distill rules apply"
/// (`distillOn && !isOpenaiPlatformModel`); the rule order is the configured order either way.
pub struct CompiledHard {
    /// Rules + `patterns` when distill-category rules apply.
    pub with_distill: Vec<CompiledRule>,
    /// Rules + `patterns` without the distill-category rules.
    pub without_distill: Vec<CompiledRule>,
    /// `rules.length > 0 || patterns.length > 0` for each variant (`scanned`).
    pub scanned_with: bool,
    pub scanned_without: bool,
}

/// A settings snapshot. Build it when settings change and share it (`Arc`) across requests.
pub struct GateConfig {
    /// `readJevConfig(settings)`: the normalized object (Node passes it around as `jev`).
    pub jev_value: Value,
    pub jev: JevConfig,
    /// `cfg.distill?.enabled !== false` on the raw object (`distillOn` reads the raw value).
    pub distill_on: bool,
    /// `normalizeDistillRules(cfg.distill)` (factory-filled).
    pub distill: DistillRules,
    pub policy: RefusalPolicy,
    /// `resolvePolicyMode(jev)` (`VM2_POLICY_MODE` read once by the caller).
    pub mode: PolicyMode,
    pub hard: CompiledHard,
    /// A-cluster gate switches (patches 17 / 17b, distill scan scope), read once from the process
    /// environment; all off unless the A cluster sets them (see [`crate::a_jev_helper`]).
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
    /// `stored_jev`: the `jev_intercept` setting (`None` = missing); `distill_raw`: `cfg.distill`;
    /// `factory`: the shipped `config/distill-rules.json` (`DistillRules::factory`);
    /// `env_policy_mode`: `VM2_POLICY_MODE` (read once at startup).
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

    /// From an already normalized jev object (what `readJevConfig` returned).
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
