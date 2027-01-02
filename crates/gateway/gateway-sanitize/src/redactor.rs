//! Native Fail-Closed Redactor (`NativeRedactor`) and streaming SSE placeholder restorer
//! (`SseRedactionRestorer`), replacing external Go `bin/kin-redact`.
//!
//! Security & symmetry invariants:
//! - **Fail-Closed Iron Law**: whenever `ctx.redaction_enabled` is `true`, if the redactor is
//!   uninitialized, holds an invalid custom rule/regex, or encounters an oversized slice,
//!   `sanitize()` MUST return `Err(SanitizeError::RedactionFailedClosed(...))` and block outbound
//!   dispatch — never silently forwarding unredacted plaintext.
//! - **Deterministic Reversible Mapping**: secrets and PII are replaced with format-safe
//!   placeholders (`[[KIN_REDACT_0001]]` by default, or `[REDACTED_<LABEL>_<N>]` for literal
//!   compatibility) and recorded in `draft.id_map` for symmetric response restoration.
//! - **Cross-Chunk SSE Restoration**: [`SseRedactionRestorer`] buffers incomplete trailing
//!   placeholder prefixes across arbitrary byte/SSE chunk boundaries so split tokens like
//!   `"[[KIN_RED"` + `"ACT_0001]]"` restore 100% deterministically.

use crate::{PlatformPreSanitizer, SanitizeError};
use gateway_ir::{
    AttemptDraft, AttemptIdMap, CodexFileScope, FenceProtectionMode, FlatTextVisitor, SlotContext,
    TextSlotKind, TextVisitorScope,
};
use regex::{Regex, RegexBuilder};
use ring::hmac;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

mod stream;

pub use stream::SseRedactionRestorer;

/// Default per-slice byte limit (32 MiB, matching `bin/kin-redact` `DefaultMaxBodyBytes`).
pub const DEFAULT_REDACT_MAX_SLICE_BYTES: usize = 32 * 1024 * 1024;

/// Static literal secret rule for deterministic native redaction.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiteralRedactionRule {
    pub label: String,
    pub secret: String,
}

/// Match mode for custom pattern rules in [`RedactorConfig`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomRedactionMode {
    #[default]
    Literal,
    Prefix,
    Regex,
}

/// Custom pattern rule for [`NativeRedactor`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CustomRedactionRule {
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub mode: CustomRedactionMode,
    pub pattern: String,
    #[serde(default)]
    pub case_insensitive: bool,
}

/// The panel stores both fields, with the unused one empty. Its prefix and
/// capture semantics differ from the gateway's native `custom_rules`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelRedactionRule {
    pub kind: String,
    pub prefix: String,
    pub regex: String,
}

/// Translate only RE2 escapes. Consuming escaped pairs keeps `\\w` literal;
/// nested bracket classes work both standalone and inside e.g. `[\w-]`.
fn panel_regex(pattern: &str) -> String {
    let mut expression = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            // RE2 treats && and ~~ in character classes as literal characters.
            if matches!(ch, '&' | '~') {
                expression.push('\\');
            }
            expression.push(ch);
            continue;
        }
        match chars.next() {
            Some(angle @ ('<' | '>')) => expression.push(angle),
            Some('b') => expression.push_str(r"(?-u:\b)"),
            Some('B') => expression.push_str(r"(?-u:\B)"),
            Some('w') => expression.push_str("[A-Za-z0-9_]"),
            Some('W') => expression.push_str("[^A-Za-z0-9_]"),
            Some('d') => expression.push_str("[0-9]"),
            Some('D') => expression.push_str("[^0-9]"),
            Some('s') => expression.push_str(r"[\t\n\f\r ]"),
            Some('S') => expression.push_str(r"[^\t\n\f\r ]"),
            Some('Q') => {
                let rest = chars.as_str();
                let (literal, tail) = rest.split_once(r"\E").unwrap_or((rest, ""));
                expression.push_str(&regex::escape(literal));
                chars = tail.chars();
            }
            Some(other) => {
                expression.push('\\');
                expression.push(other);
            }
            None => expression.push('\\'),
        }
    }
    expression
}

pub fn compile_panel_rule(prefix: &str, pattern: &str) -> Result<Regex, &'static str> {
    let expression = match (prefix.is_empty(), pattern.is_empty()) {
        (false, true) => format!(r"{}[A-Za-z0-9_-]{{8,}}", regex::escape(prefix)),
        (true, false) => panel_regex(pattern),
        _ => return Err("expected exactly one prefix or regex"),
    };
    let re = Regex::new(&expression).map_err(|_| "invalid or unsupported regular expression")?;
    if re.is_match("") {
        return Err("regular expression must not match the empty string");
    }
    Ok(re)
}

fn panel_rule_label(kind: &str) -> String {
    let mut label = String::new();
    for ch in kind.chars() {
        if ch.is_ascii_alphanumeric() {
            if label.is_empty() && ch.is_ascii_digit() {
                label.push_str("CUSTOM_");
            }
            label.push(ch.to_ascii_uppercase());
        } else if !label.is_empty() && matches!(ch, '_' | '-' | ' ' | '.') {
            label.push('_');
        }
        if label.len() == 24 {
            break;
        }
    }
    if label.is_empty() {
        return "CUSTOM".to_owned();
    }
    label.trim_end_matches('_').to_owned()
}

/// Output placeholder syntax style.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaceholderStyle {
    /// Canonical gateway double-bracket placeholder: `[[KIN_REDACT_0001]]`.
    #[default]
    KinDoubleBracket,
    /// Labeled bracket placeholder: `[REDACTED_<LABEL>_1]`.
    BracketLabeled,
}

/// Full configuration for [`NativeRedactor`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RedactorConfig {
    /// Detect Bearer tokens, API keys (`sk-*`, `ghp_*`, `AIza*`, `AKIA*`, etc.), JWTs, and PEM private keys.
    #[serde(default = "default_true")]
    pub secrets: bool,
    /// Detect Emails, Mainland China & international phone numbers, CN 18-digit ID cards (mod-11), and Bank cards (Luhn).
    #[serde(default = "default_true")]
    pub personal: bool,
    #[serde(default)]
    pub kinds: std::collections::BTreeMap<String, bool>,
    /// Exact sensitive words to mask.
    #[serde(default)]
    pub words: Vec<String>,
    /// Match `words` case-insensitively.
    #[serde(default, alias = "wordsAnyCase")]
    pub words_any_case: bool,
    #[serde(default)]
    pub rules: Vec<PanelRedactionRule>,
    /// Panel exemptions compare the complete matched value ignoring case.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Exact tokens exempted from redaction.
    #[serde(default)]
    pub allowlist: Vec<String>,
    /// Explicit literal rules.
    #[serde(default)]
    pub literal_rules: Vec<LiteralRedactionRule>,
    /// Custom literal / prefix / regex rules.
    #[serde(default)]
    pub custom_rules: Vec<CustomRedactionRule>,
    #[serde(default)]
    pub placeholder_style: PlaceholderStyle,
    #[serde(default = "default_max_slice_bytes")]
    pub max_slice_bytes: usize,
}

const fn default_true() -> bool {
    true
}

const fn default_max_slice_bytes() -> usize {
    DEFAULT_REDACT_MAX_SLICE_BYTES
}

impl Default for RedactorConfig {
    fn default() -> Self {
        Self {
            secrets: true,
            personal: true,
            kinds: Default::default(),
            words: Vec::new(),
            words_any_case: false,
            rules: Vec::new(),
            allow: Vec::new(),
            allowlist: Vec::new(),
            literal_rules: Vec::new(),
            custom_rules: Vec::new(),
            placeholder_style: PlaceholderStyle::KinDoubleBracket,
            max_slice_bytes: DEFAULT_REDACT_MAX_SLICE_BYTES,
        }
    }
}

#[derive(Clone, Debug)]
enum CompiledCustomMatcher {
    Literal(String),
    Regex(Regex),
    PanelRule(Regex),
}

#[derive(Clone, Debug)]
struct CompiledCustomEntry {
    label: String,
    matcher: CompiledCustomMatcher,
}

#[derive(Clone, Debug, Default)]
enum PlaceholderScope {
    #[default]
    Numbered,
    Request(u128),
    Session(Box<hmac::Key>),
}

#[derive(Clone, Debug, Default)]
pub struct NativeRedactor {
    initialized: bool,
    init_error: Option<String>,
    config: RedactorConfig,
    scope: PlaceholderScope,
    compiled_custom: Vec<CompiledCustomEntry>,
    allow_set: HashSet<String>,
    panel_allow: HashSet<String>,
}

impl NativeRedactor {
    /// Scope placeholders to one request when the upstream retains masked history.
    pub fn with_request_nonce(mut self, nonce: u128) -> Self {
        self.scope = PlaceholderScope::Request(nonce);
        self
    }

    pub fn with_session_key(mut self, key: hmac::Key) -> Self {
        self.scope = PlaceholderScope::Session(Box::new(key));
        self
    }

    pub fn is_ready(&self) -> bool {
        self.initialized && self.init_error.is_none()
    }
    /// Uninitialized redactor: fails closed if `ctx.redaction_enabled == true`.
    pub fn unconfigured() -> Self {
        Self {
            initialized: false,
            init_error: None,
            config: RedactorConfig::default(),
            scope: PlaceholderScope::Numbered,
            compiled_custom: Vec::new(),
            allow_set: HashSet::new(),
            panel_allow: HashSet::new(),
        }
    }

    /// Production redactor initialized with all built-in secret & PII detectors enabled
    /// (`[[KIN_REDACT_0001]]` placeholder format).
    pub fn default_configured() -> Self {
        Self::new(RedactorConfig::default())
    }

    /// Configured redactor with explicit literal rules (`[REDACTED_<LABEL>_<N>]` format).
    pub fn with_literal_rules(rules: Vec<LiteralRedactionRule>) -> Self {
        Self::new(RedactorConfig {
            secrets: false,
            personal: false,
            kinds: Default::default(),
            words: Vec::new(),
            words_any_case: false,
            rules: Vec::new(),
            allow: Vec::new(),
            allowlist: Vec::new(),
            literal_rules: rules,
            custom_rules: Vec::new(),
            placeholder_style: PlaceholderStyle::BracketLabeled,
            max_slice_bytes: DEFAULT_REDACT_MAX_SLICE_BYTES,
        })
    }

    /// Builds a [`NativeRedactor`] from `config`. If any custom rule or limit is invalid, records
    /// the failure internally so `sanitize()` fails closed whenever `ctx.redaction_enabled == true`.
    pub fn new(mut config: RedactorConfig) -> Self {
        if config.max_slice_bytes == 0 {
            return Self {
                initialized: true,
                init_error: Some("redactor max_slice_bytes must be > 0".to_owned()),
                config,
                scope: PlaceholderScope::Numbered,
                compiled_custom: Vec::new(),
                allow_set: HashSet::new(),
                panel_allow: HashSet::new(),
            };
        }

        let mut compiled_custom = Vec::new();
        let mut init_error: Option<String> = None;

        for word in &config.words {
            let trimmed = word.trim();
            if trimmed.is_empty() {
                continue;
            }
            if config.words_any_case {
                match RegexBuilder::new(&regex::escape(trimmed))
                    .case_insensitive(true)
                    .build()
                {
                    Ok(re) => compiled_custom.push(CompiledCustomEntry {
                        label: "WORD".to_owned(),
                        matcher: CompiledCustomMatcher::Regex(re),
                    }),
                    Err(e) => {
                        init_error = Some(format!("invalid redaction word pattern: {e}"));
                        break;
                    }
                }
            } else {
                compiled_custom.push(CompiledCustomEntry {
                    label: "WORD".to_owned(),
                    matcher: CompiledCustomMatcher::Literal(trimmed.to_owned()),
                });
            }
        }

        if init_error.is_none() {
            for rule in &config.custom_rules {
                if rule.pattern.is_empty() {
                    init_error = Some("custom redaction rule pattern must not be empty".to_owned());
                    break;
                }
                let label = sanitize_label(if rule.label.is_empty() {
                    "CUSTOM"
                } else {
                    &rule.label
                });
                match rule.mode {
                    CustomRedactionMode::Literal => {
                        if rule.case_insensitive {
                            match RegexBuilder::new(&regex::escape(&rule.pattern))
                                .case_insensitive(true)
                                .build()
                            {
                                Ok(re) => compiled_custom.push(CompiledCustomEntry {
                                    label,
                                    matcher: CompiledCustomMatcher::Regex(re),
                                }),
                                Err(e) => {
                                    init_error =
                                        Some(format!("invalid literal redaction rule: {e}"));
                                    break;
                                }
                            }
                        } else {
                            compiled_custom.push(CompiledCustomEntry {
                                label,
                                matcher: CompiledCustomMatcher::Literal(rule.pattern.clone()),
                            });
                        }
                    }
                    CustomRedactionMode::Prefix => {
                        let expr = format!(r"{}[A-Za-z0-9._~+/=-]+", regex::escape(&rule.pattern));
                        match RegexBuilder::new(&expr)
                            .case_insensitive(rule.case_insensitive)
                            .build()
                        {
                            Ok(re) => compiled_custom.push(CompiledCustomEntry {
                                label,
                                matcher: CompiledCustomMatcher::Regex(re),
                            }),
                            Err(e) => {
                                init_error = Some(format!("invalid prefix redaction rule: {e}"));
                                break;
                            }
                        }
                    }
                    CustomRedactionMode::Regex => {
                        match RegexBuilder::new(&rule.pattern)
                            .case_insensitive(rule.case_insensitive)
                            .build()
                        {
                            Ok(re) => {
                                if re.is_match("") {
                                    init_error = Some(format!(
                                        "custom redaction regex {:?} must not match empty string",
                                        rule.pattern
                                    ));
                                    break;
                                }
                                compiled_custom.push(CompiledCustomEntry {
                                    label,
                                    matcher: CompiledCustomMatcher::Regex(re),
                                });
                            }
                            Err(e) => {
                                init_error = Some(format!(
                                    "invalid custom redaction regex {:?}: {e}",
                                    rule.pattern
                                ));
                                break;
                            }
                        }
                    }
                }
            }
        }

        if init_error.is_none() && !config.rules.is_empty() {
            config.placeholder_style = PlaceholderStyle::BracketLabeled;
            for (i, rule) in config.rules.iter().enumerate() {
                match compile_panel_rule(&rule.prefix, &rule.regex) {
                    Ok(re) => compiled_custom.push(CompiledCustomEntry {
                        label: panel_rule_label(&rule.kind),
                        matcher: CompiledCustomMatcher::PanelRule(re),
                    }),
                    Err(reason) => {
                        init_error = Some(format!("redaction.rules[{i}]: {reason}"));
                        break;
                    }
                }
            }
        }

        let panel_allow = config
            .allow
            .iter()
            .map(|s| s.trim().to_lowercase())
            .collect();
        let allow_set: HashSet<String> = config
            .allowlist
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        Self {
            initialized: true,
            init_error,
            config,
            scope: PlaceholderScope::Numbered,
            compiled_custom,
            allow_set,
            panel_allow,
        }
    }

    /// Whether `text` carries anything this redactor would mask. The data boundary a third-party
    /// consumer (e.g. the `claude-translation` plugin) must respect before sending text off-box:
    /// a `true` answer means the text may not leave. Applies the same rules, allowlist and
    /// existing-placeholder handling as [`NativeRedactor::sanitize`], but records nothing.
    /// Fail-closed like `sanitize`: uninitialized, misconfigured, or oversized inputs are all
    /// `true` — the text stays on the box.
    pub fn would_redact(&self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        if !self.initialized || self.init_error.is_some() {
            return true;
        }
        if text.len() > self.config.max_slice_bytes {
            return true;
        }
        let has_any_detector = self.config.secrets
            || self.config.personal
            || !self.config.literal_rules.is_empty()
            || !self.compiled_custom.is_empty();
        if !has_any_detector {
            return false;
        }
        let mut id_map = AttemptIdMap::default();
        let mut counter = 1usize;
        matches!(
            self.mask_plain_slice(text, &mut id_map, &mut counter),
            Cow::Owned(_)
        )
    }

    fn mask_plain_slice<'a>(
        &self,
        slice: &'a str,
        id_map: &mut AttemptIdMap,
        counter: &mut usize,
    ) -> Cow<'a, str> {
        if slice.is_empty() {
            return Cow::Borrowed(slice);
        }

        let existing_placeholders = find_existing_placeholder_spans(slice);
        let mut candidates: Vec<CandidateMatch> = Vec::new();

        // 1. Explicit `LiteralRedactionRule`s
        for rule in &self.config.literal_rules {
            if rule.secret.is_empty() {
                continue;
            }
            collect_literal_matches(
                slice,
                &rule.secret,
                &sanitize_label(&rule.label),
                &mut candidates,
            );
        }

        // 2. Custom rules & word lists
        for entry in &self.compiled_custom {
            match &entry.matcher {
                CompiledCustomMatcher::Literal(needle) => {
                    collect_literal_matches(slice, needle, &entry.label, &mut candidates);
                }
                CompiledCustomMatcher::PanelRule(re) => {
                    // kin-redact masks group 1 when it participated, otherwise the full match.
                    for captures in re.captures_iter(slice) {
                        let Some(value) = captures.get(1).or_else(|| captures.get(0)) else {
                            continue;
                        };
                        if value.len() >= 4 {
                            candidates.push(CandidateMatch {
                                start: value.start(),
                                end: value.end(),
                                label: entry.label.clone(),
                            });
                        }
                    }
                }
                CompiledCustomMatcher::Regex(re) => {
                    for m in re.find_iter(slice) {
                        if m.start() < m.end() {
                            candidates.push(CandidateMatch {
                                start: m.start(),
                                end: m.end(),
                                label: entry.label.clone(),
                            });
                        }
                    }
                }
            }
        }

        // 3. Built-in Secret Detectors (`Bearer`, API Keys, JWT, PEM Private Keys)
        if self.config.secrets {
            collect_builtin_secret_matches(slice, &mut candidates);
        }

        // 4. Built-in Personal / PII Detectors (CN ID Card mod-11, Bank Card Luhn, Email, Phone)
        if self.config.personal {
            collect_builtin_personal_matches(slice, &mut candidates);
            collect_panel_personal_matches(slice, &self.config, &mut candidates);
        }

        if candidates.is_empty() {
            return Cow::Borrowed(slice);
        }

        // Filter out matches overlapping existing placeholders or matching allowlist entries.
        candidates.retain(|cand| {
            let matched = &slice[cand.start..cand.end];
            if self.allow_set.contains(matched) {
                return false;
            }
            !existing_placeholders
                .iter()
                .any(|(ps, pe)| cand.start < *pe && *ps < cand.end)
        });

        if candidates.is_empty() {
            return Cow::Borrowed(slice);
        }

        // Leftmost-longest non-overlapping resolution.
        candidates.sort_by(|a, b| {
            a.start
                .cmp(&b.start)
                .then_with(|| (b.end - b.start).cmp(&(a.end - a.start)))
        });

        let mut accepted: Vec<CandidateMatch> = Vec::with_capacity(candidates.len());
        let mut cursor = 0usize;
        let mut allowed_end = 0usize;
        for cand in candidates {
            // Sorted starts mean only fully contained matches may inherit an exemption.
            if cand.start < cursor || cand.end <= allowed_end {
                continue;
            }
            let value = &slice[cand.start..cand.end];
            if !self.panel_allow.is_empty() && self.panel_allow.contains(&value.to_lowercase()) {
                allowed_end = cand.end;
                continue;
            }
            cursor = cand.end;
            accepted.push(cand);
        }
        if accepted.is_empty() {
            return Cow::Borrowed(slice);
        }

        let mut out = String::with_capacity(slice.len() + accepted.len() * 16);
        let mut last_end = 0usize;
        for cand in accepted {
            out.push_str(&slice[last_end..cand.start]);
            let secret = &slice[cand.start..cand.end];
            let placeholder = if let Some(existing) = id_map.placeholder_for_secret(secret) {
                existing.to_owned()
            } else {
                let p = self.allocate_placeholder(secret, &cand.label, counter, id_map);
                id_map.record_redaction(p.clone(), secret.to_owned());
                p
            };
            out.push_str(&placeholder);
            last_end = cand.end;
        }
        out.push_str(&slice[last_end..]);
        Cow::Owned(out)
    }

    fn mask_json_args_slice<'a>(
        &self,
        args_json: &'a str,
        id_map: &mut AttemptIdMap,
        counter: &mut usize,
    ) -> Cow<'a, str> {
        if let Ok(mut parsed) = serde_json::from_str::<Value>(args_json) {
            if self.mask_json_value(&mut parsed, id_map, counter, "", CodexFileScope::Mention) {
                if let Ok(serialized) = serde_json::to_string(&parsed) {
                    return Cow::Owned(serialized);
                }
            }
            return Cow::Borrowed(args_json);
        }
        self.mask_plain_slice(args_json, id_map, counter)
    }

    pub fn redact_json_value(
        &self,
        val: &mut Value,
        id_map: &mut AttemptIdMap,
    ) -> Result<(), SanitizeError> {
        if !self.initialized {
            return Err(SanitizeError::RedactionFailedClosed(
                "routing.redaction.enabled=true but NativeRedactor engine is not configured"
                    .to_owned(),
            ));
        }
        if let Some(ref reason) = self.init_error {
            return Err(SanitizeError::RedactionFailedClosed(format!(
                "routing.redaction.enabled=true but NativeRedactor configuration is invalid: {reason}"
            )));
        }
        let has_any_detector = self.config.secrets
            || self.config.personal
            || !self.config.literal_rules.is_empty()
            || !self.compiled_custom.is_empty();
        if !has_any_detector {
            return Ok(());
        }
        let mut counter = 1usize;
        self.mask_json_value(val, id_map, &mut counter, "", CodexFileScope::Body);
        Ok(())
    }

    pub fn restore_json_value(val: &mut Value, id_map: &AttemptIdMap) {
        if !id_map.has_redactions() && !id_map.has_brand_aliases() {
            return;
        }
        match val {
            Value::String(s) => {
                let mut restored = if id_map.has_redactions() {
                    id_map.unmask_redacted_text(s)
                } else {
                    s.clone()
                };
                if id_map.has_brand_aliases() {
                    restored = id_map.restore_brand_aliases_in_text(&restored);
                }
                if restored != *s {
                    *s = restored;
                }
            }
            Value::Array(arr) => {
                for elem in arr {
                    Self::restore_json_value(elem, id_map);
                }
            }
            Value::Object(map) => {
                for (_k, v) in map.iter_mut() {
                    Self::restore_json_value(v, id_map);
                }
            }
            _ => {}
        }
    }

    fn mask_json_value(
        &self,
        val: &mut Value,
        id_map: &mut AttemptIdMap,
        counter: &mut usize,
        key: &str,
        scope: CodexFileScope,
    ) -> bool {
        match val {
            Value::String(s) => {
                if scope.references_file(key, s) {
                    return false;
                }
                if let Cow::Owned(masked) = self.mask_plain_slice(s, id_map, counter) {
                    *s = masked;
                    true
                } else {
                    false
                }
            }
            Value::Array(arr) => {
                let mut changed = false;
                for elem in arr {
                    if self.mask_json_value(elem, id_map, counter, key, scope) {
                        changed = true;
                    }
                }
                changed
            }
            Value::Object(map) => {
                let mut changed = false;
                let past_search =
                    map.get("type").and_then(Value::as_str) == Some("file_search_call");
                for (key, v) in map.iter_mut() {
                    // Image payloads are opaque. The same keys in prompt variables and
                    // tool arguments still carry user text.
                    if matches!(
                        (scope, key.as_str()),
                        (
                            CodexFileScope::Body,
                            "image" | "images" | "mask" | "reference_images"
                        ) | (CodexFileScope::Body | CodexFileScope::Content, "image_url")
                    ) {
                        continue;
                    }
                    let child = scope.field(key, past_search);
                    if self.mask_json_value(v, id_map, counter, key, child) {
                        changed = true;
                    }
                }
                changed
            }
            _ => false,
        }
    }

    fn allocate_placeholder(
        &self,
        secret: &str,
        label: &str,
        counter: &mut usize,
        id_map: &AttemptIdMap,
    ) -> String {
        let mut collision = 0;
        let (counter, label, nonce) = match &self.scope {
            PlaceholderScope::Numbered => (counter, label, None),
            PlaceholderScope::Request(nonce) => (counter, label, Some(*nonce)),
            PlaceholderScope::Session(key) => {
                let tag = hmac::sign(key, secret.as_bytes());
                let prefix = tag.as_ref().first_chunk().expect("SHA-256 has 32 bytes");
                (&mut collision, "VALUE", Some(u128::from_be_bytes(*prefix)))
            }
        };
        loop {
            let n = *counter;
            *counter += 1;
            let candidate = match (self.config.placeholder_style, nonce) {
                (PlaceholderStyle::KinDoubleBracket, None) => format!("[[KIN_REDACT_{n:04}]]"),
                (PlaceholderStyle::BracketLabeled, None) => format!("[REDACTED_{label}_{n}]"),
                (PlaceholderStyle::KinDoubleBracket, Some(nonce)) => {
                    format!("[[KIN_REDACT_{n:04}_{nonce:032X}]]")
                }
                (PlaceholderStyle::BracketLabeled, Some(nonce)) => {
                    format!("[REDACTED_{label}_{n}_{nonce:032X}]")
                }
            };
            if id_map.secret_for_placeholder(&candidate).is_none() {
                return candidate;
            }
        }
    }
}

impl PlatformPreSanitizer for NativeRedactor {
    fn sanitizer_name(&self) -> &'static str {
        "native_redactor"
    }

    fn sanitize(&self, draft: &mut AttemptDraft, ctx: &SlotContext) -> Result<(), SanitizeError> {
        if !ctx.redaction_enabled {
            return Ok(());
        }
        if !self.initialized {
            return Err(SanitizeError::RedactionFailedClosed(
                "routing.redaction.enabled=true but NativeRedactor engine is not configured"
                    .to_owned(),
            ));
        }
        if let Some(ref reason) = self.init_error {
            return Err(SanitizeError::RedactionFailedClosed(format!(
                "routing.redaction.enabled=true but NativeRedactor configuration is invalid: {reason}"
            )));
        }

        let has_any_detector = self.config.secrets
            || self.config.personal
            || !self.config.literal_rules.is_empty()
            || !self.compiled_custom.is_empty();
        if !has_any_detector {
            return Ok(());
        }

        // Detach `id_map` temporarily so the visitor closure can update it in-place while
        // preserving Copy-on-Write on untouched `draft` sections.
        let mut working_id_map = std::mem::take(&mut draft.id_map);
        let mut counter = 1usize;
        let mut slice_overflow_err: Option<SanitizeError> = None;

        //Secrets inside code fences MUST ALSO be redacted (never leak an API key inside ```bash```!),
        //so `FenceProtectionMode::None` is used deliberately here.
        let scope = TextVisitorScope::all_mutable()
            .with_official_harness_directives(false)
            .with_tool_call_args(true)
            .with_tool_result_output(true)
            .with_unsigned_thinking(true)
            .with_fence_protection(FenceProtectionMode::None);

        FlatTextVisitor::new(scope).visit_draft(draft, |slot, slice| {
            if slice_overflow_err.is_some() {
                return Cow::Borrowed(slice);
            }
            if slice.len() > self.config.max_slice_bytes {
                slice_overflow_err = Some(SanitizeError::RedactionFailedClosed(format!(
                    "redaction slice size ({} bytes) exceeds configured limit ({} bytes)",
                    slice.len(),
                    self.config.max_slice_bytes
                )));
                return Cow::Borrowed(slice);
            }
            match slot {
                TextSlotKind::ToolCallArgs { .. } => {
                    self.mask_json_args_slice(slice, &mut working_id_map, &mut counter)
                }
                _ => self.mask_plain_slice(slice, &mut working_id_map, &mut counter),
            }
        });

        if slice_overflow_err.is_none() {
            if let Some(ref cwd) = draft.outbound_caller_cwd {
                if let Cow::Owned(masked_cwd) =
                    self.mask_plain_slice(cwd, &mut working_id_map, &mut counter)
                {
                    draft.outbound_caller_cwd = gateway_ir::validate_caller_cwd(&masked_cwd);
                }
            }
            if let Some(ref mem) = draft.outbound_client_memory_dir {
                if let Cow::Owned(masked_mem) =
                    self.mask_plain_slice(mem, &mut working_id_map, &mut counter)
                {
                    draft.outbound_client_memory_dir = gateway_ir::validate_caller_cwd(&masked_mem);
                }
            }
        }

        draft.id_map = working_id_map;

        if let Some(err) = slice_overflow_err {
            return Err(err);
        }
        Ok(())
    }
}

// ============================================================================
// Built-in Secret & Personal Data Detectors
// ============================================================================

#[derive(Clone, Debug)]
struct CandidateMatch {
    start: usize,
    end: usize,
    label: String,
}

static RE_EXISTING_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\[\[KIN_REDACT_[0-9]{1,8}(?:_[0-9A-F]{32})?\]\]|",
        r"\[REDACTED_[A-Z0-9_]+_[0-9]{1,8}(?:_[0-9A-F]{32})?\]"
    ))
    .unwrap()
});

static RE_PEM_PRIVATE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?s)-----BEGIN (?:[A-Z0-9 ]+ )?PRIVATE KEY-----.*?-----END (?:[A-Z0-9 ]+ )?PRIVATE KEY-----",
    )
    .unwrap()
});

static RE_BEARER_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bBearer[ \t]+([A-Za-z0-9._~+/=-]{16,})").unwrap());

static RE_JWT_TOKEN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b").unwrap()
});

static RE_KNOWN_API_KEYS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\b(?:",
        r"sk-(?:ant-|proj-|or-v1-|svcacct-|admin-|live-|test-)?[A-Za-z0-9_-]{16,}",
        r"|(?:rk|pk)_live_[A-Za-z0-9]{16,}",
        r"|[a-z]{2,4}_sk_[A-Za-z0-9_-]{20,}",
        r"|gh[pousr]_[A-Za-z0-9]{30,}",
        r"|github_pat_[A-Za-z0-9_]{36,}",
        r"|glpat-[A-Za-z0-9_-]{20,}",
        r"|AIza[0-9A-Za-z_-]{35}",
        r"|xox[abposr]-[0-9A-Za-z-]{10,}",
        r"|(?:AKIA|ASIA)[0-9A-Z]{16}",
        r"|(?:hf|gsk)_[A-Za-z0-9]{24,}",
        r"|xai-[A-Za-z0-9_-]{24,}",
        r"|npm_[A-Za-z0-9]{30,}",
        r")\b"
    ))
    .unwrap()
});

static RE_EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,24}\b").unwrap()
});

static RE_CN_ID_CARD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b[1-9]\d{5}(?:18|19|20)\d{2}(?:0[1-9]|1[0-2])(?:0[1-9]|[12]\d|3[01])\d{3}[\dXx]\b",
    )
    .unwrap()
});

static RE_CN_PHONE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:\+?86[- ]?)?1[3-9]\d{9}").unwrap());

static RE_INTL_PHONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\+(?:1|44|49|33|61|65|81|82|852|853|886)[- ]?\d(?:[\d -]{6,12}\d)").unwrap()
});

static RE_BANK_CARD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[3-6]\d{3}(?:[ -]?\d{4}){2,3}(?:[ -]?\d{1,3})?").unwrap());

fn sanitize_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().max(4));
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else if ch == '_' || ch == '-' {
            out.push('_');
        }
    }
    if out.is_empty() {
        "SECRET".to_owned()
    } else {
        out
    }
}

fn find_existing_placeholder_spans(slice: &str) -> Vec<(usize, usize)> {
    if !slice.contains('[') {
        return Vec::new();
    }
    RE_EXISTING_PLACEHOLDER
        .find_iter(slice)
        .map(|m| (m.start(), m.end()))
        .collect()
}

fn collect_literal_matches(slice: &str, needle: &str, label: &str, out: &mut Vec<CandidateMatch>) {
    let mut from = 0usize;
    while let Some(rel) = slice[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        out.push(CandidateMatch {
            start,
            end,
            label: label.to_owned(),
        });
        from = end;
    }
}

fn collect_builtin_secret_matches(slice: &str, out: &mut Vec<CandidateMatch>) {
    if slice.contains("PRIVATE KEY-----") {
        for m in RE_PEM_PRIVATE_KEY.find_iter(slice) {
            out.push(CandidateMatch {
                start: m.start(),
                end: m.end(),
                label: "PRIVATEKEY".to_owned(),
            });
        }
    }

    if slice.contains("Bearer") || slice.contains("bearer") || slice.contains("BEARER") {
        for caps in RE_BEARER_HEADER.captures_iter(slice) {
            if let Some(tok) = caps.get(1) {
                out.push(CandidateMatch {
                    start: tok.start(),
                    end: tok.end(),
                    label: "BEARER".to_owned(),
                });
            }
        }
    }

    if slice.contains("eyJ") {
        for m in RE_JWT_TOKEN.find_iter(slice) {
            out.push(CandidateMatch {
                start: m.start(),
                end: m.end(),
                label: "JWT".to_owned(),
            });
        }
    }

    for m in RE_KNOWN_API_KEYS.find_iter(slice) {
        out.push(CandidateMatch {
            start: m.start(),
            end: m.end(),
            label: "APIKEY".to_owned(),
        });
    }
}

mod personal;
use personal::collect_panel_personal_matches;

fn collect_builtin_personal_matches(slice: &str, out: &mut Vec<CandidateMatch>) {
    // 1. Emails (with false-positive guards for `git@`, `example.com`, `@2x.png`, URL authority)
    if slice.contains('@') {
        for m in RE_EMAIL.find_iter(slice) {
            if is_redactable_email(slice, m.start(), m.end()) {
                out.push(CandidateMatch {
                    start: m.start(),
                    end: m.end(),
                    label: "EMAIL".to_owned(),
                });
            }
        }
    }

    // 2. Mainland China 18-digit ID card (ISO 7064 mod-11 check)
    for m in RE_CN_ID_CARD.find_iter(slice) {
        if has_numeric_token_boundary(slice, m.start(), m.end()) && is_valid_cn_id_card(m.as_str())
        {
            out.push(CandidateMatch {
                start: m.start(),
                end: m.end(),
                label: "IDCARD".to_owned(),
            });
        }
    }

    // 3. Bank card numbers (15..=19 digits + Luhn check)
    for m in RE_BANK_CARD.find_iter(slice) {
        if has_numeric_token_boundary(slice, m.start(), m.end())
            && is_valid_luhn_bank_card(m.as_str())
        {
            out.push(CandidateMatch {
                start: m.start(),
                end: m.end(),
                label: "BANKCARD".to_owned(),
            });
        }
    }

    // 4. Mainland China & international phone numbers
    for m in RE_CN_PHONE.find_iter(slice) {
        if has_phone_boundary(slice, m.start(), m.end()) {
            out.push(CandidateMatch {
                start: m.start(),
                end: m.end(),
                label: "PHONE".to_owned(),
            });
        }
    }
    if slice.contains('+') {
        for m in RE_INTL_PHONE.find_iter(slice) {
            if has_phone_boundary(slice, m.start(), m.end()) {
                out.push(CandidateMatch {
                    start: m.start(),
                    end: m.end(),
                    label: "PHONE".to_owned(),
                });
            }
        }
    }
}

fn is_redactable_email(slice: &str, start: usize, end: usize) -> bool {
    let matched = &slice[start..end];
    let Some((local, domain)) = matched.split_once('@') else {
        return false;
    };
    let local_lower = local.to_ascii_lowercase();
    let domain_lower = domain.to_ascii_lowercase();

    // Skip SSH git remotes (`git@github.com:org/repo`) and URL user:pass@host authorities
    if local_lower == "git" && slice[end..].starts_with(':') {
        return false;
    }
    if start >= 3 && slice[..start].ends_with("://") {
        return false;
    }
    if start > 0 && slice.as_bytes()[start - 1] == b':' && slice[..start - 1].contains("://") {
        return false;
    }

    // Skip documentation/test domains and automated noreply addresses
    if matches!(
        domain_lower.as_str(),
        "example.com" | "example.org" | "example.net" | "localhost" | "test.local"
    ) || domain_lower.ends_with(".example.com")
        || local_lower == "noreply"
        || local_lower == "no-reply"
    {
        return false;
    }

    // Skip retina/asset suffixes like `logo@2x.png` or `@README.md`
    let asset_exts = [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".css", ".js", ".mjs", ".ts",
        ".tsx", ".rs", ".go", ".py", ".md", ".json", ".toml", ".yaml", ".yml",
    ];
    if asset_exts.iter().any(|ext| domain_lower.ends_with(ext)) {
        return false;
    }
    true
}

/// Rejects matches embedded inside longer numbers, decimals (`3.14159...`), hex strings, or UUIDs.
fn has_numeric_token_boundary(slice: &str, start: usize, end: usize) -> bool {
    let bytes = slice.as_bytes();
    if start > 0 {
        let prev = bytes[start - 1];
        if prev.is_ascii_alphanumeric() || prev == b'_' {
            return false;
        }
        if prev == b'.' && start >= 2 && bytes[start - 2].is_ascii_digit() {
            return false;
        }
        if prev == b'-' && start >= 2 && bytes[start - 2].is_ascii_hexdigit() {
            return false;
        }
    }
    if end < bytes.len() {
        let next = bytes[end];
        if next.is_ascii_alphanumeric() || next == b'_' {
            return false;
        }
        if next == b'.' && end + 1 < bytes.len() && bytes[end + 1].is_ascii_digit() {
            return false;
        }
        if next == b'-' && end + 1 < bytes.len() && bytes[end + 1].is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn has_phone_boundary(slice: &str, start: usize, end: usize) -> bool {
    if !has_numeric_token_boundary(slice, start, end) {
        return false;
    }
    // Exclude bare JSON numeric values like `{"timestamp":13800138000}`
    let before = slice[..start].trim_end_matches([' ', '\t']);
    let after = slice[end..].trim_start_matches([' ', '\t']);
    if before.ends_with(':')
        && !slice[start..end].starts_with('+')
        && !slice[start..end].contains('-')
        && !slice[start..end].contains(' ')
        && after
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b',' | b'}' | b']'))
    {
        return false;
    }
    true
}

fn is_valid_cn_id_card(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.len() != 18 {
        return false;
    }
    const WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
    const CHECK_CHARS: [u8; 11] = [
        b'1', b'0', b'X', b'9', b'8', b'7', b'6', b'5', b'4', b'3', b'2',
    ];

    let mut sum = 0u32;
    for i in 0..17 {
        if !bytes[i].is_ascii_digit() {
            return false;
        }
        sum += u32::from(bytes[i] - b'0') * WEIGHTS[i];
    }
    let expected = CHECK_CHARS[(sum % 11) as usize];
    bytes[17].to_ascii_uppercase() == expected
}

fn is_valid_luhn_bank_card(raw: &str) -> bool {
    let mut digits: [u8; 20] = [0; 20];
    let mut len = 0usize;
    for b in raw.bytes() {
        if b.is_ascii_digit() {
            if len >= 20 {
                return false;
            }
            digits[len] = b - b'0';
            len += 1;
        } else if b != b' ' && b != b'-' {
            return false;
        }
    }
    if !(15..=19).contains(&len) {
        return false;
    }
    // Reject trivial constant-digit sequences
    let first = digits[0];
    if digits[..len].iter().all(|&d| d == first) {
        return false;
    }

    let mut sum = 0u32;
    let mut double = false;
    for &d in digits[..len].iter().rev() {
        let mut val = u32::from(d);
        if double {
            val *= 2;
            if val > 9 {
                val -= 9;
            }
        }
        sum += val;
        double = !double;
    }
    sum % 10 == 0
}

#[cfg(test)]
mod tests;
