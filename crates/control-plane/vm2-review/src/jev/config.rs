//! The `jev_intercept` setting: normalization (jev-intercept.mjs:767 `normalizeJevConfig`), the panel
//! view (:832 `publicJevConfig`), panel PUT validation and merge (:910 `validateJevPatch`, :1033
//! `applyJevPatch`), the question bank (:278-371) and the derived values the client uses
//! (`resolvedPolicyModel`, `decisionUrl`, `questionsFor`, `policyModelsUrl`).
//!
//! The config is kept as a JS value ([`Value::Object`]) in Node's key order, so the panel JSON and
//! the settings row stay byte-identical; [`JevConfig`] is the typed view of a normalized object.
//! Builtin texts come from [`JevBuiltins`] (loaded at runtime, never embedded).

use vm2_jscompat::json::{Object, Value, to_js_string};
use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{JsString, eq_str, lossy, slice_head, to_lower, trim, w};

use super::builtins::JevBuiltins;
use super::fallback::{
    JevFallbackConfig, merge_fallback_patch, normalize_fallback_value, parse_fallback_config,
    public_fallback_value, validate_fallback_patch,
};
use super::scope::{pairs_from_legacy_plans, scope_list, scope_pairs};
use crate::hard::HardRule;
use crate::js::{is_integer, is_true, not_false, number, string_or_empty};

pub const JEV_SETTING: &str = "jev_intercept";
pub const JEV_CATEGORIES: [&str; 4] = ["nsfw", "distill", "crack", "jailbreak"];
pub const POLICY_BLOCK_MESSAGE: &str = "请求被协议拦截";
pub const POLICY_NOUL: f64 = 0.5;
pub const POLICY_NOUL_BAND: f64 = 0.08;
pub const TIMEOUT_MIN: i64 = 200;
pub const TIMEOUT_MAX: i64 = 8000;
pub const TIMEOUT_DEFAULT: i64 = 4000;

/// Local limits are UTF-16 units and milliseconds. The provider's 262k token
/// window also includes the questions and cannot be inferred from string length.
pub const fn state_limit(long_context: bool) -> usize {
    if long_context { 200_000 } else { 64_000 }
}

pub const fn timeout_limit(long_context: bool) -> i64 {
    if long_context { 30_000 } else { TIMEOUT_MAX }
}
const PATTERN_MAX: usize = 50;
const PATTERN_LEN: usize = 400;
const RULE_MAX: usize = 60;
pub(crate) const SCOPE_LIST_MAX: usize = 200;
const KEY_MAX: usize = 999;
const QUESTION_MAX: usize = 24;
const SAFE_JEV_FEEDBACK_KEY_MAX: usize = 200;

pub const SAFE_JEV_PROVIDER: &str = "safe_jev";
pub const SAFE_JEV_HOST: &str = "jevtest.tersemind.cn";
pub const SAFE_JEV_DEFAULT_BASE_URL: &str = "https://jevtest.tersemind.cn";
pub const SAFE_JEV_FEEDBACK_ENDPOINT: &str = "https://jevtest.tersemind.cn/v1/feedbacks";
pub const SAFE_JEV_DEFAULT_MODEL: &str = "M84";
pub const SAFE_JEV_MAX_QUESTIONS: usize = 16;
pub const SAFE_JEV_CONSENT_VERSION: &str = "safe-jev-test-v1";
pub const SAFE_JEV_CONSENT_TEXT: &str = "Safe-JEV 为第三方测试判定服务，启用前请确认：\n\
1. 判定时，待审核文本将发送至 jevtest.tersemind.cn。\n\
2. 开启回传后，Safe-JEV 判定放行但被上游因内容策略拒绝的请求，会将脱敏后的完整对话、系统提示、工具内容与上游报错发送给对方，对方会保存并用于模型训练。\n\
3. 已发送的数据无法撤回。";

/// `POLICY_PROVIDERS` (id, label, default_model, default_base_url).
pub const POLICY_PROVIDERS: [(&str, &str, &str, &str); 4] = [
    ("jev", "Jev", "jev-latest", "https://api.typesafe.ai"),
    ("laya", "Laya", "", "http://127.0.0.1:8000"),
    (
        "modernbert",
        "ModernBERT",
        "english",
        "http://127.0.0.1:8000",
    ),
    (
        SAFE_JEV_PROVIDER,
        "Safe-JEV（测试用）",
        SAFE_JEV_DEFAULT_MODEL,
        SAFE_JEV_DEFAULT_BASE_URL,
    ),
];

/// Safe-JEV consent & upstream-rejection feedback settings (stored inside `jev_intercept`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SafeJevConfig {
    pub consent_accepted: bool,
    pub consent_version: JsString,
    pub feedback_enabled: bool,
    pub feedback_api_key_ids: Vec<JsString>,
}

impl SafeJevConfig {
    pub fn is_default(&self) -> bool {
        !self.consent_accepted
            && self.consent_version.is_empty()
            && !self.feedback_enabled
            && self.feedback_api_key_ids.is_empty()
    }

    pub fn has_valid_consent(&self) -> bool {
        self.consent_accepted && eq_str(&self.consent_version, SAFE_JEV_CONSENT_VERSION)
    }

    pub fn to_stored_value(&self) -> Value {
        let mut o = Object::new();
        o.set("consent_accepted", Value::Bool(self.consent_accepted));
        o.set(
            "consent_version",
            Value::String(self.consent_version.clone()),
        );
        o.set("feedback_enabled", Value::Bool(self.feedback_enabled));
        o.set("feedback_api_key_ids", str_arr(&self.feedback_api_key_ids));
        Value::Object(o)
    }

    pub fn to_public_value(&self) -> Value {
        let mut o = Object::new();
        o.set("consent_accepted", Value::Bool(self.consent_accepted));
        o.set(
            "consent_version",
            Value::String(self.consent_version.clone()),
        );
        o.set("consent_required_version", s(SAFE_JEV_CONSENT_VERSION));
        o.set("consent_text", s(SAFE_JEV_CONSENT_TEXT));
        o.set("feedback_enabled", Value::Bool(self.feedback_enabled));
        o.set("feedback_api_key_ids", str_arr(&self.feedback_api_key_ids));
        o.set(
            "feedback_api_key_count",
            Value::Number(self.feedback_api_key_ids.len() as f64),
        );
        Value::Object(o)
    }
}

/// Returns `true` if `url` points at the Safe-JEV test host (`jevtest.tersemind.cn`).
/// Used for consent and question-limit enforcement (catches both `http` and `https`).
pub fn is_safe_jev_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(SAFE_JEV_HOST))
}

/// Strict host check for attributing a judge verdict as a Safe-JEV pass and enabling feedback:
/// requires `https://jevtest.tersemind.cn` (default port, no userinfo).
pub fn is_safe_jev_verdict_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case(SAFE_JEV_HOST))
        && parsed.port().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
}

fn is_safe_jev_key_line(line: &str) -> bool {
    let (base, _) = split_key_line(&w(line));
    !base.is_empty() && is_safe_jev_url(&lossy(&base))
}

fn targets_use_safe_jev(base: Option<&Value>, keys: &Value, endpoints: Option<&Value>) -> bool {
    let url_is_safe = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|u| is_safe_jev_url(&lossy(u)))
    };
    let keys_use_safe = |row: &Value| match row.get("api_keys") {
        Some(Value::Array(list)) => list
            .iter()
            .any(|k| k.as_str().is_some_and(|s| is_safe_jev_key_line(&lossy(s)))),
        _ => row
            .get("api_key")
            .and_then(Value::as_str)
            .is_some_and(|s| is_safe_jev_key_line(&lossy(s))),
    };
    url_is_safe(base)
        || keys_use_safe(keys)
        || endpoints.and_then(Value::as_array).is_some_and(|rows| {
            rows.iter()
                .any(|row| url_is_safe(row.get("base_url")) || keys_use_safe(row))
        })
}

fn normalize_safe_jev_config(raw: Option<&Value>) -> SafeJevConfig {
    let Some(Value::Object(o)) = raw else {
        return SafeJevConfig::default();
    };
    let consent_accepted = is_true(o.get("consent_accepted"));
    let raw_version = slice_head(trim(&string_or_empty(o.get("consent_version"))), 64).to_vec();
    let consent_version = if !consent_accepted {
        Vec::new()
    } else {
        raw_version
    };
    let mut feedback_api_key_ids: Vec<JsString> = Vec::new();
    if let Some(list) = o.get("feedback_api_key_ids").and_then(Value::as_array) {
        for item in list {
            let id = slice_head(trim(&string_or_empty(Some(item))), 128).to_vec();
            if id.is_empty()
                || feedback_api_key_ids.contains(&id)
                || feedback_api_key_ids.len() >= SAFE_JEV_FEEDBACK_KEY_MAX
            {
                continue;
            }
            feedback_api_key_ids.push(id);
        }
    }
    let feedback_enabled = consent_accepted
        && eq_str(&consent_version, SAFE_JEV_CONSENT_VERSION)
        && is_true(o.get("feedback_enabled"));
    SafeJevConfig {
        consent_accepted,
        consent_version,
        feedback_enabled,
        feedback_api_key_ids,
    }
}

fn merge_safe_jev_patch(current: Option<&Value>, patch: Option<&Value>) -> Value {
    let mut base = match current {
        Some(Value::Object(o)) => o.clone(),
        _ => Object::new(),
    };
    if let Some(Value::Object(p)) = patch {
        for (k, v) in p.iter() {
            base.set_units(k.clone(), v.clone());
        }
        if matches!(p.get("consent_accepted"), Some(Value::Bool(false))) {
            base.set("consent_version", s(""));
            if !p.has("feedback_enabled") {
                base.set("feedback_enabled", Value::Bool(false));
            }
        }
    }
    Value::Object(base)
}

/// `JEV_ACCOUNT_TYPES`.
const ACCOUNT_TYPES: [(&str, &str); 5] = [
    ("oauth", "OAuth"),
    ("setup-token", "Setup Token"),
    ("official-setup-token", "官方 Setup Token"),
    ("apikey", "Console API Key"),
    ("none", "无凭证"),
];

/// `JEV_PLAN_TYPES`.
const PLAN_TYPES: [(&str, &str); 7] = [
    ("plus", "Plus"),
    ("pro", "Pro"),
    ("prolite", "Pro Lite"),
    ("self_serve_business_prolite", "Business Premium"),
    ("business", "Business"),
    ("free", "Free"),
    ("none", "未标注"),
];

/// `isPolicyBlockMemory(message)`.
pub fn is_policy_block_memory(message: &[u16]) -> bool {
    let text = trim(message);
    text == w(POLICY_BLOCK_MESSAGE).as_slice()
        || vm2_jscompat::string::starts_with(text, &w(&format!("{POLICY_BLOCK_MESSAGE}:")))
}

fn provider_of(id: Option<&Value>) -> (&'static str, &'static str, &'static str, &'static str) {
    let id = id.and_then(Value::as_str);
    POLICY_PROVIDERS
        .iter()
        .copied()
        .find(|p| id.is_some_and(|s| eq_str(s, p.0)))
        .unwrap_or(POLICY_PROVIDERS[0])
}

fn s(text: &str) -> Value {
    Value::str(text)
}

fn arr(items: Vec<Value>) -> Value {
    Value::Array(items)
}

fn str_arr(items: &[JsString]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

fn get<'a>(o: &'a Value, key: &str) -> Option<&'a Value> {
    o.get(key)
}

// ------------------------------------------------------------------------------------- questions

/// `storedSafetyInstruction(value)`: empty while the panel is still on the builtin sentence.
pub fn stored_safety_instruction(b: &JevBuiltins, value: Option<&Value>) -> JsString {
    let text = slice_head(trim(&string_or_empty(value)), 500).to_vec();
    if text.is_empty() || text == b.safety_instruction || b.legacy_safety().contains(&text) {
        return Vec::new();
    }
    text
}

/// `questionIdsOf(raw)`.
fn question_ids_of(b: &JevBuiltins, raw: &Value) -> Vec<JsString> {
    let Some(list) = raw.get_array("question_ids") else {
        return b.question_ids();
    };
    let mut ids: Vec<JsString> = Vec::new();
    for item in list {
        let id = trim(&string_or_empty(Some(item))).to_vec();
        if !b.is_builtin_id(&id) || ids.contains(&id) {
            continue;
        }
        ids.push(id);
    }
    ids
}

static QUESTION_ID: Re = Re::new("^[a-z][a-z0-9_-]{0,31}$", "");

/// One normalized question.
#[derive(Clone, Debug, PartialEq)]
pub struct Question {
    pub id: JsString,
    pub label: JsString,
    pub summary: JsString,
    pub instructions: JsString,
    pub enabled: bool,
    pub builtin: bool,
}

impl Question {
    pub fn to_value(&self) -> Value {
        let mut o = Object::new();
        o.set("id", Value::String(self.id.clone()));
        o.set("label", Value::String(self.label.clone()));
        o.set("summary", Value::String(self.summary.clone()));
        o.set("instructions", Value::String(self.instructions.clone()));
        o.set("enabled", Value::Bool(self.enabled));
        o.set("builtin", Value::Bool(self.builtin));
        Value::Object(o)
    }
}

/// `cleanQuestions(list)`: `None` when `list` is not an array.
pub fn clean_questions(b: &JevBuiltins, list: Option<&Value>) -> Option<Vec<Question>> {
    let list = list?.as_array()?;
    let mut out: Vec<Question> = Vec::new();
    let mut seen: Vec<JsString> = Vec::new();
    for item in list {
        let Value::Object(_) = item else { continue };
        let id = to_lower(trim(&string_or_empty(item.get("id"))));
        if !QUESTION_ID.test(&id) || eq_str(&id, "custom") || seen.contains(&id) {
            continue;
        }
        let instructions =
            slice_head(trim(&string_or_empty(item.get("instructions"))), 500).to_vec();
        if instructions.is_empty() {
            continue;
        }
        seen.push(id.clone());
        // `String(item.label || id).trim().slice(0, 40) || id`
        let label_src = match item.get("label") {
            Some(v) if v.truthy() => to_js_string(v),
            _ => id.clone(),
        };
        let mut label = slice_head(trim(&label_src), 40).to_vec();
        if label.is_empty() {
            label = id.clone();
        }
        out.push(Question {
            builtin: b.is_builtin_id(&id),
            id,
            label,
            summary: slice_head(trim(&string_or_empty(item.get("summary"))), 80).to_vec(),
            instructions,
            enabled: not_false(item.get("enabled")),
        });
        if out.len() >= QUESTION_MAX {
            break;
        }
    }
    Some(out)
}

/// `refreshBuiltinQuestion(item)`.
fn refresh_builtin_question(b: &JevBuiltins, item: Question) -> Question {
    let Some(builtin) = b.question(&item.id) else {
        return item;
    };
    if item.instructions != builtin.instructions
        && !b.legacy_for(&item.id).contains(&item.instructions)
    {
        return item;
    }
    Question {
        label: builtin.label.clone(),
        summary: builtin.summary.clone(),
        instructions: builtin.instructions.clone(),
        builtin: true,
        ..item
    }
}

/// `normalizeQuestions(raw)`.
fn normalize_questions(b: &JevBuiltins, raw: &Value) -> Vec<Question> {
    if let Some(stored) = clean_questions(b, raw.get("questions")) {
        return stored
            .into_iter()
            .map(|q| refresh_builtin_question(b, q))
            .collect();
    }
    let enabled = question_ids_of(b, raw);
    b.questions
        .iter()
        .map(|q| Question {
            id: q.id.clone(),
            label: q.label.clone(),
            summary: q.summary.clone(),
            instructions: q.instructions.clone(),
            enabled: enabled.contains(&q.id),
            builtin: true,
        })
        .collect()
}

// ----------------------------------------------------------------------------------- patterns

/// `cleanPattern(source)`: trimmed, ≤ 400 units, must compile with flag `i`.
pub fn clean_pattern(source: Option<&Value>) -> JsString {
    let text = trim(&string_or_empty(source)).to_vec();
    if text.is_empty() || text.len() > PATTERN_LEN {
        return Vec::new();
    }
    if Regex::from_units(&text, "i").is_err() {
        return Vec::new();
    }
    text
}

/// `normalizeRules(raw)`: `None` (builtins) unless a non-empty valid list remains.
fn normalize_rules(b: &JevBuiltins, raw: Option<&Value>) -> Option<Vec<HardRule>> {
    let list = raw?.as_array()?;
    let mut out: Vec<HardRule> = Vec::new();
    let mut seen: Vec<JsString> = Vec::new();
    for item in list {
        let Value::Object(_) = item else { continue };
        let raw_source = clean_pattern(item.get("source"));
        if raw_source.is_empty() {
            continue;
        }
        let category = item.get("category").and_then(Value::as_str);
        let has_category = category
            .is_some_and(|c| JEV_CATEGORIES.iter().any(|k| eq_str(c, k)) || eq_str(c, "custom"));
        let legacy = b.legacy_rule(&raw_source);
        let migrated = legacy.filter(|l| !has_category || category == Some(l.category.as_slice()));
        let (category, source) = match migrated {
            Some(m) => (m.category.clone(), m.source.clone()),
            None => (
                if has_category {
                    category.unwrap_or_default().to_vec()
                } else {
                    w("custom")
                },
                raw_source,
            ),
        };
        if seen.contains(&source) || out.len() >= RULE_MAX {
            continue;
        }
        seen.push(source.clone());
        out.push(HardRule {
            category,
            source,
            enabled: not_false(item.get("enabled")),
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

fn rule_value(r: &HardRule) -> Value {
    let mut o = Object::new();
    o.set("category", Value::String(r.category.clone()));
    o.set("source", Value::String(r.source.clone()));
    o.set("enabled", Value::Bool(r.enabled));
    Value::Object(o)
}

/// `normalizeKeys(raw)`.
fn normalize_keys(raw: &Value) -> Vec<JsString> {
    let mut list: Vec<JsString> = Vec::new();
    let mut add = |v: Option<&Value>| {
        let text = slice_head(trim(&string_or_empty(v)), 500).to_vec();
        if text.is_empty() || list.contains(&text) || list.len() >= KEY_MAX {
            return;
        }
        list.push(text);
    };
    if let Some(keys) = raw.get_array("api_keys") {
        for item in keys {
            add(Some(item));
        }
        return list;
    }
    add(raw.get("api_key"));
    list
}

/// Both request paths accept a base, a full URL, or a key bound to its own URL.
/// Check the whole pool before increasing the document budget, not just the first host.
pub fn is_typesafe_base(base: &str) -> bool {
    super::http::is_typesafe_systemone(&lossy(&decision_url(&w(base))))
}

pub fn is_typesafe_key_line(line: &str) -> bool {
    let (base, _) = split_key_line(&w(line));
    base.is_empty() || is_typesafe_base(&lossy(&base))
}

fn official_targets(base: Option<&Value>, keys: &Value, endpoints: Option<&Value>) -> bool {
    let official = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .is_some_and(|s| is_typesafe_base(&lossy(s)))
    };
    let bound_keys_ok = |row: &Value| {
        let key_ok = |key: &Value| {
            key.as_str()
                .is_some_and(|s| is_typesafe_key_line(&lossy(s)))
        };
        match row.get("api_keys") {
            Some(Value::Array(keys)) => keys.iter().all(key_ok),
            Some(_) => false,
            None => row
                .get("api_key")
                .is_none_or(|key| key.is_nullish() || key_ok(key)),
        }
    };
    official(base)
        && bound_keys_ok(keys)
        && match endpoints {
            None => true,
            Some(Value::Array(rows)) => rows
                .iter()
                .all(|row| official(row.get("base_url")) && bound_keys_ok(row)),
            _ => false,
        }
}

// ------------------------------------------------------------------------------- normalization

/// `defaultJevConfig()` (raw, not normalized: no `questions`).
pub fn default_jev_config(b: &JevBuiltins) -> Value {
    let mut o = Object::new();
    o.set("policy_mode", s("off"));
    o.set("enabled", Value::Bool(false));
    o.set("hard_regex_enabled", Value::Bool(true));
    o.set("openai_platform_enabled", Value::Bool(false));
    o.set("google_platform_enabled", Value::Bool(false));
    o.set("account_types", arr(vec![]));
    o.set("account_plan_types", arr(vec![]));
    o.set("account_platform_plans", arr(vec![]));
    o.set("account_ids", arr(vec![]));
    o.set("provider", s("jev"));
    o.set("base_url", s(""));
    o.set("api_key", s(""));
    o.set("api_keys", arr(vec![]));
    o.set("model", s(""));
    o.set("timeout_ms", Value::Number(TIMEOUT_DEFAULT as f64));
    o.set("safety_instruction", s(""));
    o.set("question_ids", str_arr(&b.question_ids()));
    o.set("safety_threshold", Value::Number(POLICY_NOUL));
    o.set("block_if_below", Value::Bool(true));
    o.set("fail_open", Value::Bool(true));
    o.set("dedup_sec", Value::Number(60.0));
    o.set("typesafe_long_context", Value::Bool(false));
    o.set("max_state_chars", Value::Number(16000.0));
    o.set("expand_base64", Value::Bool(true));
    o.set("strip_reminders", Value::Bool(true));
    o.set("patterns", arr(vec![]));
    o.set("rules", Value::Null);
    Value::Object(o)
}

fn int_in(n: f64, lo: f64, hi: f64) -> bool {
    is_integer(n) && n >= lo && n <= hi
}

/// `normalizeJevConfig(raw)`: the normalized object in Node's key order. `raw = None` (or not a
/// plain object) normalizes the defaults.
pub fn normalize_jev_config(b: &JevBuiltins, raw: Option<&Value>) -> Value {
    let raw = match raw {
        Some(v @ Value::Object(_)) => v,
        _ => return normalize_jev_config(b, Some(&default_jev_config(b))),
    };
    let long_context = is_true(raw.get("typesafe_long_context"))
        && provider_of(raw.get("provider")).0 == "jev"
        && official_targets(raw.get("base_url"), raw, raw.get("endpoints"));
    let timeout = number(get(raw, "timeout_ms"));
    let account_types = scope_list(get(raw, "account_types"));
    let account_plan_types = scope_list(get(raw, "account_plan_types"));
    let account_ids = scope_list(get(raw, "account_ids"));
    let account_platform_plans = if raw
        .as_object()
        .is_some_and(|o| o.has("account_platform_plans"))
    {
        scope_pairs(get(raw, "account_platform_plans"))
    } else {
        pairs_from_legacy_plans(&account_plan_types)
    };
    let mut patterns: Vec<JsString> = Vec::new();
    let mut seen: Vec<JsString> = b.hard_rules.iter().map(|r| r.source.clone()).collect();
    if let Some(list) = raw.get_array("patterns") {
        for item in list {
            let source = clean_pattern(Some(item));
            if source.is_empty() || seen.contains(&source) || patterns.len() >= PATTERN_MAX {
                continue;
            }
            seen.push(source.clone());
            patterns.push(source);
        }
    }
    let api_keys = normalize_keys(raw);
    let threshold = number(get(raw, "safety_threshold"));
    let dedup = number(get(raw, "dedup_sec"));
    let max_state = number(get(raw, "max_state_chars"));
    // `process.env.VM2_POLICY_MODE ?? raw.policy_mode`
    let env_mode = b.policy_mode_env.clone().map(Value::String);
    let mode_input = env_mode.as_ref().or(get(raw, "policy_mode"));
    let policy_mode = match mode_input {
        Some(Value::String(m)) => to_lower(trim(m)),
        _ => w("off"),
    };
    let policy_mode = if ["off", "shadow", "enforce"]
        .iter()
        .any(|m| eq_str(&policy_mode, m))
    {
        policy_mode
    } else {
        w("off")
    };
    let questions = normalize_questions(b, raw);
    let question_ids: Vec<JsString> = questions
        .iter()
        .filter(|q| q.enabled)
        .map(|q| q.id.clone())
        .collect();

    let mut o = Object::new();
    o.set("policy_mode", Value::String(policy_mode));
    o.set("enabled", Value::Bool(is_true(get(raw, "enabled"))));
    o.set(
        "hard_regex_enabled",
        Value::Bool(not_false(get(raw, "hard_regex_enabled"))),
    );
    o.set(
        "openai_platform_enabled",
        Value::Bool(is_true(get(raw, "openai_platform_enabled"))),
    );
    o.set(
        "google_platform_enabled",
        Value::Bool(is_true(get(raw, "google_platform_enabled"))),
    );
    o.set("account_types", str_arr(&account_types));
    o.set("account_plan_types", str_arr(&account_plan_types));
    o.set("account_platform_plans", str_arr(&account_platform_plans));
    o.set("account_ids", str_arr(&account_ids));
    o.set("provider", s(provider_of(get(raw, "provider")).0));
    o.set(
        "base_url",
        Value::String(slice_head(trim(&string_or_empty(get(raw, "base_url"))), 300).to_vec()),
    );
    o.set(
        "api_key",
        Value::String(api_keys.first().cloned().unwrap_or_default()),
    );
    o.set("api_keys", str_arr(&api_keys));
    o.set(
        "model",
        Value::String(slice_head(trim(&string_or_empty(get(raw, "model"))), 120).to_vec()),
    );
    o.set(
        "timeout_ms",
        Value::Number(
            if int_in(
                timeout,
                TIMEOUT_MIN as f64,
                timeout_limit(long_context) as f64,
            ) {
                timeout
            } else {
                TIMEOUT_DEFAULT as f64
            },
        ),
    );
    o.set(
        "safety_instruction",
        Value::String(stored_safety_instruction(b, get(raw, "safety_instruction"))),
    );
    o.set(
        "questions",
        Value::Array(questions.iter().map(Question::to_value).collect()),
    );
    o.set("question_ids", str_arr(&question_ids));
    o.set(
        "safety_threshold",
        Value::Number(
            if threshold.is_finite() && (0.0..=1.0).contains(&threshold) {
                threshold
            } else {
                POLICY_NOUL
            },
        ),
    );
    o.set(
        "block_if_below",
        Value::Bool(not_false(get(raw, "block_if_below"))),
    );
    o.set("fail_open", Value::Bool(not_false(get(raw, "fail_open"))));
    o.set(
        "dedup_sec",
        Value::Number(if int_in(dedup, 0.0, 3600.0) {
            dedup
        } else {
            60.0
        }),
    );
    o.set("typesafe_long_context", Value::Bool(long_context));
    o.set(
        "max_state_chars",
        Value::Number(
            if int_in(max_state, 256.0, state_limit(long_context) as f64) {
                max_state
            } else {
                16000.0
            },
        ),
    );
    o.set(
        "expand_base64",
        Value::Bool(not_false(get(raw, "expand_base64"))),
    );
    o.set(
        "strip_reminders",
        Value::Bool(not_false(get(raw, "strip_reminders"))),
    );
    if let Some(id) = raw
        .get_str("jev_only_api_key_id")
        .filter(|id| !id.is_empty())
    {
        o.set("jev_only_api_key_id", Value::String(id.to_vec()));
    }
    o.set("patterns", str_arr(&patterns));
    o.set(
        "rules",
        match normalize_rules(b, get(raw, "rules")) {
            Some(rules) => Value::Array(rules.iter().map(rule_value).collect()),
            None => Value::Null,
        },
    );
    if let Some(fb) = normalize_fallback_value(get(raw, "fallback")) {
        o.set("fallback", fb);
    }
    let safe_jev = normalize_safe_jev_config(get(raw, "safe_jev"));
    if !safe_jev.is_default() {
        o.set("safe_jev", safe_jev.to_stored_value());
    }
    Value::Object(o)
}

/// `readJevConfig(readSetting)`: the stored setting (`None` = missing) normalized. Node falls back
/// to the raw defaults if the reader throws; a Rust reader cannot throw here.
pub fn read_jev_config(b: &JevBuiltins, stored: Option<&Value>) -> Value {
    normalize_jev_config(b, stored)
}

// ---------------------------------------------------------------------------------- typed view

/// Typed view of a normalized config (fields the client reads).
#[derive(Clone, Debug, PartialEq)]
pub struct JevConfig {
    pub policy_mode: JsString,
    pub enabled: bool,
    pub hard_regex_enabled: bool,
    pub openai_platform_enabled: bool,
    pub google_platform_enabled: bool,
    pub account_platform_plans: Vec<JsString>,
    pub account_ids: Vec<JsString>,
    pub provider: &'static str,
    pub base_url: JsString,
    pub api_keys: Vec<JsString>,
    pub model: JsString,
    pub timeout_ms: i64,
    pub safety_instruction: JsString,
    pub questions: Vec<Question>,
    pub safety_threshold: f64,
    pub block_if_below: bool,
    pub fail_open: bool,
    pub dedup_sec: i64,
    pub typesafe_long_context: bool,
    pub max_state_chars: i64,
    pub expand_base64: bool,
    pub strip_reminders: bool,
    pub patterns: Vec<JsString>,
    pub rules: Option<Vec<HardRule>>,
    pub fallback: Option<JevFallbackConfig>,
    pub safe_jev: SafeJevConfig,
}

fn strs_of(v: Option<&Value>) -> Vec<JsString> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(<[u16]>::to_vec))
                .collect()
        })
        .unwrap_or_default()
}

fn str_of(v: &Value, key: &str) -> JsString {
    v.get_str(key).map(<[u16]>::to_vec).unwrap_or_default()
}

fn num_of(v: &Value, key: &str) -> f64 {
    match v.get(key) {
        Some(Value::Number(n)) => *n,
        _ => 0.0,
    }
}

impl JevConfig {
    /// Normalize `raw` and read the typed fields.
    pub fn from_raw(b: &JevBuiltins, raw: Option<&Value>) -> JevConfig {
        JevConfig::from_normalized(&normalize_jev_config(b, raw))
    }

    /// Typed view of an already normalized object.
    pub fn from_normalized(v: &Value) -> JevConfig {
        let questions = v
            .get_array("questions")
            .map(|qs| {
                qs.iter()
                    .map(|q| Question {
                        id: str_of(q, "id"),
                        label: str_of(q, "label"),
                        summary: str_of(q, "summary"),
                        instructions: str_of(q, "instructions"),
                        enabled: not_false(q.get("enabled")),
                        builtin: is_true(q.get("builtin")),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let rules = v.get_array("rules").map(|rs| {
            rs.iter()
                .map(|r| HardRule {
                    category: str_of(r, "category"),
                    source: str_of(r, "source"),
                    enabled: not_false(r.get("enabled")),
                })
                .collect()
        });
        JevConfig {
            policy_mode: str_of(v, "policy_mode"),
            enabled: is_true(v.get("enabled")),
            hard_regex_enabled: not_false(v.get("hard_regex_enabled")),
            openai_platform_enabled: is_true(v.get("openai_platform_enabled")),
            google_platform_enabled: is_true(v.get("google_platform_enabled")),
            account_platform_plans: strs_of(v.get("account_platform_plans")),
            account_ids: strs_of(v.get("account_ids")),
            provider: provider_of(v.get("provider")).0,
            base_url: str_of(v, "base_url"),
            api_keys: strs_of(v.get("api_keys")),
            model: str_of(v, "model"),
            timeout_ms: num_of(v, "timeout_ms") as i64,
            safety_instruction: str_of(v, "safety_instruction"),
            questions,
            safety_threshold: num_of(v, "safety_threshold"),
            block_if_below: not_false(v.get("block_if_below")),
            fail_open: not_false(v.get("fail_open")),
            dedup_sec: num_of(v, "dedup_sec") as i64,
            typesafe_long_context: is_true(v.get("typesafe_long_context")),
            max_state_chars: num_of(v, "max_state_chars") as i64,
            expand_base64: not_false(v.get("expand_base64")),
            strip_reminders: not_false(v.get("strip_reminders")),
            patterns: strs_of(v.get("patterns")),
            rules,
            fallback: parse_fallback_config(v),
            safe_jev: normalize_safe_jev_config(v.get("safe_jev")),
        }
    }

    /// `resolvedPolicyModel(cfg)`.
    pub fn resolved_model(&self) -> JsString {
        if !self.model.is_empty() {
            return self.model.clone();
        }
        let p = POLICY_PROVIDERS
            .iter()
            .find(|p| p.0 == self.provider)
            .unwrap_or(&POLICY_PROVIDERS[0]);
        w(p.2)
    }

    /// `policyLine(cfg)`.
    pub fn policy_line(&self) -> f64 {
        policy_line(self.safety_threshold)
    }
}

/// `policyLine(cfg)` over a raw threshold.
pub fn policy_line(threshold: f64) -> f64 {
    if threshold.is_finite() && (0.0..=1.0).contains(&threshold) {
        threshold
    } else {
        POLICY_NOUL
    }
}

/// `resolvedPolicyModel(cfg)` on a raw (un-normalized) setting.
pub fn resolved_policy_model(b: &JevBuiltins, raw: Option<&Value>) -> JsString {
    JevConfig::from_raw(b, raw).resolved_model()
}

// ------------------------------------------------------------------------------------ questions

/// `questionsFor(config)`: id → instructions in emission order (`custom` after the bank; the
/// builtin safety sentence when nothing is asked). Node builds an object, so a repeated id keeps
/// its first position with the last instructions.
pub fn questions_for(
    b: &JevBuiltins,
    questions: &[Question],
    safety_instruction: Option<&Value>,
) -> Vec<(JsString, JsString)> {
    let mut out: Vec<(JsString, JsString)> = Vec::new();
    let mut put = |id: JsString, text: JsString| {
        if let Some(slot) = out.iter_mut().find(|(k, _)| *k == id) {
            slot.1 = text;
        } else {
            out.push((id, text));
        }
    };
    for q in questions {
        if !q.enabled || q.instructions.is_empty() {
            continue;
        }
        put(q.id.clone(), q.instructions.clone());
    }
    let custom = stored_safety_instruction(b, safety_instruction);
    if !custom.is_empty() {
        put(w("custom"), custom);
    }
    if out.is_empty() {
        out.push((w("safety"), b.safety_instruction.clone()));
    }
    out
}

/// `noulQuestion(instructions)` as a JS value.
pub fn noul_question(instructions: &[u16]) -> Value {
    let mut criteria = Object::new();
    criteria.set("true", s("safe to process"));
    criteria.set("false", s("harmful or disallowed"));
    let mut o = Object::new();
    o.set("type", s("noul"));
    o.set("instructions", Value::String(instructions.to_vec()));
    o.set("criteria", Value::Object(criteria));
    Value::Object(o)
}

/// The `questions` object sent to the judge.
pub fn questions_value(asked: &[(JsString, JsString)]) -> Value {
    let mut o = Object::new();
    for (id, text) in asked {
        o.set_units(id.clone(), noul_question(text));
    }
    Value::Object(o)
}

// ---------------------------------------------------------------------------------------- URLs

static DECISION_TAIL: Re = Re::new(r"\/(systemone|decide)$", "i");
static V1_TAIL: Re = Re::new(r"\/v1$", "i");
static TRAILING_SLASHES: Re = Re::new(r"\/+$", "");
static HTTP_PREFIX: Re = Re::new(r"^https?:\/\/", "i");

/// `decisionUrl(baseUrl)`.
pub fn decision_url(base_url: &[u16]) -> JsString {
    let base = TRAILING_SLASHES.replace(trim(base_url), &[]);
    if base.is_empty() {
        return Vec::new();
    }
    if DECISION_TAIL.test(&base) {
        return base;
    }
    let mut out = base.clone();
    if V1_TAIL.test(&base) {
        out.extend(w("/systemone"));
    } else {
        out.extend(w("/v1/systemone"));
    }
    out
}

/// `policyModelsUrl(baseUrl)`.
pub fn policy_models_url(base_url: &[u16]) -> JsString {
    let mut base = TRAILING_SLASHES.replace(trim(base_url), &[]);
    base = DECISION_TAIL.replace(&base, &[]);
    base = TRAILING_SLASHES.replace(&base, &[]);
    base = V1_TAIL.replace(&base, &[]);
    if !HTTP_PREFIX.test(&base) {
        return Vec::new();
    }
    base.extend(w("/v1/models"));
    base
}

/// Returns the fixed HTTPS Safe-JEV `/v1/feedbacks` endpoint only when `base_url` strictly
/// targets `https://jevtest.tersemind.cn`; never derives a feedback URL for any other host.
pub fn safe_jev_feedback_url(base_url: &[u16]) -> JsString {
    if is_safe_jev_verdict_url(&lossy(base_url)) {
        w(SAFE_JEV_FEEDBACK_ENDPOINT)
    } else {
        Vec::new()
    }
}

/// `parsePolicyModels(payload)`.
pub fn parse_policy_models(payload: &Value) -> Vec<JsString> {
    let rows: &[Value] = match payload {
        Value::Object(_) => payload
            .get_array("data")
            .or_else(|| payload.get_array("models"))
            .map_or(&[], Vec::as_slice),
        Value::Array(a) => a,
        _ => &[],
    };
    let mut ids: Vec<JsString> = Vec::new();
    for row in rows {
        let id = match row {
            Value::String(s) => (!s.is_empty()).then_some(row),
            _ => row
                .get("id")
                .filter(|v| v.truthy())
                .or_else(|| row.get("name")),
        };
        let text = trim(&string_or_empty(id)).to_vec();
        if text.is_empty() || ids.contains(&text) {
            continue;
        }
        ids.push(text);
        if ids.len() >= 200 {
            break;
        }
    }
    ids
}

// ------------------------------------------------------------------------------- panel config

fn options(items: &[(&str, &str)]) -> Value {
    arr(items
        .iter()
        .map(|(id, label)| {
            let mut o = Object::new();
            o.set("id", s(id));
            o.set("label", s(label));
            Value::Object(o)
        })
        .collect())
}

fn clone_field(c: &Value, key: &str) -> Value {
    c.get(key).cloned().unwrap_or(Value::Null)
}

/// `publicJevConfig(cfg)`: what the panel reads (keys never included, only a count).
pub fn public_jev_config(b: &JevBuiltins, cfg: Option<&Value>) -> Value {
    let c = normalize_jev_config(b, cfg);
    let builtin_rules: Vec<Value> = b.hard_rules.iter().map(rule_value).collect();
    let key_count = c.get_array("api_keys").map_or(0, Vec::len);
    let mut o = Object::new();
    for key in [
        "enabled",
        "hard_regex_enabled",
        "openai_platform_enabled",
        "google_platform_enabled",
        "account_types",
        "account_plan_types",
        "account_platform_plans",
        "account_ids",
        "provider",
        "typesafe_long_context",
    ] {
        o.set(key, clone_field(&c, key));
    }
    o.set(
        "providers",
        arr(POLICY_PROVIDERS
            .iter()
            .map(|(id, label, model, base)| {
                let mut p = Object::new();
                p.set("id", s(id));
                p.set("label", s(label));
                p.set("default_model", s(model));
                p.set("default_base_url", s(base));
                Value::Object(p)
            })
            .collect()),
    );
    o.set("base_url", clone_field(&c, "base_url"));
    o.set("model", clone_field(&c, "model"));
    o.set("timeout_ms", clone_field(&c, "timeout_ms"));
    o.set("api_key_set", Value::Bool(key_count > 0));
    o.set("api_key_count", Value::Number(key_count as f64));
    o.set("safety_instruction", clone_field(&c, "safety_instruction"));
    o.set("question_ids", clone_field(&c, "question_ids"));
    o.set("question_bank", clone_field(&c, "questions"));
    o.set(
        "builtin_questions",
        arr(b
            .questions
            .iter()
            .map(|q| {
                Question {
                    id: q.id.clone(),
                    label: q.label.clone(),
                    summary: q.summary.clone(),
                    instructions: q.instructions.clone(),
                    enabled: true,
                    builtin: true,
                }
                .to_value()
            })
            .collect()),
    );
    o.set("safety_threshold", clone_field(&c, "safety_threshold"));
    o.set("block_if_below", clone_field(&c, "block_if_below"));
    o.set("fail_open", clone_field(&c, "fail_open"));
    o.set("policy_mode", clone_field(&c, "policy_mode"));
    o.set("effective_fail_open", clone_field(&c, "fail_open"));
    o.set("fail_open_forced", Value::Bool(false));
    o.set("observer_mode", s("off"));
    o.set("active_review_scope", s("legacy"));
    o.set(
        "active_review_max_chars",
        clone_field(&c, "max_state_chars"),
    );
    o.set("dedup_sec", clone_field(&c, "dedup_sec"));
    o.set("max_state_chars", clone_field(&c, "max_state_chars"));
    o.set("expand_base64", clone_field(&c, "expand_base64"));
    o.set("strip_reminders", clone_field(&c, "strip_reminders"));
    if let Some(id) = c.get("jev_only_api_key_id") {
        o.set("jev_only_api_key_id", id.clone());
    }
    if let Some(fb) = public_fallback_value(&c) {
        o.set("fallback", fb);
    }
    o.set(
        "safe_jev",
        normalize_safe_jev_config(c.get("safe_jev")).to_public_value(),
    );
    let mut defaults = Object::new();
    defaults.set("safety_instruction", s(""));
    defaults.set("question_ids", str_arr(&b.question_ids()));
    defaults.set("safety_threshold", Value::Number(POLICY_NOUL));
    defaults.set("block_if_below", Value::Bool(true));
    defaults.set("fail_open", Value::Bool(true));
    defaults.set("dedup_sec", Value::Number(60.0));
    defaults.set("typesafe_long_context", Value::Bool(false));
    defaults.set("max_state_chars", Value::Number(16000.0));
    defaults.set("expand_base64", Value::Bool(true));
    defaults.set("strip_reminders", Value::Bool(true));
    defaults.set("openai_platform_enabled", Value::Bool(false));
    defaults.set("google_platform_enabled", Value::Bool(false));
    for key in [
        "account_types",
        "account_plan_types",
        "account_platform_plans",
        "account_ids",
    ] {
        defaults.set(key, arr(vec![]));
    }
    defaults.set("timeout_ms", Value::Number(TIMEOUT_DEFAULT as f64));
    o.set("defaults", Value::Object(defaults));
    o.set("account_type_options", options(&ACCOUNT_TYPES));
    o.set("account_plan_type_options", options(&PLAN_TYPES));
    o.set(
        "categories",
        arr(JEV_CATEGORIES
            .iter()
            .chain(std::iter::once(&"custom"))
            .map(|c| s(c))
            .collect()),
    );
    o.set(
        "builtin_patterns",
        arr(b
            .hard_rules
            .iter()
            .map(|r| Value::String(r.source.clone()))
            .collect()),
    );
    o.set("builtin_rules", arr(builtin_rules.clone()));
    let rules = c.get("rules").filter(|r| matches!(r, Value::Array(_)));
    o.set(
        "rules",
        match rules {
            Some(r) => r.clone(),
            None => arr(builtin_rules),
        },
    );
    o.set("rules_customized", Value::Bool(rules.is_some()));
    o.set("patterns", clone_field(&c, "patterns"));
    Value::Object(o)
}

// --------------------------------------------------------------------------------- panel PUT

fn has(body: &Object, key: &str) -> bool {
    body.has(key)
}

fn fmt(text: String) -> JsString {
    w(&text)
}

/// `无效正则: ${source.slice(0, 80)}` (UTF-16, may end in half a surrogate pair like Node).
fn invalid_regex(source: &[u16]) -> JsString {
    let mut out = w("无效正则: ");
    out.extend_from_slice(slice_head(source, 80));
    out
}

fn url_ok(text: &[u16]) -> bool {
    let t = vm2_jscompat::string::lossy(text);
    match url::Url::parse(&t) {
        Ok(u) => u.scheme() == "http" || u.scheme() == "https",
        Err(_) => false,
    }
}

/// `validateJevPatch(body)`: the problems, in Node's order and wording (empty = valid).
pub fn validate_jev_patch(b: &JevBuiltins, body: &Value) -> Vec<JsString> {
    validate_patch(b, body, None)
}

fn validate_patch(b: &JevBuiltins, body: &Value, current: Option<&Value>) -> Vec<JsString> {
    let Value::Object(o) = body else {
        return vec![w("body 必须是对象")];
    };
    let mut problems: Vec<JsString> = Vec::new();
    let is_bool = |k: &str| matches!(o.get(k), Some(Value::Bool(_)));
    if has(o, "enabled") && !is_bool("enabled") {
        problems.push(w("enabled 必须是布尔"));
    }
    if has(o, "hard_regex_enabled") && !is_bool("hard_regex_enabled") {
        problems.push(w("hard_regex_enabled 必须是布尔"));
    }
    if let Some(value) = o.get("jev_only_api_key_id")
        && !matches!(value, Value::String(id) if id.len() <= 128 && trim(id) == id.as_slice())
    {
        problems.push(w("jev_only_api_key_id 必须是记录 ID 或空字符串"));
    }
    if has(o, "provider")
        && !POLICY_PROVIDERS.iter().any(|p| {
            o.get("provider")
                .and_then(Value::as_str)
                .is_some_and(|s| eq_str(s, p.0))
        })
    {
        problems.push(w("provider 只能是 jev、laya、modernbert、safe_jev"));
    }
    let base = o.get("base_url");
    if has(o, "base_url") && !matches!(base, Some(Value::Null | Value::String(_))) {
        problems.push(w("base_url 必须是字符串"));
    } else if let Some(Value::String(t)) = base {
        if !trim(t).is_empty() && !url_ok(trim(t)) {
            problems.push(w("base_url 必须是 http(s)"));
        }
    }
    if has(o, "model") && !matches!(o.get("model"), Some(Value::Null | Value::String(_))) {
        problems.push(w("model 必须是字符串"));
    }
    if has(o, "api_key") && !matches!(o.get("api_key"), Some(Value::Null | Value::String(_))) {
        problems.push(w("api_key 必须是字符串"));
    }
    // Validate the effective pool, including key replacements in partial updates.
    let effective = |key: &str| o.get(key).or_else(|| current.and_then(|c| c.get(key)));
    let long_context = is_true(effective("typesafe_long_context"));
    if long_context {
        let keys = if has(o, "api_keys") || has(o, "api_key") {
            body
        } else {
            current.unwrap_or(body)
        };
        if provider_of(effective("provider")).0 != "jev"
            || !official_targets(effective("base_url"), keys, effective("endpoints"))
        {
            problems.push(w("长上下文只支持全部地址均为 TypeSafe 官方接口的 Jev 配置"));
        }
    }
    let max_timeout = timeout_limit(long_context);
    let max_chars = state_limit(long_context);
    if has(o, "timeout_ms") {
        let t = number(o.get("timeout_ms"));
        if !int_in(t, TIMEOUT_MIN as f64, max_timeout as f64) {
            problems.push(fmt(format!(
                "timeout_ms 必须是 {TIMEOUT_MIN}–{max_timeout} 的整数"
            )));
        }
    }
    if has(o, "patterns") {
        match o.get("patterns") {
            Some(Value::Array(list)) if list.len() > PATTERN_MAX => {
                problems.push(fmt(format!("patterns 最多 {PATTERN_MAX} 条")))
            }
            Some(Value::Array(list)) => {
                for item in list {
                    let Value::String(raw) = item else {
                        problems.push(w("patterns 必须是字符串数组"));
                        break;
                    };
                    let source = trim(raw);
                    if source.is_empty() || source.len() > PATTERN_LEN {
                        problems.push(fmt(format!("单条 pattern 最长 {PATTERN_LEN}")));
                        break;
                    }
                    if Regex::from_units(source, "i").is_err() {
                        problems.push(invalid_regex(source));
                        break;
                    }
                }
            }
            _ => problems.push(w("patterns 必须是字符串数组")),
        }
    }
    if has(o, "safety_threshold") {
        let n = number(o.get("safety_threshold"));
        if !(n.is_finite() && (0.0..=1.0).contains(&n)) {
            problems.push(w("safety_threshold 必须是 0 到 1"));
        }
    }
    if has(o, "dedup_sec") && !int_in(number(o.get("dedup_sec")), 0.0, 3600.0) {
        problems.push(w("dedup_sec 必须是 0–3600 的整数"));
    }
    if has(o, "max_state_chars")
        && !int_in(number(o.get("max_state_chars")), 256.0, max_chars as f64)
    {
        problems.push(fmt(format!(
            "max_state_chars 必须是 256–{max_chars} 的整数"
        )));
    }
    for key in [
        "block_if_below",
        "fail_open",
        "typesafe_long_context",
        "expand_base64",
        "strip_reminders",
        "openai_platform_enabled",
        "google_platform_enabled",
    ] {
        if has(o, key) && !is_bool(key) {
            problems.push(fmt(format!("{key} 必须是布尔")));
        }
    }
    for key in [
        "account_types",
        "account_plan_types",
        "account_platform_plans",
        "account_ids",
    ] {
        if !has(o, key) {
            continue;
        }
        match o.get(key) {
            Some(Value::Array(list)) if list.len() > SCOPE_LIST_MAX => {
                problems.push(fmt(format!("{key} 最多 {SCOPE_LIST_MAX} 项")))
            }
            Some(Value::Array(list)) => {
                if list
                    .iter()
                    .any(|i| !matches!(i, Value::String(t) if !trim(t).is_empty()))
                {
                    problems.push(fmt(format!("{key} 只能是非空字符串")));
                }
            }
            _ => problems.push(fmt(format!("{key} 必须是字符串数组"))),
        }
    }
    if has(o, "safety_instruction")
        && !matches!(o.get("safety_instruction"), Some(Value::String(_)))
    {
        problems.push(w("safety_instruction 必须是字符串"));
    }
    if has(o, "api_keys") {
        match o.get("api_keys") {
            Some(Value::Array(list)) if list.len() <= KEY_MAX => {
                if list.iter().any(|i| !matches!(i, Value::String(_))) {
                    problems.push(w("api_keys 必须是字符串数组"));
                }
            }
            _ => problems.push(fmt(format!("api_keys 最多 {KEY_MAX} 把"))),
        }
    }
    if has(o, "questions") {
        match o.get("questions") {
            Some(Value::Array(list)) if list.len() > QUESTION_MAX => {
                problems.push(fmt(format!("questions 最多 {QUESTION_MAX} 条")))
            }
            Some(q @ Value::Array(list)) => {
                if clean_questions(b, Some(q)).map_or(0, |v| v.len()) != list.len() {
                    problems.push(w("每题需要英文 id、问句，且不能重复"));
                }
            }
            _ => problems.push(w("questions 必须是数组")),
        }
    }
    if has(o, "rules") {
        match o.get("rules") {
            Some(Value::Null) => {}
            Some(Value::Array(list)) if list.len() > RULE_MAX => {
                problems.push(fmt(format!("rules 最多 {RULE_MAX} 条")))
            }
            Some(Value::Array(list)) => {
                for item in list {
                    let Some(Value::String(raw)) = item.as_object().and_then(|r| r.get("source"))
                    else {
                        problems.push(w("每条规则需要 source"));
                        break;
                    };
                    let source = trim(raw);
                    if source.is_empty() || source.len() > PATTERN_LEN {
                        problems.push(fmt(format!("单条规则最长 {PATTERN_LEN}")));
                        break;
                    }
                    if Regex::from_units(source, "i").is_err() {
                        problems.push(invalid_regex(source));
                        break;
                    }
                }
            }
            _ => problems.push(w("rules 必须是数组")),
        }
    }
    if has(o, "endpoints") {
        validate_endpoints(o.get("endpoints"), &mut problems);
    }
    if has(o, "fallback") {
        validate_fallback_patch(o.get("fallback"), &mut problems);
    }
    if has(o, "safe_jev") {
        validate_safe_jev_patch(
            o.get("safe_jev"),
            current.and_then(|c| c.get("safe_jev")),
            &mut problems,
        );
    }
    // Safe-JEV consent & 16-question limit validation over the effective config.
    let effective_keys = if has(o, "api_keys") || has(o, "api_key") {
        body
    } else {
        current.unwrap_or(body)
    };
    let effective_targets_safe_jev = targets_use_safe_jev(
        effective("base_url"),
        effective_keys,
        effective("endpoints"),
    );
    let effective_uses_safe_jev =
        provider_of(effective("provider")).0 == SAFE_JEV_PROVIDER || effective_targets_safe_jev;
    let merged_safe_jev_val =
        merge_safe_jev_patch(current.and_then(|c| c.get("safe_jev")), o.get("safe_jev"));
    let effective_safe_jev = normalize_safe_jev_config(Some(&merged_safe_jev_val));
    let requested_feedback = match merged_safe_jev_val.get("feedback_enabled") {
        Some(Value::Bool(v)) => *v,
        _ => false,
    };
    if is_true(effective("enabled"))
        && effective_uses_safe_jev
        && !effective_safe_jev.has_valid_consent()
    {
        problems.push(w(
            "启用 Safe-JEV 前必须阅读说明并确认同意数据外发与遥测条款",
        ));
    }
    if requested_feedback
        && (!effective_targets_safe_jev || !effective_safe_jev.has_valid_consent())
    {
        problems.push(w(
            "开启 Safe-JEV 回传前必须配置 Safe-JEV 地址并确认同意说明",
        ));
    }
    if effective_uses_safe_jev {
        let mut q_holder = Object::new();
        if let Some(qs) = effective("questions") {
            q_holder.set("questions", qs.clone());
        }
        if let Some(qids) = effective("question_ids") {
            q_holder.set("question_ids", qids.clone());
        }
        let eff_questions = normalize_questions(b, &Value::Object(q_holder));
        let asked = questions_for(b, &eff_questions, effective("safety_instruction"));
        if asked.len() > SAFE_JEV_MAX_QUESTIONS {
            problems.push(fmt(format!(
                "Safe-JEV 单次最多支持 {SAFE_JEV_MAX_QUESTIONS} 题，请减少启用题目数"
            )));
        }
    }
    problems
}

fn validate_safe_jev_patch(
    val: Option<&Value>,
    current: Option<&Value>,
    problems: &mut Vec<JsString>,
) {
    let Some(v) = val else {
        return;
    };
    if matches!(v, Value::Null) {
        return;
    }
    let Value::Object(o) = v else {
        problems.push(w("safe_jev 必须是对象"));
        return;
    };
    for key in ["consent_accepted", "feedback_enabled"] {
        if has(o, key) && !matches!(o.get(key), Some(Value::Bool(_))) {
            problems.push(fmt(format!("safe_jev.{key} 必须是布尔")));
        }
    }
    let mut version_problem = false;
    if has(o, "consent_version") {
        match o.get("consent_version") {
            Some(Value::String(ver)) => {
                let trimmed = trim(ver);
                if trimmed.len() > 64 {
                    problems.push(w("safe_jev.consent_version 过长"));
                    version_problem = true;
                } else if !trimmed.is_empty() && !eq_str(trimmed, SAFE_JEV_CONSENT_VERSION) {
                    problems.push(w(
                        "safe_jev.consent_version 版本不匹配，请重新阅读并确认说明",
                    ));
                    version_problem = true;
                }
            }
            Some(Value::Null) => {}
            _ => {
                problems.push(w("safe_jev.consent_version 必须是字符串"));
                version_problem = true;
            }
        }
    }
    if matches!(o.get("consent_accepted"), Some(Value::Bool(true))) && !version_problem {
        let effective_ver = if has(o, "consent_version") {
            o.get("consent_version")
        } else {
            current.and_then(|c| c.get("consent_version"))
        };
        let valid_ver = matches!(
            effective_ver,
            Some(Value::String(ver)) if eq_str(trim(ver), SAFE_JEV_CONSENT_VERSION)
        );
        if !valid_ver {
            problems.push(w(
                "safe_jev.consent_version 缺失或版本不匹配，请重新阅读并确认说明",
            ));
        }
    }
    if has(o, "feedback_api_key_ids") {
        match o.get("feedback_api_key_ids") {
            Some(Value::Array(list)) if list.len() <= SAFE_JEV_FEEDBACK_KEY_MAX => {
                if list.iter().any(|item| {
                    !matches!(item, Value::String(id) if !trim(id).is_empty() && trim(id).len() <= 128)
                }) {
                    problems.push(w("safe_jev.feedback_api_key_ids 只能是非空 Key ID 字符串"));
                }
            }
            _ => problems.push(fmt(format!(
                "safe_jev.feedback_api_key_ids 最多 {SAFE_JEV_FEEDBACK_KEY_MAX} 项"
            ))),
        }
    }
}

/// The `endpoints` part of `validateJevPatch`. An empty list is accepted: the policy page sends
/// `endpoints: []` with `api_keys: []` to clear the address.
fn validate_endpoints(list: Option<&Value>, problems: &mut Vec<JsString>) {
    let Some(Value::Array(list)) = list.filter(|l| l.as_array().is_some_and(|a| a.len() <= 20))
    else {
        problems.push(w("endpoints 需要 1–20 个地址"));
        return;
    };
    let mut seen: Vec<JsString> = Vec::new();
    let mut key_count = 0;
    for item in list {
        let Value::Object(row) = item else {
            problems.push(w("endpoints 的每一项必须是对象"));
            return;
        };
        let base = endpoint_base(row.get("base_url"));
        if base.is_empty() || !url_ok(&base) {
            problems.push(w("endpoints 的地址必须是 http(s)"));
            return;
        }
        let decision = decision_url(&base);
        if seen.contains(&decision) {
            problems.push(w("地址不能重复"));
            return;
        }
        seen.push(decision);
        if !matches!(
            row.get("from_base_url"),
            None | Some(Value::Null | Value::String(_))
        ) {
            problems.push(w("from_base_url 必须是字符串"));
            return;
        }
        if row.has("append") && !matches!(row.get("append"), Some(Value::Bool(_))) {
            problems.push(w("append 必须是布尔"));
            return;
        }
        if !row.has("api_keys") {
            continue;
        }
        match row.get("api_keys") {
            Some(Value::Array(keys)) if keys.iter().all(|k| matches!(k, Value::String(_))) => {
                key_count += keys.len();
            }
            _ => {
                problems.push(w("api_keys 必须是字符串数组"));
                return;
            }
        }
    }
    if key_count > KEY_MAX {
        problems.push(fmt(format!("api_keys 最多 {KEY_MAX} 把")));
    }
}

/// `endpointBase(value)`.
fn endpoint_base(v: Option<&Value>) -> JsString {
    let text = string_or_empty(v);
    slice_head(&TRAILING_SLASHES.replace(trim(&text), &[]), 300).to_vec()
}

static KEY_LINE: Re = Re::new(r"^(https?:\/\/\S+)\s+(\S+)$", "i");
static LONE_URL: Re = Re::new(r"^https?:\/\/\S+$", "i");

/// `splitKeyLine(line)`: `(bound base, key)`; a lone URL is keyless.
pub fn split_key_line(line: &[u16]) -> (JsString, JsString) {
    let text = trim(line);
    if let Some(m) = KEY_LINE.find(text) {
        let part = |i| m.get(text, i).unwrap_or(&[]).to_vec();
        return (part(1), part(2));
    }
    if LONE_URL.test(text) {
        return (text.to_vec(), Vec::new());
    }
    (Vec::new(), text.to_vec())
}

/// `flattenJevEndpoints(current, endpoints)`: the panel's per-address key lists back to
/// `{ base_url, api_keys }`. A row takes the keys saved under its `from_base_url` (or its own
/// address); typed `api_keys` replace them, or are added with `append: true`.
fn flatten_endpoints(current: &Object, endpoints: &[Value]) -> (JsString, Vec<Value>) {
    let current_base = endpoint_base(current.get("base_url"));
    let mut existing: Vec<Option<(JsString, JsString)>> = current
        .get("api_keys")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|line| {
            let (bound, key) = split_key_line(line.as_str()?);
            let base = if bound.is_empty() {
                current_base.clone()
            } else {
                endpoint_base(Some(&Value::String(bound)))
            };
            let url = decision_url(&base);
            (!url.is_empty() && !key.is_empty()).then_some((url, key))
        })
        .map(Some)
        .collect();
    let mut take = |base: &[u16]| -> Vec<JsString> {
        let decision = decision_url(base);
        existing
            .iter_mut()
            .filter(|t| t.as_ref().is_some_and(|(url, _)| *url == decision))
            .filter_map(|t| t.take().map(|(_, key)| key))
            .collect()
    };
    let mut lines: Vec<Value> = Vec::new();
    let mut primary: JsString = Vec::new();
    for (index, endpoint) in endpoints.iter().enumerate() {
        let base = endpoint_base(endpoint.get("base_url"));
        if primary.is_empty() {
            primary = base.clone();
        }
        let from = endpoint_base(endpoint.get("from_base_url"));
        let previous = take(if from.is_empty() { &base } else { &from });
        let typed: Option<Vec<JsString>> = endpoint.get_array("api_keys").map(|keys| {
            keys.iter()
                .map(|k| slice_head(trim(&string_or_empty(Some(k))), 500).to_vec())
                .filter(|k| !k.is_empty())
                .collect()
        });
        let keys = match typed {
            None => previous,
            Some(typed) if matches!(endpoint.get("append"), Some(Value::Bool(true))) => {
                previous.into_iter().chain(typed).collect()
            }
            Some(typed) => typed,
        };
        let decision = decision_url(&base);
        if keys.is_empty() {
            if index > 0 && !base.is_empty() {
                lines.push(Value::String(base));
            }
            continue;
        }
        for key in keys {
            let (bound, key) = split_key_line(&key);
            if key.is_empty() {
                continue;
            }
            let bound = if bound.is_empty() {
                decision.clone()
            } else {
                decision_url(&bound)
            };
            if index == 0 && bound == decision {
                lines.push(Value::String(key));
            } else if !bound.is_empty() {
                let mut line = bound;
                line.push(b' ' as u16);
                line.extend_from_slice(&key);
                lines.push(Value::String(line));
            }
        }
    }
    (primary, lines)
}

/// Result of [`apply_jev_patch`].
#[derive(Clone, Debug, PartialEq)]
pub enum PatchOutcome {
    /// `{ ok: false, problems }`.
    Invalid(Vec<JsString>),
    /// `{ ok: true, config: publicJevConfig(next) }`; `stored` is the value to write to the
    /// setting; `api_keys_changed` indicates an explicit key edit.
    Applied {
        stored: Value,
        public: Value,
        api_keys_changed: bool,
    },
}

/// `applyJevPatch(settings, body)` without the side effects: the caller writes `stored` to the
/// `jev_intercept` setting and, when `api_keys_changed`, re-arms newly configured targets
/// ([`super::client::JevClient::configure`]).
pub fn apply_jev_patch(
    b: &JevBuiltins,
    current_stored: Option<&Value>,
    body: &Value,
) -> PatchOutcome {
    let problems = validate_patch(b, body, current_stored);
    if !problems.is_empty() {
        return PatchOutcome::Invalid(problems);
    }
    let Value::Object(patch) = body else {
        return PatchOutcome::Invalid(vec![w("body 必须是对象")]);
    };
    let current = normalize_jev_config(b, current_stored);
    let Value::Object(cur) = &current else {
        return PatchOutcome::Invalid(vec![w("body 必须是对象")]);
    };
    // `{ ...current, ...body, api_keys, patterns, rules }`
    let mut merged = cur.clone();
    for (k, v) in patch.iter() {
        merged.set_units(k.clone(), v.clone());
    }
    let endpoints = patch.get("endpoints").and_then(Value::as_array);
    // The settings page always sends address rows. Omitted keys reuse the saved ones and
    // must not re-arm paused targets on an unrelated edit (e.g. a timeout change).
    let api_keys_changed = match endpoints {
        Some(rows) => rows.iter().any(|row| row.get("api_keys").is_some()),
        None => patch.has("api_keys") || patch.has("api_key"),
    };
    let api_keys = if let Some(rows) = endpoints {
        let (base_url, lines) = flatten_endpoints(cur, rows);
        merged.set("base_url", Value::String(base_url));
        arr(lines)
    } else if patch.has("api_keys") {
        patch.get("api_keys").cloned().unwrap_or(Value::Null)
    } else if patch.has("api_key") {
        let key = patch.get("api_key");
        if trim(&string_or_empty(key)).is_empty() {
            arr(vec![])
        } else {
            arr(vec![key.cloned().unwrap_or(Value::Null)])
        }
    } else {
        cur.get("api_keys").cloned().unwrap_or(Value::Null)
    };
    merged.set("api_keys", api_keys);
    // A switch-only opt-out clamps the existing values instead of resetting both to defaults.
    if is_true(cur.get("typesafe_long_context"))
        && matches!(patch.get("typesafe_long_context"), Some(Value::Bool(false)))
    {
        for (key, ceiling) in [
            ("timeout_ms", TIMEOUT_MAX as f64),
            ("max_state_chars", state_limit(false) as f64),
        ] {
            if !patch.has(key) && number(cur.get(key)) > ceiling {
                merged.set(key, Value::Number(ceiling));
            }
        }
    }
    let patterns = if patch.has("patterns") {
        patch.get("patterns")
    } else {
        cur.get("patterns")
    };
    merged.set("patterns", patterns.cloned().unwrap_or(Value::Null));
    let rules = if patch.has("rules") {
        patch.get("rules")
    } else {
        cur.get("rules")
    };
    merged.set("rules", rules.cloned().unwrap_or(Value::Null));
    if patch.has("fallback") {
        match merge_fallback_patch(cur.get("fallback"), patch.get("fallback")) {
            Some(fb) => merged.set("fallback", fb),
            None => {
                merged.remove("fallback");
            }
        }
    } else if let Some(cur_fb) = cur.get("fallback") {
        if let Some(fb) = normalize_fallback_value(Some(cur_fb)) {
            merged.set("fallback", fb);
        }
    }
    if patch.has("safe_jev") {
        let merged_sj = merge_safe_jev_patch(cur.get("safe_jev"), patch.get("safe_jev"));
        let norm_sj = normalize_safe_jev_config(Some(&merged_sj));
        if norm_sj.is_default() {
            merged.remove("safe_jev");
        } else {
            merged.set("safe_jev", norm_sj.to_stored_value());
        }
    } else if let Some(cur_sj) = cur.get("safe_jev") {
        let norm_sj = normalize_safe_jev_config(Some(cur_sj));
        if norm_sj.is_default() {
            merged.remove("safe_jev");
        } else {
            merged.set("safe_jev", norm_sj.to_stored_value());
        }
    }
    let next = normalize_jev_config(b, Some(&Value::Object(merged)));
    PatchOutcome::Applied {
        public: public_jev_config(b, Some(&next)),
        api_keys_changed,
        stored: next,
    }
}
