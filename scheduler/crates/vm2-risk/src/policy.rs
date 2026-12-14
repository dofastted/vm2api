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
pub const DEFAULT_BAN_STEPS: [i64; 3] = [10, 30, 60];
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
        .done()
    else {
        unreachable!("object literal")
    };
    o
}

/// `timedBanSteps(steps)` over JS values: a non-array / empty list is the default ladder, a
/// non-positive or non-integer step becomes the longest earlier step (or 60).
pub fn timed_ban_steps(steps: Option<&Value>) -> Vec<i64> {
    let list: Vec<f64> = match steps {
        Some(Value::Array(a)) if !a.is_empty() => a.iter().map(to_number).collect(),
        _ => DEFAULT_BAN_STEPS.iter().map(|&n| n as f64).collect(),
    };
    let mut longest = 0i64;
    list.iter()
        .map(|&n| {
            if n.is_finite() && n.fract() == 0.0 && n > 0.0 {
                longest = longest.max(n as i64);
                n as i64
            } else if longest > 0 {
                longest
            } else {
                MAX_TIMED_BAN_MINUTES
            }
        })
        .collect()
}

/// `banMinutesFor(steps, violations)` (1-based; always > 0).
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
static POOL_ID_RE: Re = Re::new(r"^pool_[a-f0-9]{8}$", "");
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
        problems.push(
            "封禁阶梯必须为非递减的整数分钟，最多十级；不设永久封禁（旧的末项 0 按前一级时长处理）"
                .into(),
        );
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
        writes.push((RISK_AUDIT_SETTING, Value::Object(out)));
    }
    Ok(writes)
}
