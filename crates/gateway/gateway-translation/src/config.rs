//! `claude-translation` plugin configuration: defaults, validation and the stored form.
//!
//! Ported from upstream PR #4058 `translate.mjs` (`defaults`, `patchConfig`, and the lenient load in
//! `createTranslation`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::w;

use crate::error::TranslationError;

/// Id of the plugin row in `plugins` and of every panel route under `/api/panel/plugins/:id`.
pub const PLUGIN_ID: &str = "claude-translation";

static MODEL_NAME: Re = Re::new("^deepseek-[a-z0-9._-]{1,80}$", "i");
static API_KEY_SHAPE: Re = Re::new("^[!-~]{8,512}$", "");
/// A custom `api_base`: an http(s) URL without a path, query or fragment. Digits-and-dots hosts,
/// loopback and private ranges included — a gateway on a LAN is a legitimate endpoint.
static API_BASE_SHAPE: Re = Re::new(
    r"^https?://[A-Za-z0-9._~!$&'()*+,;=%:-]{1,253}(?::\d{1,5})?$",
    "",
);
/// Any model name a custom endpoint may carry: printable ASCII, no spaces, bounded.
static CUSTOM_MODEL_NAME: Re = Re::new("^[!-~]{1,200}$", "");

/// What the plugin does to the current user turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Mode {
    /// Chinese -> English.
    #[default]
    #[serde(rename = "zh-en")]
    ZhEn,
    /// English -> Simplified Chinese.
    #[serde(rename = "en-zh")]
    EnZh,
    /// Simplified -> Traditional (Taiwan).
    #[serde(rename = "s2t")]
    S2t,
    /// Traditional (Taiwan) -> Simplified.
    #[serde(rename = "t2s")]
    T2s,
}

impl Mode {
    pub const ALL: [Mode; 4] = [Mode::ZhEn, Mode::EnZh, Mode::S2t, Mode::T2s];

    pub const fn as_str(self) -> &'static str {
        match self {
            Mode::ZhEn => "zh-en",
            Mode::EnZh => "en-zh",
            Mode::S2t => "s2t",
            Mode::T2s => "t2s",
        }
    }

    /// `local(mode)`: a script conversion needs no key and no network.
    pub const fn is_local(self) -> bool {
        matches!(self, Mode::S2t | Mode::T2s)
    }

    /// #4058's `reverse` map: the direction a reply is translated in.
    pub const fn reverse(self) -> Self {
        match self {
            Mode::ZhEn => Mode::EnZh,
            Mode::EnZh => Mode::ZhEn,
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

/// What happens to a request whose translation degraded (timeout, unavailable, rate limit,
/// validator rejects, oversized or ambiguous input).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    /// Send the original prompt unchanged and mark the request degraded.
    #[default]
    Forward,
    /// Fail the request before anything reaches Claude.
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

/// The wire protocol of the translation endpoint. The default keeps the built-in DeepSeek
/// request/response shape; `anthropic` speaks a Messages-API endpoint instead, so any
/// OpenAI- or Anthropic-compatible relay can serve the translations. Which model actually
/// translates stays the deployment's own `model` choice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// OpenAI `chat/completions` (the built-in DeepSeek shape).
    #[default]
    Openai,
    /// Anthropic `/v1/messages`.
    Anthropic,
}

/// What selects the direction of a request. One dimension is in force at a time, so a key rule
/// and an account rule can never disagree about the same request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    /// Every request takes `mode`.
    #[default]
    Global,
    /// `api_key_rules`, by the internal ID of the inbound API key.
    ApiKey,
    /// `account_rules`, by the ID of the slot that serves the attempt.
    Account,
}

/// The outcome of one rule: a direction, or no translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleAction {
    #[serde(rename = "off")]
    Off,
    #[serde(untagged)]
    Translate(Mode),
}

/// What a request without a rule of its own gets while a rule scope is in force.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleFallback {
    /// The global `mode`.
    #[default]
    Global,
    /// No translation.
    Off,
}

/// Rules by opaque internal ID. Credentials are never used as an ID.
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

/// Ceiling of `timeout_ms`: below the gateway's 55 s silent-window so an attempt cannot hold a
/// slot past the request's own lifetime.
pub const MAX_ATTEMPT_MS: u64 = 50_000;

/// The public configuration: what the panel reads and writes. The API key is never part of it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TranslationConfig {
    pub enabled: bool,
    pub mode: Mode,
    pub model: String,
    /// Root of a custom translation endpoint (e.g. a relay), without path/query/fragment.
    /// Empty keeps the built-in DeepSeek endpoint. A non-empty base lifts the DeepSeek-only
    /// model-name restriction: any name the endpoint serves is accepted.
    pub api_base: String,
    /// Wire protocol of the endpoint: `openai` (default, `/chat/completions`) or
    /// `anthropic` (`/v1/messages`). Only meaningful together with a non-empty `api_base`.
    pub protocol: Protocol,
    #[serde(default)]
    pub rule_scope: RuleScope,
    #[serde(default)]
    pub rule_fallback: RuleFallback,
    #[serde(default)]
    pub api_key_rules: Rules,
    #[serde(default)]
    pub account_rules: Rules,
    /// Fixed per-attempt timeout (`adaptive_prompt` off, and previews). Capped below the
    /// gateway's 55 s silent-window for non-streaming requests: a translation attempt must not
    /// outlive the slot it is stalling.
    pub timeout_ms: u64,
    /// Scale the prompt budget with the length of the current turn.
    pub adaptive_prompt: bool,
    /// Split a long prompt at sentence ends; the translation is used only if every piece passes.
    pub split_prompt: bool,
    /// Upper bound of the time window, counted from the request's arrival; `0` leaves only the
    /// deadline the gateway passes.
    pub prompt_window_ms: u64,
    /// Time kept for Claude's first byte when the prompt window is known.
    pub reply_reserve_ms: u64,
    pub max_retries: u32,
    pub on_failure: OnFailure,
    /// Translate Claude's replies back (#4058's `translate_replies`): the response-side half
    /// of the bilingual transcript. Off by default; only meaningful with `mode: zh-en`.
    pub translate_replies: bool,
    /// 仅在无工具调用的答复正常结束后，合译整轮正文。
    #[serde(default)]
    pub final_only: bool,
    /// With `s2t`/`t2s` (script-only modes), first translate the English reply into Simplified
    /// Chinese and then convert (#4058's `english_fallback`).
    pub english_fallback: bool,
    /// Estimated price per million tokens, for the panel's cost line only.
    pub input_price: f64,
    pub output_price: f64,
}

impl Default for TranslationConfig {
    fn default() -> Self {
        Self {
            // Credentials alone never opt a deployment into third-party processing.
            enabled: false,
            mode: Mode::ZhEn,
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
    /// The direction of a request, `None` when it is not to be translated.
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

    /// Whether any request can take a direction that needs the provider, and so a key.
    pub fn needs_provider(&self) -> bool {
        let needs_cloud =
            |mode: Mode| !mode.is_local() || (self.translate_replies && self.english_fallback);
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

    /// The lenient load of `createTranslation`: a stored object never fails to load. Only a literal
    /// `enabled: true` opts in; an unknown mode disables the plugin; every other field keeps its
    /// stored value only when it has the right shape and falls back to the default otherwise.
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
                // A malformed base disables the plugin rather than sending prompts elsewhere.
                cfg.enabled = false;
            }
        }
        if let Some(model) = text(obj, "model") {
            // A custom endpoint may serve any model name; the built-in one stays DeepSeek-only.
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
        // Unreadable rules disable the plugin: guessing could send text to the provider that a
        // rule was meant to keep away from it.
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

/// What is persisted in `plugins.config_json`: the public fields plus the encrypted API key.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredConfig {
    #[serde(flatten)]
    pub public: TranslationConfig,
    /// `SecretBox::maybe_encrypt(api_key)`; absent when the key comes from the environment or
    /// none was saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// A validated panel patch.
#[derive(Clone, Debug, PartialEq)]
pub struct Patched {
    pub stored: StoredConfig,
    /// A key supplied by the patch, still in the clear: the caller encrypts it before persisting.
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

/// `Number.isInteger(v) && v >= min && v <= max`.
fn integer(obj: &serde_json::Map<String, Value>, key: &str, min: u64, max: u64) -> Option<u64> {
    let n = obj.get(key)?.as_f64()?;
    (n.fract() == 0.0 && n >= min as f64 && n <= max as f64).then_some(n as u64)
}

fn price(obj: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key)?
        .as_f64()
        .filter(|p| p.is_finite() && *p >= 0.0 && *p <= 1_000_000.0)
}

/// A boolean field of [`TranslationConfig`], addressed by its JSON key for patching and loading.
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

/// `patchConfig(previous, patch)`: apply the fields present in `patch` to `previous` and validate
/// the whole result. Whether the key is encrypted is the caller's decision (a preview patch is
/// never persisted).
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
        // A trailing slash is tolerated: it is the same root as without one.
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
        // The model name is judged against the resulting base: custom endpoints serve any name,
        // the built-in endpoint stays DeepSeek-only.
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
        // Official base: only deepseek-* passes.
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
        // A stored config round-trips through JSON with the new fields.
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
        // Empty base + DeepSeek-shaped round-trip keeps the plugin on.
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
        // #4058: `service.save({ mode: 'typo' })` and `save({ adaptive_prompt: 'true' })` fail.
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
        // Untouched fields keep their previous values.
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
        // A fresh install, an upgrade and a configured key do not opt in (#4058).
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
        // An unknown mode disables the plugin; out-of-range and mistyped fields fall back.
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
}
