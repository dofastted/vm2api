use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::w;

use crate::error::TranslationError;

pub const PLUGIN_ID: &str = "claude-translation";

static MODEL_NAME: Re = Re::new("^deepseek-[a-z0-9._-]{1,80}$", "i");
static API_KEY_SHAPE: Re = Re::new("^[!-~]{8,512}$", "");
static API_BASE_SHAPE: Re = Re::new(
    r"^https?://[A-Za-z0-9._~!$&'()*+,;=%:-]{1,253}(?::\d{1,5})?$",
    "",
);
static CUSTOM_MODEL_NAME: Re = Re::new("^[!-~]{1,200}$", "");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Mode {
    #[default]
    #[serde(rename = "zh-en")]
    ZhEn,
    #[serde(rename = "en-zh")]
    EnZh,
    #[serde(rename = "zh-zh")]
    ZhZh,
    #[serde(rename = "s2t")]
    S2t,
    #[serde(rename = "t2s")]
    T2s,
}

impl Mode {
    pub const ALL: [Mode; 5] = [Mode::ZhEn, Mode::EnZh, Mode::ZhZh, Mode::S2t, Mode::T2s];

    pub const fn as_str(self) -> &'static str {
        match self {
            Mode::ZhEn => "zh-en",
            Mode::EnZh => "en-zh",
            Mode::ZhZh => "zh-zh",
            Mode::S2t => "s2t",
            Mode::T2s => "t2s",
        }
    }

    pub const fn is_local(self) -> bool {
        matches!(self, Mode::S2t | Mode::T2s)
    }

    pub const fn reverse(self) -> Self {
        match self {
            Mode::ZhEn => Mode::EnZh,
            Mode::EnZh => Mode::ZhEn,
            Mode::ZhZh => Mode::ZhZh,
            Mode::S2t => Mode::T2s,
            Mode::T2s => Mode::S2t,
        }
    }
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Mode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Mode::ALL
            .into_iter()
            .find(|mode| mode.as_str() == s)
            .ok_or(())
    }
}

/// The Chinese vocabulary a translation into Chinese aims at.
///
/// Mainland China and Singapore/Malaysia name everyday things differently (德士/出租车,
/// 冷气/空调), and a model asked for plain "Chinese" mixes the two. `Default` leaves the provider
/// prompt untouched, so a deployment that never sets a style sends byte-identical requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChineseStyle {
    /// No instruction: the model picks its own vocabulary.
    #[default]
    Default,
    /// Standard mainland Chinese.
    Mainland,
    /// Singapore and Malaysia Chinese.
    SgMy,
}

impl ChineseStyle {
    pub const ALL: [ChineseStyle; 3] = [
        ChineseStyle::Default,
        ChineseStyle::Mainland,
        ChineseStyle::SgMy,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ChineseStyle::Default => "default",
            ChineseStyle::Mainland => "mainland",
            ChineseStyle::SgMy => "sg_my",
        }
    }
}

impl std::str::FromStr for ChineseStyle {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ChineseStyle::ALL
            .into_iter()
            .find(|style| style.as_str() == s)
            .ok_or(())
    }
}

impl std::fmt::Display for ChineseStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    #[default]
    Forward,
    Reject,
}

impl std::str::FromStr for OnFailure {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "forward" => Ok(OnFailure::Forward),
            "reject" => Ok(OnFailure::Reject),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Openai,
    Anthropic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    #[default]
    Global,
    ApiKey,
    Account,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleAction {
    #[serde(rename = "off")]
    Off,
    #[serde(untagged)]
    Translate(Mode),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleFallback {
    #[default]
    Global,
    Off,
}

pub type Rules = BTreeMap<String, RuleAction>;

const MAX_RULES: usize = 10_000;

fn parse_rules(value: &Value) -> Option<Rules> {
    let rules = Rules::deserialize(value).ok()?;
    let id_ok =
        |id: &String| (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic());
    (rules.len() <= MAX_RULES && rules.keys().all(id_ok)).then_some(rules)
}

impl Protocol {
    pub const ALL: [Protocol; 2] = [Protocol::Openai, Protocol::Anthropic];

    pub const fn as_str(self) -> &'static str {
        match self {
            Protocol::Openai => "openai",
            Protocol::Anthropic => "anthropic",
        }
    }
}

impl std::str::FromStr for Protocol {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Protocol::ALL
            .into_iter()
            .find(|protocol| protocol.as_str() == s)
            .ok_or(())
    }
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Below the gateway's 55s silent-window so a translation attempt cannot stall a slot past request lifetime.
pub const MAX_ATTEMPT_MS: u64 = 50_000;

/// Longest accepted `custom_prompt`, in Unicode scalar values: enough for a few sentences of
/// operator guidance without inflating every provider request.
pub const MAX_CUSTOM_PROMPT: usize = 2_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TranslationConfig {
    pub enabled: bool,
    pub mode: Mode,
    /// Wording the provider should aim at when a request ends in Chinese: a translation
    /// (`en-zh`), a rewrite (`zh-zh`), or a reply. A no-op for `zh-en` and for `zh-zh` without
    /// a selected style, which is left untranslated.
    #[serde(default)]
    pub zh_style: ChineseStyle,
    /// Operator guidance appended to every provider request: the current turn, replies and
    /// panel previews. The built-in rules stay in force. Empty sends the built-in prompt
    /// byte for byte and never touches local script conversion.
    #[serde(default)]
    pub custom_prompt: String,
    pub model: String,
    pub api_base: String,
    pub protocol: Protocol,
    #[serde(default)]
    pub rule_scope: RuleScope,
    #[serde(default)]
    pub rule_fallback: RuleFallback,
    #[serde(default)]
    pub api_key_rules: Rules,
    #[serde(default)]
    pub account_rules: Rules,
    pub timeout_ms: u64,
    pub adaptive_prompt: bool,
    pub split_prompt: bool,
    pub prompt_window_ms: u64,
    pub reply_reserve_ms: u64,
    pub max_retries: u32,
    pub on_failure: OnFailure,
    pub translate_replies: bool,
    #[serde(default)]
    pub final_only: bool,
    pub english_fallback: bool,
    pub input_price: f64,
    pub output_price: f64,
}

impl Default for TranslationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: Mode::ZhEn,
            zh_style: ChineseStyle::Default,
            custom_prompt: String::new(),
            model: "deepseek-flash".to_owned(),
            api_base: String::new(),
            protocol: Protocol::Openai,
            rule_scope: RuleScope::Global,
            rule_fallback: RuleFallback::Global,
            api_key_rules: Rules::new(),
            account_rules: Rules::new(),
            timeout_ms: 8_000,
            adaptive_prompt: false,
            split_prompt: false,
            prompt_window_ms: 0,
            reply_reserve_ms: 15_000,
            max_retries: 1,
            on_failure: OnFailure::Forward,
            translate_replies: false,
            final_only: false,
            english_fallback: false,
            input_price: 0.0,
            output_price: 0.0,
        }
    }
}

impl TranslationConfig {
    pub fn mode_for(&self, api_key_id: Option<&str>, account_id: Option<&str>) -> Option<Mode> {
        let (rules, id) = match self.rule_scope {
            RuleScope::Global => return Some(self.mode),
            RuleScope::ApiKey => (&self.api_key_rules, api_key_id),
            RuleScope::Account => (&self.account_rules, account_id),
        };
        match (id.and_then(|id| rules.get(id)), self.rule_fallback) {
            (Some(RuleAction::Translate(mode)), _) => Some(*mode),
            (Some(RuleAction::Off), _) | (None, RuleFallback::Off) => None,
            (None, RuleFallback::Global) => Some(self.mode),
        }
    }

    pub fn needs_provider(&self) -> bool {
        let needs_cloud = |mode: Mode| match mode {
            // Without a regional style there is no target to rewrite to, so the request is
            // left as typed: no provider call, no key.
            Mode::ZhZh => self.zh_style != ChineseStyle::Default,
            Mode::S2t | Mode::T2s => self.translate_replies && self.english_fallback,
            Mode::ZhEn | Mode::EnZh => true,
        };
        let rules = match self.rule_scope {
            RuleScope::Global => return needs_cloud(self.mode),
            RuleScope::ApiKey => &self.api_key_rules,
            RuleScope::Account => &self.account_rules,
        };
        (self.rule_fallback == RuleFallback::Global && needs_cloud(self.mode))
            || rules
                .values()
                .any(|rule| matches!(rule, RuleAction::Translate(mode) if needs_cloud(*mode)))
    }

    /// Lenient loader: unknown `mode`, malformed `api_base`, or invalid rules disable the plugin (fail closed).
    pub fn from_stored(raw: Option<&Value>) -> Self {
        let mut cfg = Self::default();
        let Some(obj) = raw.and_then(Value::as_object) else {
            return cfg;
        };
        cfg.enabled = flag(obj, "enabled") == Some(true);
        match text(obj, "mode").and_then(|s| s.parse::<Mode>().ok()) {
            Some(mode) => cfg.mode = mode,
            None => cfg.enabled = false,
        }
        // A style only ever changes wording, so an unreadable value falls back instead of
        // disabling the plugin.
        if let Some(zh_style) = text(obj, "zh_style").and_then(|s| s.parse::<ChineseStyle>().ok()) {
            cfg.zh_style = zh_style;
        }
        // Guidance only ever refines the wording, so an unreadable value falls back to the
        // built-in prompt instead of disabling the plugin.
        if let Some(custom_prompt) = text(obj, "custom_prompt").and_then(normalize_custom_prompt) {
            cfg.custom_prompt = custom_prompt;
        }
        if let Some(on_failure) = text(obj, "on_failure").and_then(|s| s.parse::<OnFailure>().ok())
        {
            cfg.on_failure = on_failure;
        }
        if let Some(api_base) = text(obj, "api_base").map(|b| b.trim().trim_end_matches('/')) {
            if api_base.is_empty() {
                cfg.api_base = String::new();
            } else if API_BASE_SHAPE.is_match(&w(api_base)) {
                cfg.api_base = api_base.to_owned();
            } else {
                cfg.enabled = false;
            }
        }
        if let Some(model) = text(obj, "model") {
            let shape = if cfg.api_base.is_empty() {
                MODEL_NAME.is_match(&w(model))
            } else {
                CUSTOM_MODEL_NAME.is_match(&w(model))
            };
            if shape {
                cfg.model = model.to_owned();
            }
        }
        if let Some(protocol) = text(obj, "protocol").and_then(|s| s.parse::<Protocol>().ok()) {
            cfg.protocol = protocol;
        }
        if patch_rules(&mut cfg, obj).is_err() {
            cfg.enabled = false;
        }
        cfg.timeout_ms = integer(obj, "timeout_ms", 500, MAX_ATTEMPT_MS).unwrap_or(cfg.timeout_ms);
        cfg.prompt_window_ms =
            integer(obj, "prompt_window_ms", 0, 600_000).unwrap_or(cfg.prompt_window_ms);
        cfg.reply_reserve_ms =
            integer(obj, "reply_reserve_ms", 1_000, 120_000).unwrap_or(cfg.reply_reserve_ms);
        cfg.max_retries =
            integer(obj, "max_retries", 0, 2).unwrap_or(u64::from(cfg.max_retries)) as u32;
        cfg.input_price = price(obj, "input_price").unwrap_or(cfg.input_price);
        cfg.output_price = price(obj, "output_price").unwrap_or(cfg.output_price);
        for (key, field) in BOOL_FIELDS {
            *field(&mut cfg) = flag(obj, key) == Some(true);
        }
        cfg
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredConfig {
    #[serde(flatten)]
    pub public: TranslationConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Patched {
    pub stored: StoredConfig,
    pub api_key: Option<String>,
}

fn bad_config() -> TranslationError {
    TranslationError::new("translation_bad_config")
}

fn flag(obj: &serde_json::Map<String, Value>, key: &str) -> Option<bool> {
    obj.get(key).and_then(Value::as_bool)
}

fn text<'a>(obj: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

/// The stored form of `custom_prompt`: line endings normalized, outer whitespace trimmed, and
/// free of characters that would break the provider prompt's marker and layout rules.
/// `None` rejects the value: the lenient load falls back to an empty prompt, a patch fails.
fn normalize_custom_prompt(value: &str) -> Option<String> {
    let normalized = value.replace("\r\n", "\n").replace('\r', "\n");
    let trimmed = normalized.trim();
    if trimmed.chars().count() > MAX_CUSTOM_PROMPT {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| (c.is_control() && c != '\n' && c != '\t') || matches!(c, '⟦' | '⟧'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn integer(obj: &serde_json::Map<String, Value>, key: &str, min: u64, max: u64) -> Option<u64> {
    let n = obj.get(key)?.as_f64()?;
    (n.fract() == 0.0 && n >= min as f64 && n <= max as f64).then_some(n as u64)
}

fn price(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key)?
        .as_f64()
        .filter(|p| p.is_finite() && *p >= 0.0 && *p <= 1_000_000.0)
}

type BoolField = (&'static str, fn(&mut TranslationConfig) -> &mut bool);

const BOOL_FIELDS: [BoolField; 5] = [
    ("adaptive_prompt", |c| &mut c.adaptive_prompt),
    ("split_prompt", |c| &mut c.split_prompt),
    ("translate_replies", |c| &mut c.translate_replies),
    ("final_only", |c| &mut c.final_only),
    ("english_fallback", |c| &mut c.english_fallback),
];

fn patch_rules(
    cfg: &mut TranslationConfig,
    obj: &serde_json::Map<String, Value>,
) -> Result<(), TranslationError> {
    if let Some(v) = obj.get("rule_scope") {
        cfg.rule_scope = RuleScope::deserialize(v).map_err(|_| bad_config())?;
    }
    if let Some(v) = obj.get("rule_fallback") {
        cfg.rule_fallback = RuleFallback::deserialize(v).map_err(|_| bad_config())?;
    }
    if let Some(v) = obj.get("api_key_rules") {
        cfg.api_key_rules = parse_rules(v).ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("account_rules") {
        cfg.account_rules = parse_rules(v).ok_or_else(bad_config)?;
    }
    Ok(())
}

pub fn apply_patch(previous: &StoredConfig, patch: &Value) -> Result<Patched, TranslationError> {
    let empty = serde_json::Map::new();
    let obj = patch.as_object().unwrap_or(&empty);
    let mut next = previous.clone();
    let cfg = &mut next.public;
    if let Some(v) = obj.get("enabled") {
        cfg.enabled = v.as_bool().ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("mode") {
        cfg.mode = v
            .as_str()
            .and_then(|s| s.parse::<Mode>().ok())
            .ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("zh_style") {
        cfg.zh_style = v
            .as_str()
            .and_then(|s| s.parse::<ChineseStyle>().ok())
            .ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("custom_prompt") {
        cfg.custom_prompt = v
            .as_str()
            .and_then(normalize_custom_prompt)
            .ok_or_else(bad_config)?;
    }
    for (key, field) in BOOL_FIELDS {
        if let Some(v) = obj.get(key) {
            *field(cfg) = v.as_bool().ok_or_else(bad_config)?;
        }
    }
    if let Some(v) = obj.get("on_failure") {
        cfg.on_failure = v
            .as_str()
            .and_then(|s| s.parse::<OnFailure>().ok())
            .ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("api_base") {
        cfg.api_base = v
            .as_str()
            .map(|b| b.trim().trim_end_matches('/'))
            .filter(|b| b.is_empty() || API_BASE_SHAPE.is_match(&w(b)))
            .map(str::to_owned)
            .ok_or_else(bad_config)?;
    }
    if let Some(v) = obj.get("protocol") {
        cfg.protocol = v
            .as_str()
            .and_then(|s| s.parse::<Protocol>().ok())
            .ok_or_else(bad_config)?;
    }
    patch_rules(cfg, obj)?;
    if let Some(v) = obj.get("model") {
        let model_ok = |m: &str| {
            if cfg.api_base.is_empty() {
                MODEL_NAME.is_match(&w(m))
            } else {
                CUSTOM_MODEL_NAME.is_match(&w(m))
            }
        };
        cfg.model = v
            .as_str()
            .map(str::trim)
            .filter(|m| model_ok(m))
            .map(str::to_owned)
            .ok_or_else(bad_config)?;
    }
    let mut assign_u64 = |key: &str,
                          min: u64,
                          max: u64,
                          field: fn(&mut TranslationConfig) -> &mut u64|
     -> Result<(), TranslationError> {
        if let Some(v) = obj.get(key) {
            let n = v
                .as_f64()
                .filter(|n| n.fract() == 0.0 && *n >= min as f64 && *n <= max as f64)
                .ok_or_else(bad_config)?;
            *field(cfg) = n as u64;
        }
        Ok(())
    };
    assign_u64("timeout_ms", 500, MAX_ATTEMPT_MS, |c| &mut c.timeout_ms)?;
    assign_u64("prompt_window_ms", 0, 600_000, |c| &mut c.prompt_window_ms)?;
    assign_u64("reply_reserve_ms", 1_000, 120_000, |c| {
        &mut c.reply_reserve_ms
    })?;
    if let Some(v) = obj.get("max_retries") {
        cfg.max_retries = v
            .as_f64()
            .filter(|n| n.fract() == 0.0 && *n >= 0.0 && *n <= 2.0)
            .map(|n| n as u32)
            .ok_or_else(bad_config)?;
    }
    let mut assign_price = |key: &str,
                            field: fn(&mut TranslationConfig) -> &mut f64|
     -> Result<(), TranslationError> {
        if let Some(v) = obj.get(key) {
            *field(cfg) = v
                .as_f64()
                .filter(|p| p.is_finite() && *p >= 0.0 && *p <= 1_000_000.0)
                .ok_or_else(bad_config)?;
        }
        Ok(())
    };
    assign_price("input_price", |c| &mut c.input_price)?;
    assign_price("output_price", |c| &mut c.output_price)?;
    if obj.get("clear_key").and_then(Value::as_bool) == Some(true) {
        next.secret = None;
    }
    let mut api_key = None;
    if let Some(v) = obj.get("api_key").filter(|v| !v.is_null()) {
        api_key = Some(
            v.as_str()
                .filter(|k| API_KEY_SHAPE.is_match(&w(k)))
                .map(str::to_owned)
                .ok_or_else(|| TranslationError::new("translation_bad_key"))?,
        );
    }
    Ok(Patched {
        stored: next,
        api_key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn one_rule_scope_at_a_time_picks_the_direction() {
        let rules = json!({
            "mode": "zh-en",
            "api_key_rules": {"key-a": "en-zh", "key-b": "off"},
            "account_rules": {"tw": "s2t", "us": "zh-en"},
        });
        let mut cfg = apply_patch(&StoredConfig::default(), &rules)
            .unwrap()
            .stored
            .public;
        assert_eq!(cfg.mode_for(Some("key-b"), Some("tw")), Some(Mode::ZhEn));
        cfg.rule_scope = RuleScope::ApiKey;
        assert_eq!(cfg.mode_for(Some("key-a"), Some("tw")), Some(Mode::EnZh));
        assert_eq!(cfg.mode_for(Some("key-b"), Some("tw")), None);
        assert_eq!(cfg.mode_for(None, Some("tw")), Some(Mode::ZhEn));
        cfg.rule_scope = RuleScope::Account;
        assert_eq!(cfg.mode_for(Some("key-b"), Some("tw")), Some(Mode::S2t));
        assert_eq!(cfg.mode_for(Some("key-b"), Some("us")), Some(Mode::ZhEn));
        cfg.rule_fallback = RuleFallback::Off;
        assert_eq!(cfg.mode_for(Some("key-a"), Some("other")), None);
        assert!(cfg.needs_provider());
        cfg.account_rules.remove("us");
        assert!(!cfg.needs_provider());
        let stored = serde_json::to_value(&cfg).unwrap();
        assert_eq!(stored["account_rules"], json!({"tw": "s2t"}));
        assert_eq!(TranslationConfig::from_stored(Some(&stored)), cfg);
    }

    #[test]
    fn bad_rules_are_refused_and_disable_a_stored_config() {
        for bad in [
            json!({"rule_scope": "both"}),
            json!({"rule_fallback": 1}),
            json!({"api_key_rules": ["key-a"]}),
            json!({"account_rules": {"tw": "typo"}}),
            json!({"account_rules": {"": "s2t"}}),
        ] {
            assert_eq!(
                apply_patch(&StoredConfig::default(), &bad).unwrap_err(),
                bad_config()
            );
            let mut stored = bad.clone();
            stored["enabled"] = json!(true);
            stored["mode"] = json!("zh-en");
            assert!(!TranslationConfig::from_stored(Some(&stored)).enabled);
        }
        let legacy = TranslationConfig::from_stored(Some(&json!({
            "enabled": true, "mode": "zh-en"
        })));
        assert!(legacy.enabled);
        assert_eq!(legacy.mode_for(None, None), Some(Mode::ZhEn));
    }

    #[test]
    fn a_custom_base_accepts_any_model_name_and_the_builtin_keeps_deepseek_only() {
        let mut stored = StoredConfig::default();
        stored.public.api_base = "https://relay.example.com".to_owned();
        let patched = apply_patch(&stored, &serde_json::json!({"model": "gpt-4o-mini"})).unwrap();
        assert_eq!(patched.stored.public.model, "gpt-4o-mini");
        let builtin = apply_patch(
            &StoredConfig::default(),
            &serde_json::json!({"model": "gpt-4o-mini"}),
        );
        assert_eq!(builtin.unwrap_err().code, "translation_bad_config");
        assert!(
            apply_patch(
                &StoredConfig::default(),
                &serde_json::json!({"model": "deepseek-chat"}),
            )
            .is_ok()
        );
    }

    #[test]
    fn a_base_with_a_path_query_or_fragment_is_rejected() {
        for bad in [
            "https://relay.example.com/v1",
            "https://r.io?x=1",
            "https://r.io#f",
            "ftp://relay.example.com",
            "not a url",
        ] {
            assert!(
                apply_patch(
                    &StoredConfig::default(),
                    &serde_json::json!({"api_base": bad})
                )
                .is_err()
            );
        }
    }

    #[test]
    fn an_empty_base_is_accepted_and_clears_the_custom_one() {
        let mut stored = StoredConfig::default();
        stored.public.api_base = "https://relay.example.com".to_owned();
        let patched = apply_patch(&stored, &serde_json::json!({"api_base": ""})).unwrap();
        assert_eq!(patched.stored.public.api_base, "");
    }

    #[test]
    fn a_trailing_slash_is_tolerated_as_the_same_root() {
        let patched = apply_patch(
            &StoredConfig::default(),
            &serde_json::json!({"api_base": "https://relay.example.com/"}),
        )
        .unwrap();
        assert_eq!(patched.stored.public.api_base, "https://relay.example.com");
        let stored = TranslationConfig::from_stored(Some(&serde_json::json!({
            "enabled": true, "mode": "zh-en", "api_base": "https://relay.example.com//"
        })));
        assert_eq!(stored.api_base, "https://relay.example.com");
        assert!(stored.enabled);
    }

    #[test]
    fn the_protocol_is_persisted_and_an_unknown_one_is_rejected() {
        let mut stored = StoredConfig::default();
        stored.public.api_base = "https://relay.example.com".to_owned();
        let patched = apply_patch(&stored, &serde_json::json!({"protocol": "anthropic"})).unwrap();
        assert_eq!(patched.stored.public.protocol, Protocol::Anthropic);
        assert!(apply_patch(&stored, &serde_json::json!({"protocol": "grpc"})).is_err());
        let round: StoredConfig =
            serde_json::from_value(serde_json::to_value(&patched.stored).unwrap()).unwrap();
        assert_eq!(round.public.api_base, "https://relay.example.com");
        assert_eq!(round.public.protocol, Protocol::Anthropic);
    }

    #[test]
    fn a_stored_custom_base_is_loaded_and_a_malformed_one_disables_the_plugin() {
        let mut cfg = TranslationConfig::from_stored(Some(&serde_json::json!({
            "enabled": true,
            "mode": "zh-en",
            "api_base": "https://relay.example.com",
            "protocol": "anthropic",
            "model": "any-model"
        })));
        assert!(cfg.enabled);
        assert_eq!(cfg.api_base, "https://relay.example.com");
        assert_eq!(cfg.protocol, Protocol::Anthropic);
        assert_eq!(cfg.model, "any-model");
        cfg = TranslationConfig::from_stored(Some(&serde_json::json!({
            "enabled": true,
            "api_base": "https://relay.example.com/with/path"
        })));
        assert!(!cfg.enabled, "a malformed stored base disables the plugin");
        cfg = TranslationConfig::from_stored(Some(&serde_json::json!({
            "enabled": true, "mode": "zh-en", "model": "deepseek-chat", "api_base": ""
        })));
        assert!(cfg.enabled);
        assert_eq!(cfg.model, "deepseek-chat");
    }

    fn patch(v: Value) -> Result<Patched, TranslationError> {
        apply_patch(&StoredConfig::default(), &v)
    }

    #[test]
    fn defaults_are_off_and_never_need_a_key() {
        let cfg = TranslationConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.mode, Mode::ZhEn);
        assert_eq!(cfg.model, "deepseek-flash");
        assert_eq!(cfg.timeout_ms, 8_000);
        assert_eq!(cfg.max_retries, 1);
        assert_eq!(cfg.on_failure, OnFailure::Forward);
        assert!(!cfg.mode.is_local());
    }

    #[test]
    fn final_only_is_opt_in_and_survives_partial_updates() {
        let old = json!({"translate_replies":true});
        assert!(!TranslationConfig::from_stored(Some(&old)).final_only);
        let saved = patch(json!({"translate_replies":true,"final_only":true}))
            .unwrap()
            .stored;
        let raw = serde_json::to_value(&saved).unwrap();
        assert!(TranslationConfig::from_stored(Some(&raw)).final_only);
        let off = apply_patch(&saved, &json!({"translate_replies":false})).unwrap();
        assert!(off.stored.public.final_only);
        assert!(!off.stored.public.translate_replies);
        assert!(patch(json!({"final_only":"true"})).is_err());
    }

    #[test]
    fn a_patch_validates_every_field_it_touches() {
        assert_eq!(patch(json!({"mode": "typo"})).unwrap_err(), bad_config());
        assert_eq!(
            patch(json!({"adaptive_prompt": "true"})).unwrap_err(),
            bad_config()
        );
        assert_eq!(patch(json!({"model": "gpt-4o"})).unwrap_err(), bad_config());
        assert_eq!(patch(json!({"timeout_ms": 499})).unwrap_err(), bad_config());
        assert_eq!(
            patch(json!({ "timeout_ms": MAX_ATTEMPT_MS + 1 })).unwrap_err(),
            bad_config()
        );
        assert_eq!(
            patch(json!({"timeout_ms": MAX_ATTEMPT_MS}))
                .unwrap()
                .stored
                .public
                .timeout_ms,
            MAX_ATTEMPT_MS
        );
        assert_eq!(patch(json!({"max_retries": 3})).unwrap_err(), bad_config());
        assert_eq!(
            patch(json!({"max_retries": 1.5})).unwrap_err(),
            bad_config()
        );
        assert_eq!(
            patch(json!({"reply_reserve_ms": 999})).unwrap_err(),
            bad_config()
        );
        assert_eq!(
            patch(json!({"on_failure": "retry"})).unwrap_err(),
            bad_config()
        );
        assert_eq!(patch(json!({"input_price": -1})).unwrap_err(), bad_config());
        assert_eq!(
            patch(json!({"api_key": "has space"})).unwrap_err().code,
            "translation_bad_key"
        );

        let ok = patch(json!({
            "enabled": true, "mode": "s2t",
            "model": "DeepSeek-Chat", "timeout_ms": 8000.0, "max_retries": 2,
            "on_failure": "reject", "input_price": 1.5, "api_key": "sk-0123456789"
        }))
        .unwrap();
        let cfg = &ok.stored.public;
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, Mode::S2t);
        assert_eq!(cfg.model, "DeepSeek-Chat");
        assert_eq!(cfg.timeout_ms, 8_000);
        assert_eq!(cfg.max_retries, 2);
        assert_eq!(cfg.on_failure, OnFailure::Reject);
        assert_eq!(cfg.input_price, 1.5);
        assert_eq!(ok.api_key.as_deref(), Some("sk-0123456789"));
        assert_eq!(cfg.reply_reserve_ms, 15_000);
        assert!(cfg.mode.is_local());
    }

    #[test]
    fn a_key_is_cleared_only_on_request_and_never_echoed_into_the_public_fields() {
        let previous = StoredConfig {
            secret: Some("enc:v1:aaaa:bbbb:cccc".to_owned()),
            ..StoredConfig::default()
        };
        let kept = apply_patch(&previous, &json!({"enabled": false})).unwrap();
        assert_eq!(kept.stored.secret.as_deref(), Some("enc:v1:aaaa:bbbb:cccc"));
        assert_eq!(kept.api_key, None);
        let cleared = apply_patch(&previous, &json!({"clear_key": true})).unwrap();
        assert_eq!(cleared.stored.secret, None);
        let public = serde_json::to_value(&cleared.stored.public).unwrap();
        assert!(public.get("secret").is_none() && public.get("api_key").is_none());
    }

    #[test]
    fn stored_config_loads_leniently_and_only_a_literal_true_opts_in() {
        assert_eq!(
            TranslationConfig::from_stored(None),
            TranslationConfig::default()
        );
        assert!(!TranslationConfig::from_stored(Some(&json!({"secret": "enc:v1:x"}))).enabled);
        assert!(!TranslationConfig::from_stored(Some(&json!({"enabled": "true"}))).enabled);
        let cfg = TranslationConfig::from_stored(Some(&json!({
            "enabled": true, "mode": "en-zh",
            "on_failure": "reject", "timeout_ms": 5000, "max_retries": 2
        })));
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, Mode::EnZh);
        assert_eq!(cfg.on_failure, OnFailure::Reject);
        assert_eq!((cfg.timeout_ms, cfg.max_retries), (5_000, 2));
        let bad = TranslationConfig::from_stored(Some(&json!({
            "enabled": true, "mode": "typo", "on_failure": "nope", "timeout_ms": 1,
            "max_retries": "2", "model": 7, "split_prompt": "yes"
        })));
        assert!(!bad.enabled);
        assert_eq!(bad.on_failure, OnFailure::Forward);
        assert_eq!(bad.timeout_ms, 8_000);
        assert_eq!(bad.max_retries, 1);
        assert_eq!(bad.model, "deepseek-flash");
        assert!(!bad.split_prompt);
    }

    #[test]
    fn modes_round_trip() {
        for mode in Mode::ALL {
            assert_eq!(mode.as_str().parse::<Mode>(), Ok(mode));
            assert_eq!(serde_json::to_value(mode).unwrap(), json!(mode.as_str()));
            assert_eq!(mode.is_local(), matches!(mode, Mode::S2t | Mode::T2s));
        }
        assert!("zh-cn".parse::<Mode>().is_err());
    }

    #[test]
    fn chinese_styles_round_trip() {
        for style in ChineseStyle::ALL {
            assert_eq!(style.as_str().parse::<ChineseStyle>(), Ok(style));
            assert_eq!(serde_json::to_value(style).unwrap(), json!(style.as_str()));
        }
        assert_eq!(ChineseStyle::default().as_str(), "default");
        assert!("sg-my".parse::<ChineseStyle>().is_err());
    }

    #[test]
    fn a_style_loads_leniently_and_a_patch_validates_it() {
        let stored = json!({"enabled": true, "mode": "en-zh", "zh_style": "sg_my"});
        let cfg = TranslationConfig::from_stored(Some(&stored));
        assert!(cfg.enabled);
        assert_eq!(cfg.zh_style, ChineseStyle::SgMy);
        // A style is a preference, not a protocol: an unreadable value falls back and keeps the
        // plugin on.
        let typo = TranslationConfig::from_stored(Some(&json!({
            "enabled": true, "mode": "en-zh", "zh_style": "sg-my"
        })));
        assert!(typo.enabled);
        assert_eq!(typo.zh_style, ChineseStyle::Default);
        // A panel patch is strict, so the UI cannot persist a style the engine cannot read.
        assert_eq!(
            apply_patch(&StoredConfig::default(), &json!({"zh_style": "sg-my"})).unwrap_err(),
            bad_config()
        );
        let patched = apply_patch(&StoredConfig::default(), &json!({"zh_style": "mainland"}))
            .unwrap()
            .stored
            .public;
        assert_eq!(patched.zh_style, ChineseStyle::Mainland);
        // The default config carries the field, so the panel always has something to select.
        let public = serde_json::to_value(TranslationConfig::default()).unwrap();
        assert_eq!(public["zh_style"], json!("default"));
    }

    #[test]
    fn zh_to_zh_needs_the_provider_only_with_a_regional_style() {
        let mut cfg = TranslationConfig {
            enabled: true,
            mode: Mode::ZhZh,
            ..TranslationConfig::default()
        };
        // `default` leaves the text as typed: no request may reach the provider, so no key is
        // required either.
        assert!(!cfg.needs_provider());
        cfg.zh_style = ChineseStyle::Mainland;
        assert!(cfg.needs_provider());
        // The same rule applies when `zh-zh` arrives through a routing rule.
        cfg.zh_style = ChineseStyle::Default;
        cfg.rule_scope = RuleScope::Account;
        cfg.rule_fallback = RuleFallback::Off;
        cfg.account_rules
            .insert("sg".to_owned(), RuleAction::Translate(Mode::ZhZh));
        assert!(!cfg.needs_provider());
        cfg.zh_style = ChineseStyle::SgMy;
        assert!(cfg.needs_provider());
    }

    #[test]
    fn a_custom_prompt_loads_leniently_and_a_patch_validates_it() {
        let stored = json!({
            "enabled": true,
            "mode": "en-zh",
            "custom_prompt": "  代码注释保持中文。\r\n术语用「接口」。  ",
        });
        let cfg = TranslationConfig::from_stored(Some(&stored));
        assert!(cfg.enabled);
        assert_eq!(cfg.custom_prompt, "代码注释保持中文。\n术语用「接口」。");
        // Guidance is a preference: an unreadable value falls back to the built-in prompt and
        // keeps the plugin on.
        for bad in [
            json!({"enabled": true, "mode": "en-zh", "custom_prompt": "⟦x⟧"}),
            json!({"enabled": true, "mode": "en-zh", "custom_prompt": "a\u{7}b"}),
            json!({"enabled": true, "mode": "en-zh", "custom_prompt": "长".repeat(MAX_CUSTOM_PROMPT + 1)}),
            json!({"enabled": true, "mode": "en-zh", "custom_prompt": 7}),
        ] {
            let cfg = TranslationConfig::from_stored(Some(&bad));
            assert!(cfg.enabled);
            assert!(cfg.custom_prompt.is_empty());
        }
        // A patch is strict, so the panel cannot persist guidance the engine cannot use.
        for bad in [
            json!({"custom_prompt": "⟦x⟧"}),
            json!({"custom_prompt": "a\u{7}b"}),
            json!({"custom_prompt": "长".repeat(MAX_CUSTOM_PROMPT + 1)}),
            json!({"custom_prompt": 7}),
        ] {
            assert_eq!(
                apply_patch(&StoredConfig::default(), &bad).unwrap_err(),
                bad_config()
            );
        }
        let longest = json!({"custom_prompt": "长".repeat(MAX_CUSTOM_PROMPT)});
        assert_eq!(
            apply_patch(&StoredConfig::default(), &longest)
                .unwrap()
                .stored
                .public
                .custom_prompt
                .chars()
                .count(),
            MAX_CUSTOM_PROMPT
        );
        let previous = StoredConfig {
            public: TranslationConfig {
                enabled: true,
                custom_prompt: "旧的".to_owned(),
                ..TranslationConfig::default()
            },
            secret: None,
        };
        let cleared = apply_patch(&previous, &json!({"custom_prompt": "  "}))
            .unwrap()
            .stored
            .public;
        assert!(cleared.custom_prompt.is_empty());
        assert!(cleared.enabled);
    }
}
