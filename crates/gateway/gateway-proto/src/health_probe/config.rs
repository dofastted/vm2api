use super::{
    DEFAULT_PROBE_BLOCK_MESSAGE, DEFAULT_PROBE_BLOCK_STATUS, DEFAULT_PROBE_PROMPTS,
    DEFAULT_TINY_MAX_PROMPT_CHARS, DEFAULT_TINY_MAX_TOKENS_THRESHOLD,
};
use serde_json::Value;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelFallbackConfig {
    pub anthropic: String,
    pub openai: String,
    pub google: String,
}

impl Default for ModelFallbackConfig {
    fn default() -> Self {
        Self {
            anthropic: "claude-haiku-4-5-20251001".to_owned(),
            openai: "gpt-5.4".to_owned(),
            google: "gemini-2.5-flash".to_owned(),
        }
    }
}

impl ModelFallbackConfig {
    pub fn for_platform(&self, platform: &str) -> &str {
        match platform {
            "openai" => &self.openai,
            "google" => &self.google,
            _ => &self.anthropic,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CacheDefaultConfig {
    pub enabled: bool,
    pub text: String,
    pub pong_text: String,
    pub prefer_live_snapshot: bool,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub model_fallback: ModelFallbackConfig,
}

impl Default for CacheDefaultConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            text: "ok".to_owned(),
            pong_text: "pong".to_owned(),
            prefer_live_snapshot: true,
            input_tokens: 8,
            output_tokens: 2,
            model_fallback: ModelFallbackConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthMatchConfig {
    pub max_tokens: u64,
    pub max_prompt_chars: usize,
    pub prompts: Vec<String>,
    pub instructional_probes: bool,
    pub require_no_system: bool,
    pub require_no_tools: bool,
    pub require_single_user: bool,
    pub skip_official: bool,
    pub ua_regex: String,
    pub allow_missing_max_tokens: bool,
    pub sub2api_account_test: bool,
}

impl Default for HealthMatchConfig {
    fn default() -> Self {
        Self {
            max_tokens: 1024,
            max_prompt_chars: 80,
            prompts: DEFAULT_PROBE_PROMPTS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            instructional_probes: true,
            require_no_system: true,
            require_no_tools: true,
            require_single_user: true,
            skip_official: true,
            ua_regex: String::new(),
            allow_missing_max_tokens: true,
            sub2api_account_test: true,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProbeBlockConfig {
    pub enabled: bool,
    pub block_arithmetic: bool,
    pub block_tiny_max_tokens: bool,
    pub tiny_max_tokens_threshold: u64,
    pub tiny_max_prompt_chars: usize,
    pub block_standard_probes: bool,
    pub skip_official: bool,
    pub status_code: u16,
    pub message: String,
}

impl Default for ProbeBlockConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            block_arithmetic: true,
            block_tiny_max_tokens: true,
            tiny_max_tokens_threshold: DEFAULT_TINY_MAX_TOKENS_THRESHOLD,
            tiny_max_prompt_chars: DEFAULT_TINY_MAX_PROMPT_CHARS,
            block_standard_probes: false,
            skip_official: false,
            status_code: DEFAULT_PROBE_BLOCK_STATUS,
            message: DEFAULT_PROBE_BLOCK_MESSAGE.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HealthProbeConfig {
    pub enabled: bool,
    pub realtime_probe: bool,
    pub intercept_unofficial: bool,
    pub cache_models: Vec<String>,
    pub cache_model: String,
    pub anthropic_enabled: bool,
    pub openai_enabled: bool,
    pub google_enabled: bool,
    pub cache_default: CacheDefaultConfig,
    pub match_cfg: HealthMatchConfig,
    pub block: ProbeBlockConfig,
}

impl Default for HealthProbeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            realtime_probe: true,
            intercept_unofficial: true,
            cache_models: Vec::new(),
            cache_model: String::new(),
            anthropic_enabled: false,
            openai_enabled: false,
            google_enabled: false,
            cache_default: CacheDefaultConfig::default(),
            match_cfg: HealthMatchConfig::default(),
            block: ProbeBlockConfig::default(),
        }
    }
}

fn json_bool(val: Option<&Value>, fallback: bool) -> bool {
    match val {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|x| x != 0),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => fallback,
        },
        _ => fallback,
    }
}

pub(super) fn json_u64_clamped(val: Option<&Value>, min: u64, max: u64, fallback: u64) -> u64 {
    let raw = match val {
        Some(Value::Number(n)) => n.as_u64().or_else(|| {
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0)
                .map(|f| f as u64)
        }),
        Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
        _ => None,
    };
    match raw {
        Some(n) => n.clamp(min, max),
        None => fallback,
    }
}

fn clean_str(val: Option<&Value>, max_len: usize, fallback: &str) -> String {
    let s = val
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .chars()
        .take(max_len)
        .collect::<String>();
    if s.is_empty() { fallback.to_owned() } else { s }
}

impl HealthProbeConfig {
    pub fn from_routing_json(routing: &Value) -> Self {
        let Some(src) = routing.get("health_probe").and_then(Value::as_object) else {
            return Self::default();
        };

        let explicit_blocks = src.get("anthropic").is_some_and(Value::is_object)
            || src.get("openai").is_some_and(Value::is_object)
            || src.get("google").is_some_and(Value::is_object)
            || src.get("cache_default").is_some_and(Value::is_object)
            || src.contains_key("realtime_probe");

        let legacy_enabled = json_bool(src.get("enabled"), false);
        let openai_legacy_model = src
            .get("real")
            .and_then(|r| r.get("openai_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let gemini_src = src.get("gemini").and_then(Value::as_object);

        let anthropic_enabled = match src.get("anthropic").and_then(Value::as_object) {
            Some(a) => json_bool(a.get("enabled"), false),
            None => !explicit_blocks && legacy_enabled,
        };
        let openai_enabled = match src.get("openai").and_then(Value::as_object) {
            Some(o) => json_bool(o.get("enabled"), false),
            None => !explicit_blocks && legacy_enabled && !openai_legacy_model.is_empty(),
        };
        let google_enabled = match src.get("google").and_then(Value::as_object) {
            Some(g) => json_bool(g.get("enabled"), false),
            None => {
                !explicit_blocks
                    && legacy_enabled
                    && gemini_src.is_none_or(|g| json_bool(g.get("enabled"), true))
            }
        };

        let mut cache_default = CacheDefaultConfig::default();
        if let Some(cd) = src.get("cache_default").and_then(Value::as_object) {
            cache_default.enabled = json_bool(cd.get("enabled"), false);
            cache_default.text = clean_str(cd.get("text"), 200, "ok");
            cache_default.pong_text = clean_str(cd.get("pong_text"), 200, "pong");
            cache_default.prefer_live_snapshot = json_bool(cd.get("prefer_live_snapshot"), true);
            if let Some(usage) = cd.get("usage").and_then(Value::as_object) {
                cache_default.input_tokens =
                    json_u64_clamped(usage.get("input_tokens"), 0, 100_000, 8);
                cache_default.output_tokens =
                    json_u64_clamped(usage.get("output_tokens"), 0, 100_000, 2);
            }
            if let Some(fb) = cd.get("model_fallback").and_then(Value::as_object) {
                cache_default.model_fallback.anthropic =
                    clean_str(fb.get("anthropic"), 120, "claude-haiku-4-5-20251001");
                cache_default.model_fallback.openai = clean_str(fb.get("openai"), 120, "gpt-5.4");
                cache_default.model_fallback.google =
                    clean_str(fb.get("google"), 120, "gemini-2.5-flash");
            }
        }

        let mut match_cfg = HealthMatchConfig::default();
        if let Some(m) = src.get("match").and_then(Value::as_object) {
            match_cfg.max_tokens = json_u64_clamped(m.get("max_tokens"), 1, 4096, 1024);
            match_cfg.max_prompt_chars =
                json_u64_clamped(m.get("max_prompt_chars"), 1, 512, 80) as usize;
            if let Some(Value::Array(arr)) = m.get("prompts") {
                let mut seen = std::collections::HashSet::new();
                let mut out = Vec::new();
                for item in arr {
                    if let Some(raw) = item.as_str() {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let lower = trimmed.to_ascii_lowercase();
                        if seen.insert(lower) {
                            out.push(trimmed.to_owned());
                        }
                    }
                }
                if !out.is_empty() {
                    match_cfg.prompts = out;
                }
            }
            match_cfg.instructional_probes = json_bool(m.get("instructional_probes"), true);
            match_cfg.require_no_system = json_bool(m.get("require_no_system"), true);
            match_cfg.require_no_tools = json_bool(m.get("require_no_tools"), true);
            match_cfg.require_single_user = json_bool(m.get("require_single_user"), true);
            match_cfg.skip_official = json_bool(m.get("skip_official"), true);
            match_cfg.allow_missing_max_tokens = json_bool(m.get("allow_missing_max_tokens"), true);
            match_cfg.sub2api_account_test = json_bool(m.get("sub2api_account_test"), true);
            match_cfg.ua_regex = clean_str(m.get("ua_regex"), 200, "");
        }

        let mut block = ProbeBlockConfig::default();
        if let Some(b) = src.get("block").and_then(Value::as_object) {
            block.enabled = json_bool(b.get("enabled"), false);
            block.block_arithmetic = json_bool(b.get("block_arithmetic"), true);
            block.block_tiny_max_tokens = json_bool(b.get("block_tiny_max_tokens"), true);
            block.tiny_max_tokens_threshold = json_u64_clamped(
                b.get("tiny_max_tokens_threshold"),
                1,
                64,
                DEFAULT_TINY_MAX_TOKENS_THRESHOLD,
            );
            block.tiny_max_prompt_chars = json_u64_clamped(
                b.get("tiny_max_prompt_chars"),
                1,
                512,
                DEFAULT_TINY_MAX_PROMPT_CHARS as u64,
            ) as usize;
            block.block_standard_probes = json_bool(b.get("block_standard_probes"), false);
            block.skip_official = json_bool(b.get("skip_official"), false);
            block.status_code = json_u64_clamped(
                b.get("status_code"),
                400,
                499,
                u64::from(DEFAULT_PROBE_BLOCK_STATUS),
            ) as u16;
            block.message = clean_str(b.get("message"), 300, DEFAULT_PROBE_BLOCK_MESSAGE);
        }

        let cache_models = src
            .get("cache_models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let realtime_probe = json_bool(src.get("realtime_probe"), true);
        let intercept_unofficial = json_bool(src.get("intercept_unofficial"), true);
        let cache_model = clean_str(src.get("cache_model"), 120, "");
        let any_enabled = anthropic_enabled || openai_enabled || google_enabled;

        Self {
            enabled: any_enabled || cache_default.enabled,
            realtime_probe,
            intercept_unofficial,
            cache_models,
            cache_model,
            anthropic_enabled,
            openai_enabled,
            google_enabled,
            cache_default,
            match_cfg,
            block,
        }
    }
}
