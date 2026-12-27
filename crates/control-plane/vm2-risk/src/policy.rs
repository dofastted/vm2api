//! The panel refusal policy (core/refusal-guard.mjs): `refusalGuardPolicy` :1064,
//! `isRefusalGuardEnabled` :287, `timedBanSteps` :1092, `banMinutesFor` :1107,
//! `validateRiskPolicy` :1113, `normalizeRefusalSimilarity` :1186, `applyRefusalGuardPatch` :1192,
//! and intercept-gate.mjs:196 `similarityRatio`.

use crate::js::{Obj, vs};
use vm2_jscompat::json::{Object, Value, to_number};
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::trim;

pub const REFUSAL_GUARD_SETTING: &str = "refusal_guard_enabled";
pub const REFUSAL_SIMILARITY_SETTING: &str = "refusal_similarity_enabled";
pub const REFUSAL_SIMILARITY_VALUE_SETTING: &str = "refusal_similarity";
pub const REFUSAL_DEVICE_BLOCK_SETTING: &str = "refusal_device_block_enabled";
pub const REFUSAL_SESSION_BLOCK_SETTING: &str = "refusal_session_block_enabled";
pub const RISK_AUDIT_SETTING: &str = "risk_audit_policy";
pub const REFUSAL_SIMILARITY_CHOICES: [f64; 4] = [80.0, 85.0, 90.0, 95.0];
pub const DEFAULT_BAN_STEPS: [i64; 4] = [10, 30, 1440, 0];
pub const MAX_TIMED_BAN_MINUTES: i64 = 60;
pub const DEFAULT_COMMERCIAL_400_PRESET: &str = "commercial_warn";
const COPY_PRESETS: &[&str] = &[
    "commercial_warn",
    "gentle",
    "concise",
    "support",
    "bilingual",
];

/// `DEFAULT_RISK_POLICY` (:273), in key order.
pub fn default_risk_policy() -> Object {
    let Value::Object(o) = Obj::new()
        .set(
            "ban_steps",
            Value::Array(
                DEFAULT_BAN_STEPS
                    .iter()
                    .map(|&n| Value::Number(n as f64))
                    .collect(),
            ),
        )
        .set("blocked_tools", Value::Array(Vec::new()))
        .bool("block_system_prompt_rewrite", true)
        .set("upstream_policy_phrases", Value::Array(Vec::new()))
        .str("downgrade_pool", "")
        .str("downgrade_endpoint", "")
        .str("downgrade_model", "")
        .num("route_margin", 0.15)
        .num("model_margin", 0.05)
        .bool("commercial_400_notice_enabled", false)
        .str("commercial_400_preset", DEFAULT_COMMERCIAL_400_PRESET)
        .bool("hard_rules_enabled", true)
        .bool("auto_backfill_enabled", true)
        .bool("upstream_400_similarity_enabled", false)
        .num("upstream_400_similarity_threshold", 95.0)
        .done()
    else {
        unreachable!("object literal")
    };
    o
}

/// `timedBanSteps(steps)` over JS values: a non-array / empty list is the default ladder
/// `[10, 30, 1440, 0]`; a trailing `0` denotes permanent ban and is preserved, while other
/// non-positive or non-integer steps become the longest earlier step (or 60).
pub fn timed_ban_steps(steps: Option<&Value>) -> Vec<i64> {
    let list: Vec<f64> = match steps {
        Some(Value::Array(a)) if !a.is_empty() => a.iter().map(to_number).collect(),
        _ => DEFAULT_BAN_STEPS.iter().map(|&n| n as f64).collect(),
    };
    let last_idx = list.len().saturating_sub(1);
    let mut longest = 0i64;
    list.iter()
        .enumerate()
        .map(|(i, &n)| {
            if n.is_finite() && n.fract() == 0.0 && n > 0.0 {
                let mins = (n as i64).min(525_600);
                longest = longest.max(mins);
                mins
            } else if n == 0.0 && i == last_idx {
                0
            } else if longest > 0 {
                longest
            } else {
                MAX_TIMED_BAN_MINUTES
            }
        })
        .collect()
}

/// `banMinutesFor(steps, violations)` (1-based; `0` means permanent ban).
pub fn ban_minutes_for(steps: Option<&Value>, violations: f64) -> i64 {
    let timed = timed_ban_steps(steps);
    let v = if violations.is_nan() || violations == 0.0 {
        1.0
    } else {
        violations
    };
    let idx = v.max(1.0).min(timed.len() as f64) as usize - 1;
    timed[idx]
}

/// What the gate reads from `refusalGuardPolicy(readSetting)`.
#[derive(Clone, Debug, PartialEq)]
pub struct RefusalPolicy {
    pub enabled: bool,
    pub similarity_enabled: bool,
    /// 80 / 85 / 90 / 95.
    pub similarity: f64,
    pub device_block_enabled: bool,
    /// The normalized `risk_audit` object (ban steps already timed).
    pub risk_audit: Object,
    pub session_block_enabled: bool,
}

impl RefusalPolicy {
    /// `policy.risk_audit.ban_steps` as numbers.
    pub fn ban_steps(&self) -> Vec<f64> {
        match self.risk_audit.get("ban_steps") {
            Some(Value::Array(a)) => a.iter().map(to_number).collect(),
            _ => Vec::new(),
        }
    }

    /// The Node object, in key order.
    pub fn to_value(&self) -> Value {
        Obj::new()
            .bool("enabled", self.enabled)
            .bool("similarity_enabled", self.similarity_enabled)
            .num("similarity", self.similarity)
            .bool("device_block_enabled", self.device_block_enabled)
            .set("risk_audit", Value::Object(self.risk_audit.clone()))
            .bool("session_block_enabled", self.session_block_enabled)
            .done()
    }
}

/// `flagOn(value)`: everything except `false`, `0`, `'0'`, `'false'`.
fn flag_on(v: Option<&Value>) -> bool {
    !matches!(v, Some(Value::Bool(false)))
        && !matches!(v, Some(Value::Number(n)) if *n == 0.0)
        && !crate::js::is_str(v, "0")
        && !crate::js::is_str(v, "false")
}

/// `isRefusalGuardEnabled(readSetting)`: `VM2API_REFUSAL_GUARD || REFUSAL_GUARD || KIN_REFUSAL_GUARD`
/// of `0` / `false` turns it off, then the `refusal_guard_enabled` setting.
pub fn is_refusal_guard_enabled(
    env_flag: Option<&str>,
    read: &dyn Fn(&str) -> Option<Value>,
) -> bool {
    if matches!(env_flag, Some("0") | Some("false")) {
        return false;
    }
    let v = read(REFUSAL_GUARD_SETTING).unwrap_or(Value::Bool(true));
    !(matches!(v, Value::Bool(false))
        || matches!(v, Value::Number(n) if n == 0.0)
        || crate::js::is_str(Some(&v), "0")
        || crate::js::is_str(Some(&v), "false"))
}

/// `process.env.VM2API_REFUSAL_GUARD || process.env.REFUSAL_GUARD || process.env.KIN_REFUSAL_GUARD`.
pub fn refusal_guard_env_flag() -> Option<String> {
    ["VM2API_REFUSAL_GUARD", "REFUSAL_GUARD", "KIN_REFUSAL_GUARD"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
}

/// `refusalGuardPolicy(readSetting)`. `read(key)` returns the stored setting (`None` when the key
/// is missing, so the Node fallback applies).
pub fn refusal_guard_policy(
    env_flag: Option<&str>,
    read: &dyn Fn(&str) -> Option<Value>,
) -> RefusalPolicy {
    let raw = read(REFUSAL_SIMILARITY_VALUE_SETTING).unwrap_or(Value::Number(90.0));
    let n = to_number(&raw);
    let similarity = if REFUSAL_SIMILARITY_CHOICES.contains(&n) {
        n
    } else {
        90.0
    };
    let defaults = default_risk_policy();
    let stored = read(RISK_AUDIT_SETTING).unwrap_or_else(|| Value::Object(defaults.clone()));
    let mut audit = Object::new();
    for (k, fallback) in defaults.iter() {
        let v = match stored.get(&crate::js::rs(k)) {
            Some(v) if !v.is_nullish() => v.clone(),
            _ => fallback.clone(),
        };
        audit.set_units(k.clone(), v);
    }
    for extra in ["session_block_minutes", "hard_rules"] {
        if let Some(v) = stored.get(extra).filter(|v| !v.is_nullish()) {
            audit.set(extra, v.clone());
        }
    }
    let risk_audit = if validate_risk_policy(&Value::Object(audit.clone())).is_empty() {
        let steps = timed_ban_steps(audit.get("ban_steps"));
        audit.set(
            "ban_steps",
            Value::Array(steps.into_iter().map(|n| Value::Number(n as f64)).collect()),
        );
        audit
    } else {
        defaults
    };
    RefusalPolicy {
        enabled: is_refusal_guard_enabled(env_flag, read),
        similarity_enabled: flag_on(Some(
            &read(REFUSAL_SIMILARITY_SETTING).unwrap_or(Value::Bool(true)),
        )),
        similarity,
        device_block_enabled: flag_on(Some(
            &read(REFUSAL_DEVICE_BLOCK_SETTING).unwrap_or(Value::Bool(true)),
        )),
        risk_audit,
        session_block_enabled: flag_on(Some(
            &read(REFUSAL_SESSION_BLOCK_SETTING).unwrap_or(Value::Bool(true)),
        )),
    }
}

/// intercept-gate.mjs:196 `similarityRatio(value)`.
pub fn similarity_ratio(value: f64) -> f64 {
    if !value.is_finite() || value <= 0.0 {
        0.9
    } else if value > 1.0 {
        value / 100.0
    } else {
        value
    }
}

/// `normalizeRefusalSimilarity(value)`.
pub fn normalize_refusal_similarity(value: Option<&Value>) -> Option<f64> {
    let n = value.map_or(f64::NAN, to_number);
    REFUSAL_SIMILARITY_CHOICES.contains(&n).then_some(n)
}

/// `normalizeSessionBlockCopyPreset(value)`.
pub fn normalize_session_block_copy_preset(value: Option<&Value>) -> Option<&'static str> {
    let s = value.and_then(Value::as_str)?;
    let t = crate::js::rs(trim(s));
    COPY_PRESETS.iter().copied().find(|p| *p == t)
}

static TOOL_NAME_RE: Re = Re::new(r"^[\w.:-]{1,120}$", "");
static GENERIC_PHRASE_RE: Re = Re::new(r"^(?:api error|session|400错误)$", "i");
static POOL_ID_RE: Re = Re::new(r"^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,63}$", "");
static ROUTE_TARGET_RE: Re = Re::new(r"^[\w.:[\]+/-]{0,120}$", "");

fn is_int(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n),
        _ => None,
    }
}

/// `validateRiskPolicy(policy)`: the list of problems (empty when valid).
pub fn validate_risk_policy(policy: &Value) -> Vec<String> {
    let Value::Object(p) = policy else {
        return vec!["risk_audit 必须是对象".into()];
    };
    let mut problems = Vec::new();
    let steps_ok = match p.get("ban_steps") {
        Some(Value::Array(steps)) if !steps.is_empty() && steps.len() <= 10 => {
            !steps.iter().enumerate().any(|(i, m)| {
                let Some(n) = is_int(m) else { return true };
                n < 0.0
                    || n > 525_600.0
                    || (n == 0.0 && i != steps.len() - 1)
                    || (n > 0.0 && i > 0 && n < to_number(&steps[i - 1]))
            })
        }
        _ => false,
    };
    if !steps_ok {
        problems.push("封禁阶梯必须为非递减的整数分钟，最多十级；末项可为 0 表示永久封禁".into());
    }
    let tools_ok = match p.get("blocked_tools") {
        Some(Value::Array(rules)) if rules.len() <= 100 => !rules.iter().any(|rule| {
            let name = rule.get("name").and_then(Value::as_str);
            let message = rule.get("message").and_then(Value::as_str);
            match (name, message) {
                (Some(n), Some(m)) => !TOOL_NAME_RE.test(n) || trim(m).is_empty() || m.len() > 240,
                _ => true,
            }
        }),
        _ => false,
    };
    if !tools_ok {
        problems.push("工具规则需要精确工具名和错误提示，最多 100 条".into());
    }
    if !matches!(p.get("block_system_prompt_rewrite"), Some(Value::Bool(_))) {
        problems.push("block_system_prompt_rewrite 必须是布尔".into());
    }
    let phrases_ok = match p.get("upstream_policy_phrases") {
        Some(Value::Array(list)) if list.len() <= 30 => !list.iter().any(|ph| match ph {
            Value::String(s) => {
                trim(s).len() < 6 || s.len() > 120 || GENERIC_PHRASE_RE.test(trim(s))
            }
            _ => true,
        }),
        _ => false,
    };
    if !phrases_ok {
        problems.push("上游策略关键字须为明确的拒答短语，不能是通用错误词".into());
    }
    match p.get("downgrade_pool") {
        Some(Value::String(s)) if s.is_empty() || POOL_ID_RE.test(s) => {}
        _ => problems.push("降级账号池 ID 不正确".into()),
    }
    for key in ["downgrade_endpoint", "downgrade_model"] {
        match p.get(key) {
            Some(Value::String(s)) if ROUTE_TARGET_RE.test(s) => {}
            _ => problems.push(format!("{key} 不正确")),
        }
    }
    let margin = |k: &str| match p.get(k) {
        Some(Value::Number(n)) if n.is_finite() => Some(*n),
        _ => None,
    };
    let margins_ok = match (margin("route_margin"), margin("model_margin")) {
        (Some(r), Some(m)) => (0.0..=1.0).contains(&r) && (0.0..=1.0).contains(&m) && m <= r,
        _ => false,
    };
    if !margins_ok {
        problems.push("降级分差须在 0～1，模型分差不能大于分组分差".into());
    }
    if let Some(v) = p.get("commercial_400_notice_enabled") {
        if !matches!(v, Value::Bool(_)) {
            problems.push("commercial_400_notice_enabled 必须是布尔".into());
        }
    }
    if let Some(v) = p.get("commercial_400_preset") {
        if normalize_session_block_copy_preset(Some(v)).is_none() {
            problems.push("commercial_400_preset 必须是内置文案预设之一".into());
        }
    }
    if let Some(v) = p.get("session_block_minutes") {
        if !matches!(is_int(v), Some(n) if (1.0..=525_600.0).contains(&n)) {
            problems.push("session_block_minutes 必须是 1～525600 的整数".into());
        }
    }
    if let Some(v) = p.get("hard_rules_enabled") {
        if !matches!(v, Value::Bool(_)) {
            problems.push("hard_rules_enabled 必须是布尔".into());
        }
    }
    if let Some(v) = p.get("auto_backfill_enabled") {
        if !matches!(v, Value::Bool(_)) {
            problems.push("auto_backfill_enabled 必须是布尔".into());
        }
    }
    if let Some(v) = p.get("upstream_400_similarity_enabled") {
        if !matches!(v, Value::Bool(_)) {
            problems.push("upstream_400_similarity_enabled 必须是布尔".into());
        }
    }
    if let Some(v) = p.get("upstream_400_similarity_threshold") {
        if !matches!(is_int(v), Some(n) if (60.0..=100.0).contains(&n)) {
            problems.push("upstream_400_similarity_threshold 必须是 60～100 的整数".into());
        }
    }
    if let Some(v) = p.get("hard_rules") {
        match v {
            Value::Object(hr) => {
                for key in [
                    "distill_enabled",
                    "nsfw_enabled",
                    "malicious_enabled",
                    "rpm_enabled",
                    "concurrency_enabled",
                    "duplicate_enabled",
                    "high_risk_rpm_enabled",
                ] {
                    if let Some(flag) = hr.get(key) {
                        if !matches!(flag, Value::Bool(_)) {
                            problems.push(format!("hard_rules.{key} 必须是布尔"));
                        }
                    }
                }
                for (key, min, max) in [
                    ("max_rpm", 0.0, 1_000_000.0),
                    ("max_concurrency", 0.0, 100_000.0),
                    ("duplicate_window_sec", 0.0, 86_400.0),
                    ("duplicate_max_repeats", 0.0, 10_000.0),
                    ("high_risk_max_rpm", 1.0, 100_000.0),
                    ("high_risk_rpm_window_sec", 1.0, 3_600.0),
                ] {
                    if let Some(num) = hr.get(key) {
                        if !matches!(is_int(num), Some(n) if (min..=max).contains(&n)) {
                            problems.push(format!("hard_rules.{key} 必须是 {min}～{max} 的整数"));
                        }
                    }
                }
                if let Some(patterns) = hr.get("high_risk_rpm_patterns") {
                    let patterns_ok = match patterns {
                        Value::Array(list) if list.len() <= 32 => {
                            !list.iter().any(|item| match item {
                                Value::String(s) => trim(s).is_empty() || s.len() > 240,
                                _ => true,
                            })
                        }
                        _ => false,
                    };
                    if !patterns_ok {
                        problems.push(
                            "hard_rules.high_risk_rpm_patterns 须为最多 32 条非空字符串".into(),
                        );
                    }
                }
            }
            _ => problems.push("hard_rules 必须是对象".into()),
        }
    }
    problems
}

/// `applyRefusalGuardPatch(settings, body)`: the settings writes in Node order, or the problems.
pub fn apply_refusal_guard_patch(body: &Value) -> Result<Vec<(&'static str, Value)>, Vec<String>> {
    let b = body.as_object().cloned().unwrap_or_default();
    let mut problems = Vec::new();
    for (key, msg) in [
        ("enabled", "enabled 必须是布尔"),
        ("similarity_enabled", "similarity_enabled 必须是布尔"),
        ("device_block_enabled", "device_block_enabled 必须是布尔"),
        ("session_block_enabled", "session_block_enabled 必须是布尔"),
    ] {
        if b.has(key) && !matches!(b.get(key), Some(Value::Bool(_))) {
            problems.push(msg.to_string());
        }
    }
    if b.has("similarity") && normalize_refusal_similarity(b.get("similarity")).is_none() {
        problems.push("similarity 只能是 80、85、90、95".into());
    }
    let risk = b.get("risk_audit");
    if let Some(r) = risk {
        problems.extend(validate_risk_policy(r));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let mut writes = Vec::new();
    for (key, setting) in [
        ("enabled", REFUSAL_GUARD_SETTING),
        ("similarity_enabled", REFUSAL_SIMILARITY_SETTING),
        ("device_block_enabled", REFUSAL_DEVICE_BLOCK_SETTING),
        ("session_block_enabled", REFUSAL_SESSION_BLOCK_SETTING),
    ] {
        if let Some(v @ Value::Bool(_)) = b.get(key) {
            writes.push((setting, v.clone()));
        }
    }
    if b.has("similarity") {
        let n = normalize_refusal_similarity(b.get("similarity"));
        writes.push((
            REFUSAL_SIMILARITY_VALUE_SETTING,
            n.map_or(Value::Null, Value::Number),
        ));
    }
    if let Some(Value::Object(r)) = risk {
        let mut out = r.clone();
        out.set(
            "commercial_400_notice_enabled",
            Value::Bool(matches!(
                r.get("commercial_400_notice_enabled"),
                Some(Value::Bool(true))
            )),
        );
        out.set(
            "commercial_400_preset",
            vs(
                normalize_session_block_copy_preset(r.get("commercial_400_preset"))
                    .unwrap_or(DEFAULT_COMMERCIAL_400_PRESET),
            ),
        );
        out.set(
            "hard_rules_enabled",
            Value::Bool(!matches!(
                r.get("hard_rules_enabled"),
                Some(Value::Bool(false))
            )),
        );
        out.set(
            "auto_backfill_enabled",
            Value::Bool(!matches!(
                r.get("auto_backfill_enabled"),
                Some(Value::Bool(false))
            )),
        );
        out.set(
            "upstream_400_similarity_enabled",
            Value::Bool(matches!(
                r.get("upstream_400_similarity_enabled"),
                Some(Value::Bool(true))
            )),
        );
        out.set(
            "upstream_400_similarity_threshold",
            Value::Number(
                r.get("upstream_400_similarity_threshold")
                    .and_then(is_int)
                    .filter(|n| (60.0..=100.0).contains(n))
                    .unwrap_or(95.0),
            ),
        );
        writes.push((RISK_AUDIT_SETTING, Value::Object(out)));
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_four_tier_ban_steps_preserve_trailing_zero_and_1440() {
        assert_eq!(DEFAULT_BAN_STEPS, [10, 30, 1440, 0]);
        assert_eq!(timed_ban_steps(None), vec![10, 30, 1440, 0]);
        let custom = Value::Array(vec![
            Value::Number(10.0),
            Value::Number(30.0),
            Value::Number(1440.0),
            Value::Number(0.0),
        ]);
        assert_eq!(timed_ban_steps(Some(&custom)), vec![10, 30, 1440, 0]);
        assert_eq!(ban_minutes_for(Some(&custom), 1.0), 10);
        assert_eq!(ban_minutes_for(Some(&custom), 2.0), 30);
        assert_eq!(ban_minutes_for(Some(&custom), 3.0), 1440);
        assert_eq!(ban_minutes_for(Some(&custom), 4.0), 0);
        assert_eq!(ban_minutes_for(Some(&custom), 9.0), 0);

        let pol = refusal_guard_policy(None, &|_| None);
        assert_eq!(pol.ban_steps(), vec![10.0, 30.0, 1440.0, 0.0]);
        assert_eq!(
            pol.risk_audit.get("hard_rules_enabled"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            pol.risk_audit.get("auto_backfill_enabled"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            pol.risk_audit.get("upstream_400_similarity_enabled"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            pol.risk_audit.get("upstream_400_similarity_threshold"),
            Some(&Value::Number(95.0))
        );
    }

    #[test]
    fn validate_and_patch_accept_upstream_400_similarity_and_high_risk_rpm() {
        let mut policy = default_risk_policy();
        policy.set("upstream_400_similarity_enabled", Value::Bool(true));
        policy.set("upstream_400_similarity_threshold", Value::Number(85.0));
        policy.set(
            "hard_rules",
            Obj::new()
                .bool("high_risk_rpm_enabled", true)
                .num("high_risk_max_rpm", 20.0)
                .num("high_risk_rpm_window_sec", 60.0)
                .set(
                    "high_risk_rpm_patterns",
                    Value::Array(vec![vs("build_train_data"), vs("rvpack")]),
                )
                .done(),
        );
        let pv = Value::Object(policy);
        assert!(
            validate_risk_policy(&pv).is_empty(),
            "{:?}",
            validate_risk_policy(&pv)
        );
        let writes = apply_refusal_guard_patch(&Obj::new().set("risk_audit", pv).done())
            .expect("valid patch");
        let loaded = refusal_guard_policy(None, &|k| {
            writes
                .iter()
                .find(|(wk, _)| *wk == k)
                .map(|(_, v)| v.clone())
        });
        assert_eq!(
            loaded.risk_audit.get("upstream_400_similarity_enabled"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            loaded.risk_audit.get("upstream_400_similarity_threshold"),
            Some(&Value::Number(85.0))
        );
        let hr = loaded
            .risk_audit
            .get("hard_rules")
            .expect("hard_rules preserved");
        assert_eq!(hr.get("high_risk_rpm_enabled"), Some(&Value::Bool(true)));
        assert_eq!(hr.get("high_risk_max_rpm"), Some(&Value::Number(20.0)));
        assert_eq!(
            hr.get("high_risk_rpm_window_sec"),
            Some(&Value::Number(60.0))
        );

        // Single-violation negative checks for every new rule.
        for (field, bad_val) in [
            ("upstream_400_similarity_enabled", vs("true")),
            ("upstream_400_similarity_threshold", Value::Number(59.0)),
            ("upstream_400_similarity_threshold", Value::Number(101.0)),
            ("upstream_400_similarity_threshold", Value::Number(95.5)),
        ] {
            let mut bad = default_risk_policy();
            bad.set(field, bad_val);
            let errs = validate_risk_policy(&Value::Object(bad));
            assert_eq!(errs.len(), 1, "field={field} errs={errs:?}");
        }
        for (field, bad_val) in [
            ("high_risk_rpm_enabled", vs("false")),
            ("high_risk_max_rpm", Value::Number(0.0)),
            ("high_risk_max_rpm", Value::Number(100_001.0)),
            ("high_risk_rpm_window_sec", Value::Number(0.0)),
            ("high_risk_rpm_window_sec", Value::Number(3_601.0)),
            ("high_risk_rpm_patterns", vs("not-an-array")),
            ("high_risk_rpm_patterns", Value::Array(vec![vs("   ")])),
            (
                "high_risk_rpm_patterns",
                Value::Array((0..33).map(|i| vs(&format!("p{i}"))).collect()),
            ),
        ] {
            let mut bad = default_risk_policy();
            bad.set("hard_rules", Obj::new().set(field, bad_val).done());
            let errs = validate_risk_policy(&Value::Object(bad));
            assert_eq!(errs.len(), 1, "hard_rules.{field} errs={errs:?}");
        }
    }

    #[test]
    fn validate_and_patch_accept_custom_pool_id_and_hard_rules() {
        let mut policy = default_risk_policy();
        policy.set("downgrade_pool", vs("pool_jev_safe"));
        policy.set("hard_rules_enabled", Value::Bool(false));
        policy.set("auto_backfill_enabled", Value::Bool(false));
        policy.set(
            "hard_rules",
            Obj::new()
                .bool("distill_enabled", true)
                .bool("nsfw_enabled", true)
                .bool("malicious_enabled", true)
                .bool("rpm_enabled", true)
                .bool("concurrency_enabled", true)
                .bool("duplicate_enabled", true)
                .num("max_rpm", 120.0)
                .num("max_concurrency", 16.0)
                .num("duplicate_window_sec", 60.0)
                .num("duplicate_max_repeats", 5.0)
                .done(),
        );
        let pv = Value::Object(policy);
        assert!(
            validate_risk_policy(&pv).is_empty(),
            "{:?}",
            validate_risk_policy(&pv)
        );

        let patch = Obj::new().set("risk_audit", pv).done();
        let writes = apply_refusal_guard_patch(&patch).expect("valid patch");
        let stored = writes
            .iter()
            .find(|(k, _)| *k == RISK_AUDIT_SETTING)
            .map(|(_, v)| v.clone())
            .expect("risk_audit write");
        assert_eq!(stored.get("hard_rules_enabled"), Some(&Value::Bool(false)));
        assert_eq!(
            stored.get("auto_backfill_enabled"),
            Some(&Value::Bool(false))
        );
        assert_eq!(stored.get("downgrade_pool"), Some(&vs("pool_jev_safe")));
        let loaded = refusal_guard_policy(None, &|k| {
            writes
                .iter()
                .find(|(wk, _)| *wk == k)
                .map(|(_, v)| v.clone())
        });
        assert_eq!(loaded.ban_steps(), vec![10.0, 30.0, 1440.0, 0.0]);
        assert_eq!(
            loaded.risk_audit.get("hard_rules_enabled"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            loaded.risk_audit.get("auto_backfill_enabled"),
            Some(&Value::Bool(false))
        );
        assert!(loaded.risk_audit.get("hard_rules").is_some());

        // Reject invalid hard_rules_enabled, auto_backfill_enabled, and invalid pool id
        let mut bad = default_risk_policy();
        bad.set("hard_rules_enabled", vs("yes"));
        bad.set("auto_backfill_enabled", vs("no"));
        bad.set("downgrade_pool", vs("-bad pool"));
        let errs = validate_risk_policy(&Value::Object(bad));
        assert!(errs.len() >= 3, "{errs:?}");
    }
}
