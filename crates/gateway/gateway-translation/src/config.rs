//! `claude-translation` plugin configuration: defaults, validation and the stored form.
//!
//! Ported from upstream PR #4058 `translate.mjs` (`defaults`, `patchConfig`, and the lenient load in
//! `createTranslation`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::w;

use crate::error::TranslationError;

/// Id of the plugin row in `plugins` and of every panel route under `/api/panel/plugins/:id`.
pub const PLUGIN_ID: &str = "claude-translation";

static MODEL_NAME: Re = Re::new("^deepseek-[a-z0-9._-]{1,80}$", "i");
static API_KEY_SHAPE: Re = Re::new("^[!-~]{8,512}$", "");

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
            timeout_ms: 8_000,
            adaptive_prompt: false,
            split_prompt: false,
            prompt_window_ms: 0,
            reply_reserve_ms: 15_000,
            max_retries: 1,
            on_failure: OnFailure::Forward,
            input_price: 0.0,
            output_price: 0.0,
        }
    }
}

impl TranslationConfig {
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
        if let Some(model) = text(obj, "model").filter(|m| MODEL_NAME.is_match(&w(m))) {
            cfg.model = model.to_owned();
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
        cfg.adaptive_prompt = flag(obj, "adaptive_prompt") == Some(true);
        cfg.split_prompt = flag(obj, "split_prompt") == Some(true);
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

const BOOL_FIELDS: [BoolField; 2] = [
    ("adaptive_prompt", |c| &mut c.adaptive_prompt),
    ("split_prompt", |c| &mut c.split_prompt),
];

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
    if let Some(v) = obj.get("model") {
        cfg.model = v
            .as_str()
            .filter(|m| MODEL_NAME.is_match(&w(m)))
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
    use serde_json::json;

    use super::*;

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
