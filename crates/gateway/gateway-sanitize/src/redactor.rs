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
    AttemptDraft, AttemptIdMap, CodexFileScope, FenceProtectionMode, FlatStreamEvent,
    FlatTextVisitor, ResponseTextPathRestorer, SlotContext, TextSlotKind, TextVisitorScope,
};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

/// Default per-slice byte limit (32 MiB, matching `bin/kin-redact` `DefaultMaxBodyBytes`).
pub const DEFAULT_REDACT_MAX_SLICE_BYTES: usize = 32 * 1024 * 1024;

/// Include room for a 24-byte panel label, the counter and a UUID suffix.
const MAX_PLACEHOLDER_HOLD_BYTES: usize = 96;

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
pub struct NativeRedactor {
    initialized: bool,
    init_error: Option<String>,
    config: RedactorConfig,
    request_nonce: Option<u128>,
    compiled_custom: Vec<CompiledCustomEntry>,
    allow_set: HashSet<String>,
    panel_allow: HashSet<String>,
}

impl NativeRedactor {
    /// Scope placeholders to one request when the upstream retains masked history.
    pub fn with_request_nonce(mut self, nonce: u128) -> Self {
        self.request_nonce = Some(nonce);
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
            request_nonce: None,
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
                request_nonce: None,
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
            request_nonce: None,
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
                let p = self.allocate_placeholder(&cand.label, counter, id_map);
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
        label: &str,
        counter: &mut usize,
        id_map: &AttemptIdMap,
    ) -> String {
        loop {
            let n = *counter;
            *counter += 1;
            let candidate = match (self.config.placeholder_style, self.request_nonce) {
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

// ============================================================================
// Cross-SSE-Chunk Streaming Placeholder Restorer (`SseRedactionRestorer`)
// ============================================================================

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
enum StreamBufKey {
    Text(u32),
    Thinking(u32),
    ToolArgs(u32),
}

/// Stateful cross-SSE-chunk prefix-buffering restorer for [`AttemptIdMap`] redaction placeholders.
///
/// Handles arbitrary byte/token splits across SSE frames (e.g. `"[[KIN_RED"` + `"ACT_0001]]"` or
/// `"[REDACTED_"` + `"APIKEY_1]"`), buffering incomplete prefixes until the next chunk or stream end.
#[derive(Clone, Debug, Default)]
struct StreamChunkBuf {
    redact_buf: String,
    vp_buf: String,
    sha_buf: String,
    brand_buf: String,
    prev_context: String,
    response_paths: ResponseTextPathRestorer,
}

impl StreamChunkBuf {
    fn is_empty(&self) -> bool {
        self.redact_buf.is_empty()
            && self.vp_buf.is_empty()
            && self.sha_buf.is_empty()
            && self.brand_buf.is_empty()
            && self.response_paths.is_empty()
    }
}

#[derive(Clone, Debug, Default)]
pub struct SseRedactionRestorer {
    pending: StreamChunkBuf,
    event_buffers: BTreeMap<StreamBufKey, StreamChunkBuf>,
    text_phases: BTreeMap<u32, compact_str::CompactString>,
    tool_win_forward_slash: BTreeMap<u32, bool>,
}

impl SseRedactionRestorer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pushes a streaming text chunk and returns the safe-to-emit unmasked prefix.
    /// Any incomplete placeholder prefix at the very end of `chunk` is buffered until the next
    /// `push_chunk` or [`Self::flush`].
    pub fn push_chunk(&mut self, chunk: &str, id_map: &AttemptIdMap) -> String {
        if !id_map.has_redactions()
            && id_map.max_slot_token_hold_bytes() == 0
            && self.pending.is_empty()
        {
            return chunk.to_owned();
        }
        Self::push_into_buf(&mut self.pending, chunk, id_map, false, false)
    }

    /// Flushes any remaining buffered bytes at the end of a text stream.
    pub fn flush(&mut self, id_map: &AttemptIdMap) -> String {
        Self::flush_buf(&mut self.pending, id_map, false, false)
    }

    /// Restores placeholders (and virtual paths / tool IDs / tool names) on a [`FlatStreamEvent`]
    /// in-place, buffering per block index across delta chunks and automatically emitting any
    /// flushed tail deltas into `flushed_before_terminal` before the current event.
    pub fn restore_stream_event(
        &mut self,
        event: &mut FlatStreamEvent,
        id_map: &AttemptIdMap,
        flushed_before_terminal: &mut Vec<FlatStreamEvent>,
    ) {
        if id_map.is_empty() && self.event_buffers.is_empty() {
            return;
        }
        match event {
            FlatStreamEvent::ToolCallStart {
                index,
                call_id,
                name,
                ..
            } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
                *call_id = restore_tool_id_for_client(id_map, call_id);
                *name = id_map.to_client_tool_name(name).to_owned();
                if gateway_ir::tool_prefers_win_forward_slash(name) {
                    self.tool_win_forward_slash.insert(*index, true);
                } else {
                    self.tool_win_forward_slash.remove(index);
                }
            }
            FlatStreamEvent::TextDelta { index, text, phase } => {
                let key = StreamBufKey::Text(*index);
                self.flush_content_except(Some(key), id_map, flushed_before_terminal);
                if let Some(p) = phase.as_ref().filter(|s| !s.trim().is_empty()) {
                    self.text_phases.entry(*index).or_insert_with(|| p.clone());
                } else if let Some(saved) = self.text_phases.get(index) {
                    *phase = Some(saved.clone());
                }
                let buf = self.event_buffers.entry(key).or_default();
                *text = Self::push_into_buf(buf, text, id_map, false, false);
            }
            FlatStreamEvent::ThinkingDelta { index, text } => {
                let key = StreamBufKey::Thinking(*index);
                self.flush_content_except(Some(key), id_map, flushed_before_terminal);
                let buf = self.event_buffers.entry(key).or_default();
                *text = Self::push_into_buf(buf, text, id_map, false, false);
            }
            FlatStreamEvent::ThinkingStart { index, .. } => {
                self.flush_content_except(
                    Some(StreamBufKey::Thinking(*index)),
                    id_map,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::TextCitation { index, .. } => {
                self.flush_content_except(
                    Some(StreamBufKey::Text(*index)),
                    id_map,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::ItemMeta { .. } => {}
            FlatStreamEvent::TextSignature { index, .. } => {
                self.flush_event_buffer(
                    StreamBufKey::Text(*index),
                    id_map,
                    None,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::ThinkingSignature { index, .. } => {
                self.flush_event_buffer(
                    StreamBufKey::Thinking(*index),
                    id_map,
                    None,
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::SearchResult { .. } | FlatStreamEvent::MediaOutput { .. } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
            }
            FlatStreamEvent::ToolCallArgsDelta {
                index,
                call_id,
                partial_json,
            } => {
                if let Some(cid) = call_id {
                    *cid = restore_tool_id_for_client(id_map, cid);
                }
                let force_win_forward = self
                    .tool_win_forward_slash
                    .get(index)
                    .copied()
                    .unwrap_or(false);
                let buf = self
                    .event_buffers
                    .entry(StreamBufKey::ToolArgs(*index))
                    .or_default();
                *partial_json =
                    Self::push_into_buf(buf, partial_json, id_map, true, force_win_forward);
            }
            FlatStreamEvent::ToolCallEnd { index, call_id } => {
                if let Some(cid) = call_id {
                    *cid = restore_tool_id_for_client(id_map, cid);
                }
                self.flush_event_buffer(
                    StreamBufKey::ToolArgs(*index),
                    id_map,
                    call_id.as_deref(),
                    flushed_before_terminal,
                );
            }
            FlatStreamEvent::SealedThinking { sealed, .. } => {
                self.flush_content_except(None, id_map, flushed_before_terminal);
                match sealed {
                    gateway_ir::SealedBlob::ResponsesEncryptedContent { summary, .. } => {
                        if id_map.has_text_rewrites() {
                            for part in summary.iter_mut() {
                                if !part.is_empty()
                                    && let std::borrow::Cow::Owned(updated) =
                                        id_map.restore_mapped_text_cow(part)
                                {
                                    *part = updated;
                                }
                            }
                        }
                    }
                    gateway_ir::SealedBlob::Opaque {
                        proto: gateway_ir::VendorProto::Anthropic,
                        payload,
                    } => {
                        restore_anthropic_opaque_tool_ids_with_seed(payload, id_map);
                        gateway_ir::restore_anthropic_opaque_tool_block(payload, id_map);
                    }
                    gateway_ir::SealedBlob::ResponsesCallbackItemAdded { item } => {
                        gateway_ir::restore_responses_local_tool_item(item, id_map);
                    }
                    gateway_ir::SealedBlob::Opaque {
                        proto: gateway_ir::VendorProto::OpenAiResponses,
                        payload,
                    } => {
                        gateway_ir::restore_responses_local_tool_item(payload, id_map);
                    }
                    _ => {}
                }
            }
            FlatStreamEvent::Stop {
                safeguard_results, ..
            } => {
                // Auto-mode approvals carry upstream-encrypted `tool_use_ids`;
                // restore them to client ids before the terminal event reaches
                // the client encoder (#4423).
                if let Some(arr) = safeguard_results.as_mut().and_then(Value::as_array_mut) {
                    restore_safeguard_results_for_client(arr, id_map);
                }
                self.flush_remaining(id_map, flushed_before_terminal);
            }
            FlatStreamEvent::Error(_) => {
                self.flush_remaining(id_map, flushed_before_terminal);
            }
            _ => {}
        }
    }

    /// Flushes any buffered trailing text/thinking/tool-args fragments (used on `Stop`, `Error`,
    /// or EOF when an upstream closes without emitting an explicit `Stop` event).
    pub fn flush_remaining(&mut self, id_map: &AttemptIdMap, out: &mut Vec<FlatStreamEvent>) {
        let keys: Vec<StreamBufKey> = self.event_buffers.keys().copied().collect();
        for key in keys {
            self.flush_event_buffer(key, id_map, None, out);
        }
        self.text_phases.clear();
        self.tool_win_forward_slash.clear();
    }

    // Content switches can close the current text/thinking block at the encoder. Tool arguments
    // may still be streaming for another index and must keep their own tail until the tool ends.
    fn flush_content_except(
        &mut self,
        continuation: Option<StreamBufKey>,
        id_map: &AttemptIdMap,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let keys: Vec<_> = self
            .event_buffers
            .keys()
            .copied()
            .filter(|key| Some(*key) != continuation && !matches!(key, StreamBufKey::ToolArgs(_)))
            .collect();
        for key in keys {
            self.flush_event_buffer(key, id_map, None, out);
        }
    }

    fn flush_event_buffer(
        &mut self,
        key: StreamBufKey,
        id_map: &AttemptIdMap,
        call_id: Option<&str>,
        out: &mut Vec<FlatStreamEvent>,
    ) {
        let force_win_forward = match key {
            StreamBufKey::ToolArgs(index) => {
                self.tool_win_forward_slash.remove(&index).unwrap_or(false)
            }
            _ => false,
        };
        let Some(mut rem) = self.event_buffers.remove(&key) else {
            return;
        };
        let tail = Self::flush_buf(
            &mut rem,
            id_map,
            matches!(key, StreamBufKey::ToolArgs(_)),
            force_win_forward,
        );
        if tail.is_empty() {
            return;
        }
        out.push(match key {
            StreamBufKey::Text(index) => FlatStreamEvent::TextDelta {
                index,
                text: tail,
                phase: self.text_phases.get(&index).cloned(),
            },
            StreamBufKey::Thinking(index) => FlatStreamEvent::ThinkingDelta { index, text: tail },
            StreamBufKey::ToolArgs(index) => FlatStreamEvent::ToolCallArgsDelta {
                index,
                call_id: call_id.map(str::to_owned),
                partial_json: tail,
            },
        });
    }

    fn unmask_fragment(ids: &AttemptIdMap, is_json_args: bool, text: &str) -> String {
        if is_json_args {
            ids.unmask_redacted_json_fragment(text)
        } else {
            ids.unmask_redacted_text(text)
        }
    }

    fn push_into_buf(
        state: &mut StreamChunkBuf,
        chunk: &str,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if chunk.is_empty() && state.is_empty() {
            return String::new();
        }

        // Stage 1: Redaction unmasking in its own `redact_buf`. Splitting off incomplete
        // trailing placeholders BEFORE unmasking ensures restored secrets are never re-scanned.
        let unmasked = if id_map.has_redactions() || !state.redact_buf.is_empty() {
            state.redact_buf.push_str(chunk);
            let redact_hold = if id_map.has_redactions() {
                find_trailing_incomplete_placeholder_start(&state.redact_buf)
                    .into_iter()
                    .chain(find_trailing_incomplete_redaction_prefix_start(
                        &state.redact_buf,
                        id_map,
                    ))
                    .min()
            } else {
                None
            };
            let ready = match redact_hold {
                Some(0) => String::new(),
                Some(pos) => {
                    let head = state.redact_buf[..pos].to_owned();
                    let tail = state.redact_buf[pos..].to_owned();
                    state.redact_buf = tail;
                    head
                }
                None => std::mem::take(&mut state.redact_buf),
            };
            if ready.is_empty() {
                String::new()
            } else {
                Self::unmask_fragment(id_map, is_json_args, &ready)
            }
        } else {
            chunk.to_owned()
        };

        // Stage 2: Virtual-path restoration in its own `vp_buf`. Splitting off incomplete
        // prefixes and unterminated cross-OS tails BEFORE restoring ensures restored client
        // paths are NEVER re-scanned or double-rewritten even when they collide with another
        // slot key in `id_map`.
        let max_vp_hold = id_map.max_virtual_path_hold_bytes();
        let vp_restored = if !is_json_args {
            state.response_paths.push(&unmasked, id_map)
        } else if max_vp_hold > 0 || !state.vp_buf.is_empty() {
            state.vp_buf.push_str(&unmasked);
            let vp_hold = if max_vp_hold > 0 {
                id_map
                    .find_trailing_incomplete_virtual_path_start(&state.vp_buf, max_vp_hold)
                    .into_iter()
                    .chain(
                        id_map
                            .find_trailing_unterminated_cross_os_virtual_path_with_prefix_and_style(
                                &state.prev_context,
                                &state.vp_buf,
                                is_json_args,
                                force_win_forward_slash,
                            ),
                    )
                    .min()
            } else {
                None
            };
            let ready = match vp_hold {
                Some(0) => String::new(),
                Some(pos) => {
                    let head = state.vp_buf[..pos].to_owned();
                    let tail = state.vp_buf[pos..].to_owned();
                    state.vp_buf = tail;
                    head
                }
                None => std::mem::take(&mut state.vp_buf),
            };
            if ready.is_empty() {
                String::new()
            } else {
                let restored = id_map.restore_virtual_paths_in_json_with_prefix_and_style(
                    &state.prev_context,
                    &ready,
                    force_win_forward_slash,
                );
                gateway_ir::advance_stream_boundary_context(
                    &mut state.prev_context,
                    &restored,
                    is_json_args,
                );
                restored
            }
        } else {
            if !unmasked.is_empty() {
                gateway_ir::advance_stream_boundary_context(
                    &mut state.prev_context,
                    &unmasked,
                    is_json_args,
                );
            }
            unmasked
        };

        // Stage 3: Git-SHA restoration strictly downstream in its own `sha_buf`.
        let sha_restored = if !id_map.has_git_shas() && state.sha_buf.is_empty() {
            vp_restored
        } else {
            state.sha_buf.push_str(&vp_restored);
            if state.sha_buf.is_empty() {
                String::new()
            } else {
                let next_is_non_hex = state
                    .vp_buf
                    .as_bytes()
                    .first()
                    .is_some_and(|b| !b.is_ascii_hexdigit());
                let sha_hold = if next_is_non_hex || !id_map.has_git_shas() {
                    None
                } else {
                    find_trailing_candidate_git_sha_start(&state.sha_buf, id_map)
                };
                let ready = match sha_hold {
                    Some(0) => String::new(),
                    Some(pos) => {
                        let head = state.sha_buf[..pos].to_owned();
                        let tail = state.sha_buf[pos..].to_owned();
                        state.sha_buf = tail;
                        head
                    }
                    None => std::mem::take(&mut state.sha_buf),
                };
                if ready.is_empty() {
                    String::new()
                } else {
                    id_map.restore_git_shas_in_text(&ready)
                }
            }
        };

        // Stage 4: Reversible brand alias restoration strictly downstream in its own `brand_buf`.
        if !id_map.has_brand_aliases() && state.brand_buf.is_empty() {
            return sha_restored;
        }
        state.brand_buf.push_str(&sha_restored);
        if state.brand_buf.is_empty() {
            return String::new();
        }
        let brand_hold = if id_map.has_brand_aliases() {
            id_map.find_trailing_incomplete_brand_alias_start(&state.brand_buf)
        } else {
            None
        };
        let ready = match brand_hold {
            Some(0) => return String::new(),
            Some(pos) => {
                let head = state.brand_buf[..pos].to_owned();
                let tail = state.brand_buf[pos..].to_owned();
                state.brand_buf = tail;
                head
            }
            None => std::mem::take(&mut state.brand_buf),
        };
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&ready)
        } else {
            id_map.restore_brand_aliases_in_text(&ready)
        }
    }

    fn flush_buf(
        state: &mut StreamChunkBuf,
        id_map: &AttemptIdMap,
        is_json_args: bool,
        force_win_forward_slash: bool,
    ) -> String {
        if state.is_empty() {
            state.prev_context.clear();
            return String::new();
        }
        let raw_redact = std::mem::take(&mut state.redact_buf);
        let mut vp_restored = String::new();
        if !raw_redact.is_empty() {
            let unmasked = Self::unmask_fragment(id_map, is_json_args, &raw_redact);
            if is_json_args {
                state.vp_buf.push_str(&unmasked);
            } else {
                vp_restored.push_str(&state.response_paths.push(&unmasked, id_map));
            }
        }
        if is_json_args {
            let raw_vp = std::mem::take(&mut state.vp_buf);
            let prev = std::mem::take(&mut state.prev_context);
            if !raw_vp.is_empty() {
                vp_restored.push_str(&id_map.restore_virtual_paths_in_json_with_prefix_and_style(
                    &prev,
                    &raw_vp,
                    force_win_forward_slash,
                ));
            }
        } else {
            vp_restored.push_str(&state.response_paths.flush(id_map));
        }
        if !vp_restored.is_empty() {
            state.sha_buf.push_str(&vp_restored);
        }
        let raw_sha = std::mem::take(&mut state.sha_buf);
        if !raw_sha.is_empty() {
            state
                .brand_buf
                .push_str(&id_map.restore_git_shas_in_text(&raw_sha));
        }
        let raw_brand = std::mem::take(&mut state.brand_buf);
        if is_json_args {
            id_map.restore_brand_aliases_in_json(&raw_brand)
        } else {
            id_map.restore_brand_aliases_in_text(&raw_brand)
        }
    }
}

/// Client-side mirror of `tool_id::rewrite_safeguard_results_in_place(.., false)` for the
/// flat-IR path: both `tool_use_ids[]` and the `status.tool_uses` keys carry upstream ids.
fn restore_safeguard_results_for_client(results: &mut [Value], id_map: &AttemptIdMap) {
    for entry in results.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        if let Some(ids) = obj.get_mut("tool_use_ids").and_then(Value::as_array_mut) {
            for id in ids.iter_mut() {
                if let Some(raw) = id.as_str() {
                    *id = Value::String(restore_tool_id_for_client(id_map, raw));
                }
            }
        }
        if let Some(tool_uses) = obj
            .get_mut("status")
            .and_then(Value::as_object_mut)
            .and_then(|st| st.get_mut("tool_uses"))
            .and_then(Value::as_object_mut)
        {
            let old = std::mem::take(tool_uses);
            for (k, v) in old {
                tool_uses.insert(restore_tool_id_for_client(id_map, &k), v);
            }
        }
    }
}

fn restore_tool_id_for_client(id_map: &AttemptIdMap, raw: &str) -> String {
    let from_table = id_map.to_client_tool_id(raw);
    if from_table != raw {
        return from_table.to_owned();
    }
    if id_map.to_upstream_tool_id(raw) != raw {
        // Already in client space (recorded client_id -> upstream_id mapping); never double-unmap.
        return raw.to_owned();
    }
    if let Some(seed) = id_map.tool_id_seed() {
        let unmapped = gateway_proto::tool_id::unmap_tool_use_id_from_account(seed, raw);
        if unmapped != raw {
            return unmapped;
        }
    }
    raw.to_owned()
}

fn restore_anthropic_opaque_tool_ids_with_seed(val: &mut serde_json::Value, id_map: &AttemptIdMap) {
    match val {
        serde_json::Value::Object(map) => {
            for key in ["id", "tool_use_id", "parent_tool_use_id"] {
                if let Some(serde_json::Value::String(s)) = map.get_mut(key) {
                    let restored = restore_tool_id_for_client(id_map, s);
                    if restored != *s {
                        *s = restored;
                    }
                }
            }
            if let Some(content) = map.get_mut("content") {
                restore_anthropic_opaque_tool_ids_with_seed(content, id_map);
            }
        }
        serde_json::Value::Array(arr) => {
            for elem in arr {
                restore_anthropic_opaque_tool_ids_with_seed(elem, id_map);
            }
        }
        _ => {}
    }
}

fn find_trailing_incomplete_redaction_prefix_start(
    text: &str,
    id_map: &AttemptIdMap,
) -> Option<usize> {
    let max_hold = id_map.max_redaction_hold_bytes();
    if text.is_empty() || max_hold == 0 {
        return None;
    }
    let min_scan = text.len().saturating_sub(max_hold.saturating_add(1));
    let mut scan_start = min_scan;
    while scan_start < text.len() && !text.is_char_boundary(scan_start) {
        scan_start += 1;
    }
    for (rel, _) in text[scan_start..].char_indices() {
        let pos = scan_start + rel;
        if id_map.is_incomplete_redaction_prefix(&text[pos..]) {
            return Some(pos);
        }
    }
    None
}

fn find_trailing_candidate_git_sha_start(text: &str, id_map: &AttemptIdMap) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut hex_len = 0usize;
    while hex_len < bytes.len() && bytes[bytes.len() - 1 - hex_len].is_ascii_hexdigit() {
        hex_len += 1;
        if hex_len > 64 {
            return None;
        }
    }
    if hex_len == 0 {
        return None;
    }
    let start = bytes.len() - hex_len;
    if id_map.is_candidate_git_sha_prefix_or_exact(&text[start..]) {
        Some(start)
    } else {
        None
    }
}

fn find_trailing_incomplete_placeholder_start(text: &str) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let min_scan = text.len().saturating_sub(MAX_PLACEHOLDER_HOLD_BYTES);
    let mut scan_start = min_scan;
    while scan_start < text.len() && !text.is_char_boundary(scan_start) {
        scan_start += 1;
    }

    for (rel, ch) in text[scan_start..].char_indices() {
        if ch == '[' {
            let pos = scan_start + rel;
            if is_incomplete_placeholder_prefix(&text[pos..]) {
                return Some(pos);
            }
        }
    }
    None
}

fn is_incomplete_placeholder_prefix(tail: &str) -> bool {
    const KIN_PREFIX: &str = "[[KIN_REDACT_";
    const BRACKET_PREFIX: &str = "[REDACTED_";

    if tail.is_empty() || tail.len() > MAX_PLACEHOLDER_HOLD_BYTES {
        return false;
    }

    // Both numbered and request-scoped tokens may split inside the closing `]]`.
    if tail.len() < KIN_PREFIX.len() && KIN_PREFIX.starts_with(tail) {
        return true;
    }
    if let Some(after_kin) = tail.strip_prefix(KIN_PREFIX) {
        if after_kin.is_empty() {
            return true;
        }
        let digits = after_kin.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 && digits <= 8 {
            let rem = &after_kin[digits..];
            if let Some(suffix) = rem.strip_prefix('_') {
                let hex = suffix.strip_suffix(']').unwrap_or(suffix);
                return hex.len() <= 32
                    && (hex.len() == suffix.len() || hex.len() == 32)
                    && hex
                        .bytes()
                        .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F'));
            }
            return rem.is_empty() || rem == "]";
        }
    }

    // Labels, counters and optional uppercase hex suffixes share this alphabet.
    if tail.len() < BRACKET_PREFIX.len() && BRACKET_PREFIX.starts_with(tail) {
        return true;
    }
    tail.strip_prefix(BRACKET_PREFIX).is_some_and(|after_red| {
        after_red
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_ir::{
        FlatBlock, FlatItem, NormalizedFlatRequest, RoutingFacts, TargetChannel, WireProtocol,
    };
    use std::sync::Arc;

    fn enabled_ctx() -> SlotContext {
        let mut ctx = SlotContext::new(TargetChannel::GeminiCrag, "slot-1");
        ctx.redaction_enabled = true;
        ctx
    }

    #[test]
    fn fail_closed_blocks_invalid_custom_regex_and_oversized_slices() {
        let bad = NativeRedactor::new(RedactorConfig {
            custom_rules: vec![CustomRedactionRule {
                label: "BAD".to_owned(),
                mode: CustomRedactionMode::Regex,
                pattern: "[unclosed(".to_owned(),
                case_insensitive: false,
            }],
            ..RedactorConfig::default()
        });

        let req = Arc::new(NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "gemini-2.5-pro",
            true,
        )));
        let mut draft = AttemptDraft::from_shared(req);
        let err = bad.sanitize(&mut draft, &enabled_ctx()).unwrap_err();
        assert!(matches!(err, SanitizeError::RedactionFailedClosed(_)));

        // Empty-matching regex MUST also fail closed
        let empty_re = NativeRedactor::new(RedactorConfig {
            custom_rules: vec![CustomRedactionRule {
                label: "EMPTY".to_owned(),
                mode: CustomRedactionMode::Regex,
                pattern: "a*".to_owned(),
                case_insensitive: false,
            }],
            ..RedactorConfig::default()
        });
        let mut draft2 = AttemptDraft::from_shared(Arc::new(NormalizedFlatRequest::new(
            RoutingFacts::new(WireProtocol::Anthropic, "gemini-2.5-pro", true),
        )));
        assert!(matches!(
            empty_re.sanitize(&mut draft2, &enabled_ctx()).unwrap_err(),
            SanitizeError::RedactionFailedClosed(_)
        ));
    }

    #[test]
    fn builtin_detectors_mask_secrets_and_pii_while_sparing_false_positives() {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiChat,
            "gemini-2.5-pro",
            true,
        ));
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        // Valid ISO 7064 mod-11 CN ID: 11010519491231002X; Valid Luhn Visa: 4532015112830366
        req.items.push(FlatItem::user_text(
            0,
            format!(
                concat!(
                    "Email: alice.dev@corp.io, Phone: +86-13800138000, ",
                    "ID: 11010519491231002X, Card: 4532-0151-1283-0366, ",
                    "Auth: Bearer super_secret_token_987654, Key: sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12, ",
                    "JWT: {jwt}\n",
                    "Keep safe: git@github.com:org/repo, icon@2x.png, user@example.com, ",
                    "UUID: 550e8400-e29b-41d4-a716-446655440000, pi=3.13800138000"
                ),
                jwt = jwt
            ),
        ));
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let redactor = NativeRedactor::default_configured();
        redactor.sanitize(&mut draft, &enabled_ctx()).unwrap();

        let FlatBlock::Text { text: masked, .. } = &draft.items()[0].block else {
            panic!("expected text");
        };

        assert!(masked.starts_with("Email: [[KIN_REDACT_0001]], Phone: [[KIN_REDACT_0002]]"));
        assert!(!masked.contains("alice.dev@corp.io"));
        assert!(!masked.contains("13800138000\n"));
        assert!(!masked.contains("+86-13800138000"));
        assert!(!masked.contains("11010519491231002X"));
        assert!(!masked.contains("4532-0151-1283-0366"));
        assert!(!masked.contains("super_secret_token_987654"));
        assert!(masked.contains("Auth: Bearer [[KIN_REDACT_"));
        assert!(!masked.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
        assert!(!masked.contains(jwt));

        // False-positive guards preserved verbatim
        assert!(masked.contains("git@github.com:org/repo"));
        assert!(masked.contains("icon@2x.png"));
        assert!(masked.contains("user@example.com"));
        assert!(masked.contains("550e8400-e29b-41d4-a716-446655440000"));
        assert!(masked.contains("pi=3.13800138000"));

        // Round-trip unmask restores 100% of original secrets!
        let restored = draft.id_map.unmask_redacted_text(masked);
        assert!(restored.contains("alice.dev@corp.io"));
        assert!(restored.contains("+86-13800138000"));
        assert!(restored.contains("11010519491231002X"));
        assert!(restored.contains("4532-0151-1283-0366"));
        assert!(restored.contains("Bearer super_secret_token_987654"));
        assert!(restored.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
        assert!(restored.contains(jwt));
    }

    #[test]
    fn numbered_and_request_scoped_placeholders_survive_replay_and_every_split() {
        let nonce = 0x0123456789abcdef0123456789abcdef;
        let label = "CUSTOM_LONG_LABEL_123456";
        for (style, numbered, scoped) in [
            (
                PlaceholderStyle::KinDoubleBracket,
                "[[KIN_REDACT_0001]]",
                "[[KIN_REDACT_0001_0123456789ABCDEF0123456789ABCDEF]]",
            ),
            (
                PlaceholderStyle::BracketLabeled,
                "[REDACTED_CUSTOM_LONG_LABEL_123456_1]",
                "[REDACTED_CUSTOM_LONG_LABEL_123456_1_0123456789ABCDEF0123456789ABCDEF]",
            ),
        ] {
            let engine = NativeRedactor::new(RedactorConfig {
                placeholder_style: style,
                words: vec!["REDACT".into()],
                literal_rules: vec![LiteralRedactionRule {
                    label: label.into(),
                    secret: "test-value".into(),
                }],
                ..Default::default()
            });
            for (redactor, expected) in [
                (engine.clone(), numbered),
                (engine.with_request_nonce(nonce), scoped),
            ] {
                let mut input = serde_json::json!(["test-value", numbered, scoped]);
                let mut ids = AttemptIdMap::new();
                redactor.redact_json_value(&mut input, &mut ids).unwrap();
                assert_eq!(input, serde_json::json!([expected, numbered, scoped]));
                assert!(!is_incomplete_placeholder_prefix(expected));
                for split in 1..expected.len() {
                    let (start, end) = expected.split_at(split);
                    assert!(is_incomplete_placeholder_prefix(start), "{start}");
                    let mut restorer = SseRedactionRestorer::new();
                    assert!(restorer.push_chunk(start, &ids).is_empty());
                    assert_eq!(restorer.push_chunk(end, &ids), "test-value");
                }
            }
        }
    }

    #[test]
    fn sse_redaction_restorer_reassembles_1_byte_and_mid_placeholder_chunk_splits() {
        let mut id_map = AttemptIdMap::new();
        id_map.record_redaction("[[KIN_REDACT_0001]]", "sk-live-secret-xyz");
        id_map.record_redaction(
            "[REDACTED_APIKEY_2]",
            "ghp_0123456789abcdef0123456789abcdef",
        );
        // Overlapping prefix placeholders (verifies longest-first sort in `unmask_redacted_text`!)
        id_map.record_redaction("TOK_1", "short_one");
        id_map.record_redaction("TOK_10", "longer_ten");
        // Slot-mapped Git SHA + virtual path (verifies 1-byte split restoration!)
        id_map.record_git_sha(
            "39004c578abcdef0123456789abcdef012345678",
            "deadbeef0123456789abcdef0123456789abcdef",
        );
        id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");

        assert_eq!(
            id_map.unmask_redacted_text("pair=TOK_10/TOK_1"),
            "pair=longer_ten/short_one"
        );

        let wire = "Keys: [[KIN_REDACT_0001]] and arr[0] plus [REDACTED_APIKEY_2] at /home/slot/workspace@deadbeef0123456789abcdef0123456789abcdef!";

        // Split every single byte (worst-case SSE fragmentation)
        let mut restorer = SseRedactionRestorer::new();
        let mut assembled = String::new();
        for ch in wire.chars() {
            let s = ch.to_string();
            assembled.push_str(&restorer.push_chunk(&s, &id_map));
        }
        assembled.push_str(&restorer.flush(&id_map));

        assert_eq!(
            assembled,
            "Keys: sk-live-secret-xyz and arr[0] plus ghp_0123456789abcdef0123456789abcdef at /Users/alice/project@39004c578abcdef0123456789abcdef012345678!"
        );

        // Regression (#41 P1-3): when BOTH 12-char short SHA AND 40-char full SHA are registered,
        // a 24-byte SSE split stopping at 16 hex digits MUST NOT prematurely replace the 12-char prefix!
        let mut sha_map = AttemptIdMap::new();
        sha_map.record_git_sha(
            "1111111111112222222222223333333333334444",
            "9d7ce23dd00ef4940cfba4978ed6137216cc8529",
        );
        sha_map.record_git_sha("111111111111", "9d7ce23dd00e");
        let mut sha_restorer = SseRedactionRestorer::new();
        let mut sha_out = String::new();
        sha_out.push_str(&sha_restorer.push_chunk("commit 9d7ce23dd00ef494", &sha_map));
        sha_out.push_str(&sha_restorer.push_chunk("0cfba4978ed6137216cc8529 ok", &sha_map));
        sha_out.push_str(&sha_restorer.flush(&sha_map));
        assert_eq!(
            sha_out,
            "commit 1111111111112222222222223333333333334444 ok"
        );
    }

    #[test]
    fn sse_restorer_emits_text_tail_before_tool_start() {
        use gateway_ir::{FlatStopReason, FlatStreamEvent::*};

        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");
        let mut restorer = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut text = TextDelta {
            index: 0,
            text: "Updated /home/slot/workspace.".into(),
            phase: Some("commentary".into()),
        };
        restorer.restore_stream_event(&mut text, &id_map, &mut flushed);
        assert!(matches!(text, TextDelta { text, .. } if text == "Updated "));
        assert!(flushed.is_empty());

        let mut tool = ToolCallStart {
            index: 1,
            call_id: "call_1".into(),
            name: "Write".into(),
            signature: None,
            is_custom: false,
            namespace: None,
        };
        restorer.restore_stream_event(&mut tool, &id_map, &mut flushed);
        assert_eq!(
            flushed,
            [TextDelta {
                index: 0,
                text: "/Users/alice/project.".into(),
                phase: Some("commentary".into()),
            }]
        );
        flushed.clear();

        for mut event in [
            ToolCallEnd {
                index: 1,
                call_id: Some("call_1".into()),
            },
            Stop {
                reason: FlatStopReason::EndTurn,
                stop_sequence: None,
                safeguard_results: None,
            },
        ] {
            restorer.restore_stream_event(&mut event, &id_map, &mut flushed);
            assert!(flushed.is_empty());
        }
        restorer.flush_remaining(&id_map, &mut flushed);
        assert!(flushed.is_empty());
    }

    #[test]
    fn sse_restorer_flushes_content_at_block_boundaries() {
        use gateway_ir::{FlatMedia, FlatStreamEvent::*, MediaKind, MediaSource, SealedBlob};

        let mut id_map = AttemptIdMap::new();
        id_map.record_redaction("[[KIN_REDACT_0001]]", "restored");
        for mut boundary in [
            TextDelta {
                index: 1,
                text: "REDACT_0001]]".into(),
                phase: None,
            },
            ThinkingStart {
                index: 0,
                item_id: None,
            },
            SealedThinking {
                index: 1,
                sealed: SealedBlob::AnthropicRedactedThinking {
                    data: "sealed".into(),
                    origin_account_id: None,
                },
            },
            SearchResult {
                index: 1,
                query: None,
                payload: serde_json::json!([]),
            },
            MediaOutput {
                index: 1,
                media: FlatMedia {
                    kind: MediaKind::Image,
                    media_type: "image/png".into(),
                    source: MediaSource::Base64 { data: "".into() },
                    detail: None,
                    filename: None,
                    context: None,
                    citations: None,
                    video_metadata: None,
                    media_resolution: None,
                    media_options: None,
                },
            },
        ] {
            let mut restorer = SseRedactionRestorer::new();
            let tail = TextDelta {
                index: 0,
                text: "[[KIN_".into(),
                phase: None,
            };
            let mut chunk = tail.clone();
            let mut flushed = Vec::new();
            restorer.restore_stream_event(&mut chunk, &id_map, &mut flushed);
            assert!(matches!(chunk, TextDelta { text, .. } if text.is_empty()));
            assert!(flushed.is_empty());
            restorer.restore_stream_event(&mut boundary, &id_map, &mut flushed);
            assert_eq!(flushed, [tail], "before {boundary:?}");
        }
    }

    #[test]
    fn sse_restorer_keeps_same_block_chunks_and_independent_tool_args() {
        use gateway_ir::{FlatStreamEvent::*, VendorProto, VendorSignature};

        let mut id_map = AttemptIdMap::new();
        id_map.record_redaction("[[KIN_REDACT_0001]]", "restored");
        id_map.record_path_mapping("/Users/alice/project", "/home/slot/workspace");
        let mut restorer = SseRedactionRestorer::new();
        let mut step = |mut event| {
            let mut flushed = Vec::new();
            restorer.restore_stream_event(&mut event, &id_map, &mut flushed);
            (event, flushed)
        };
        let text = |text: &str| TextDelta {
            index: 1,
            text: text.into(),
            phase: None,
        };
        let thinking = |text: &str| ThinkingDelta {
            index: 1,
            text: text.into(),
        };
        let args = |partial_json: &str| ToolCallArgsDelta {
            index: 0,
            call_id: Some("call_0".into()),
            partial_json: partial_json.into(),
        };
        let sig = || VendorSignature::new(VendorProto::Anthropic, None, "signature");
        let text_signature = |index| TextSignature {
            index,
            signature: sig(),
        };
        let thinking_signature = |index| ThinkingSignature {
            index,
            signature: sig(),
        };

        assert_eq!(
            step(args(r#"{"path":"/home/slot/work"#)),
            (args(r#"{"path":""#), vec![])
        );
        assert_eq!(step(text("[[KIN_")), (text(""), vec![]));
        assert!(
            step(TextCitation {
                index: 1,
                citation: serde_json::json!({})
            })
            .1
            .is_empty()
        );
        assert!(step(text_signature(2)).1.is_empty());
        assert_eq!(
            step(text("REDACT_0001]] at /home/slot/work")),
            (text("restored at "), vec![])
        );
        assert_eq!(step(text("space.")), (text(""), vec![]));
        assert_eq!(step(text_signature(1)).1, [text("/Users/alice/project.")]);

        assert_eq!(step(thinking("[[KIN_")), (thinking(""), vec![]));
        assert!(
            step(ThinkingStart {
                index: 1,
                item_id: None
            })
            .1
            .is_empty()
        );
        assert!(step(thinking_signature(2)).1.is_empty());
        assert_eq!(
            step(thinking("REDACT_0001]] at /home/slot/workspace.")),
            (thinking("restored at "), vec![])
        );
        assert_eq!(
            step(thinking_signature(1)).1,
            [thinking("/Users/alice/project.")]
        );
        assert_eq!(
            step(thinking("/home/slot/workspace.")),
            (thinking(""), vec![])
        );
        assert_eq!(
            step(text("Done")),
            (text("Done"), vec![thinking("/Users/alice/project.")])
        );
        assert_eq!(
            step(args(r#"space"}"#)),
            (args(r#"/Users/alice/project"}"#), vec![])
        );
    }

    #[test]
    fn sse_restorer_holds_exact_virtual_path_across_chunk_boundary_for_suffix_and_fallback() {
        // Both `/home/slot/app` -> `/Users/alice/my-app` and `/home/slot` -> `/Users/alice`
        let mut with_parent = AttemptIdMap::new();
        with_parent.record_path_mapping("/Users/alice/my-app", "/home/slot/app");
        with_parent.record_path_mapping("/Users/alice", "/home/slot");

        // 1. Chunk split right at `/home/slot/app` + `le/x`: holds exact prefix, then rejects
        //    `/home/slot/app` and falls back to `/home/slot` -> `/Users/alice/apple/x`.
        let mut r = SseRedactionRestorer::new();
        let mut out = String::new();
        let c1 = r.push_chunk("Check /home/slot/app", &with_parent);
        assert_eq!(c1, "Check ");
        out.push_str(&c1);
        out.push_str(&r.push_chunk("le/x", &with_parent));
        out.push_str(&r.flush(&with_parent));
        assert_eq!(out, "Check /Users/alice/apple/x");

        // 2. Without `/home/slot` fallback, `/home/slot/app` + `le/x` stays intact verbatim.
        let mut without_parent = AttemptIdMap::new();
        without_parent.record_path_mapping("/Users/alice/my-app", "/home/slot/app");
        let mut r2 = SseRedactionRestorer::new();
        let mut out2 = String::new();
        out2.push_str(&r2.push_chunk("Check /home/slot/app", &without_parent));
        out2.push_str(&r2.push_chunk("le/x", &without_parent));
        out2.push_str(&r2.flush(&without_parent));
        assert_eq!(out2, "Check /home/slot/apple/x");

        // 3. `/home/slot/app` + `/x` restores cleanly.
        let mut r3 = SseRedactionRestorer::new();
        let mut out3 = String::new();
        out3.push_str(&r3.push_chunk("/home/slot/app", &with_parent));
        out3.push_str(&r3.push_chunk("/x", &with_parent));
        out3.push_str(&r3.flush(&with_parent));
        assert_eq!(out3, "/Users/alice/my-app/x");

        // 4. `/home/slot/app` + EOF restores on flush.
        let mut r4 = SseRedactionRestorer::new();
        let mut out4 = String::new();
        assert_eq!(r4.push_chunk("/home/slot/app", &with_parent), "");
        out4.push_str(&r4.flush(&with_parent));
        assert_eq!(out4, "/Users/alice/my-app");

        // 5. `/home/slot/app` + `.` + EOF restores prose period cleanly, whereas
        //    `/home/slot/app` + `.` + `bak` rejects `/home/slot/app` and falls back to `/home/slot`.
        let mut r5 = SseRedactionRestorer::new();
        let mut out5 = String::new();
        out5.push_str(&r5.push_chunk("updated /home/slot/app", &with_parent));
        out5.push_str(&r5.push_chunk(".", &with_parent));
        out5.push_str(&r5.flush(&with_parent));
        assert_eq!(out5, "updated /Users/alice/my-app.");

        let mut r6 = SseRedactionRestorer::new();
        let mut out6 = String::new();
        out6.push_str(&r6.push_chunk("updated /home/slot/app", &with_parent));
        out6.push_str(&r6.push_chunk(".", &with_parent));
        out6.push_str(&r6.push_chunk("bak", &with_parent));
        out6.push_str(&r6.flush(&with_parent));
        assert_eq!(out6, "updated /Users/alice/app.bak");

        // 6. 1-byte SSE fragmentation of prose punctuation + sibling extensions + fallback.
        let wire = "See /home/slot/app. Also /home/slot/apple/x, /home/slot/app.bak, <cwd>/home/slot/app</cwd>, **/home/slot/app**";
        let mut r7 = SseRedactionRestorer::new();
        let mut out7 = String::new();
        for ch in wire.chars() {
            out7.push_str(&r7.push_chunk(&ch.to_string(), &with_parent));
        }
        out7.push_str(&r7.flush(&with_parent));
        assert_eq!(
            out7,
            "See /Users/alice/my-app. Also /Users/alice/apple/x, /Users/alice/app.bak, <cwd>/Users/alice/my-app</cwd>, **/Users/alice/my-app**"
        );
    }

    #[test]
    fn sse_redactor_streams_large_incomplete_json_prefix_with_bounded_hold() {
        const MAX_UNEMITTED_BYTES: usize = 16 * 1024;

        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let input = format!(r#"{{"text":"{}"#, "x".repeat(200 * 1024));
        let mut restorer = SseRedactionRestorer::new();
        let mut received = 0;
        let mut emitted = 0;
        let mut assembled = String::new();

        for chunk in input.as_bytes().chunks(4096) {
            let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
            received += chunk.len();
            let piece = restorer.push_chunk(chunk, &id_map);
            emitted += piece.len();
            assembled.push_str(&piece);
            assert!(
                received.saturating_sub(emitted) <= MAX_UNEMITTED_BYTES,
                "held {} bytes after delta, limit {MAX_UNEMITTED_BYTES}",
                received.saturating_sub(emitted)
            );
        }

        assembled.push_str(&restorer.flush(&id_map));
        assert_eq!(assembled, input);
    }

    #[test]
    fn sse_redactor_preserves_order_across_long_json_candidates() {
        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let cases = [
            (
                "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
                "values [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13] end",
            ),
            (
                "object {                                        \"a\": 1} end",
                "object {                                        \"a\": 1} end",
            ),
            (
                r#"prefix /home/techacc/中文/src["a"]"#,
                r#"prefix C:\Users\alice\中文\src["a"]"#,
            ),
            (
                r#"{{"path":"/home/techacc/中文"}}"#,
                r#"{{"path":"C:\\Users\\alice\\中文"}}"#,
            ),
        ];

        for (input, expected) in cases {
            let mut restorer = SseRedactionRestorer::new();
            let mut output = restorer.push_chunk(input, &id_map);
            output.push_str(&restorer.flush(&id_map));
            assert_eq!(output, expected, "input {input:?}");
        }
    }

    #[test]
    fn sse_redactor_bounds_long_number_arrays_and_whitespace() {
        const MAX_UNEMITTED_BYTES: usize = 16 * 1024;

        let mut id_map = AttemptIdMap::new();
        id_map.record_path_mapping(r"C:\Users\alice\中文", "/home/techacc/中文");
        let mut numbers = String::from("values [");
        for index in 0..40_000 {
            if index > 0 {
                numbers.push_str(", ");
            }
            numbers.push_str(&index.to_string());
        }
        numbers.push_str("] end");
        let whitespace = format!("object {{{}\"a\": 1}} end", " ".repeat(200 * 1024));

        for input in [numbers, whitespace] {
            let mut restorer = SseRedactionRestorer::new();
            let mut received = 0;
            let mut emitted = 0;
            let mut assembled = String::new();
            for chunk in input.as_bytes().chunks(4096) {
                let chunk = std::str::from_utf8(chunk).expect("test chunks stay UTF-8");
                received += chunk.len();
                let piece = restorer.push_chunk(chunk, &id_map);
                emitted += piece.len();
                assembled.push_str(&piece);
                assert!(
                    received.saturating_sub(emitted) <= MAX_UNEMITTED_BYTES,
                    "held {} bytes after delta, limit {MAX_UNEMITTED_BYTES}",
                    received.saturating_sub(emitted)
                );
            }
            assembled.push_str(&restorer.flush(&id_map));
            assert_eq!(assembled, input);
        }
    }

    #[test]
    fn sse_redactor_without_mapping_passes_each_delta_immediately() {
        let id_map = AttemptIdMap::default();
        let mut restorer = SseRedactionRestorer::new();
        for chunk in [r#"{"path":"/tmp/part"#, r#"ial"}"#, " tail"] {
            assert_eq!(restorer.push_chunk(chunk, &id_map), chunk);
        }
        assert!(restorer.flush(&id_map).is_empty());
    }

    #[test]
    fn p2_json_value_redaction_roundtrip_and_fail_closed() {
        let mut id_map = AttemptIdMap::new();
        let mut val = serde_json::json!({
            "query": "Contact alice@secret-corp.io about sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12",
            "nested": ["Bearer topsecret_token_value_12345"]
        });
        assert!(matches!(
            NativeRedactor::unconfigured()
                .redact_json_value(&mut val, &mut id_map)
                .unwrap_err(),
            SanitizeError::RedactionFailedClosed(_)
        ));
        let redactor = NativeRedactor::default_configured();
        redactor.redact_json_value(&mut val, &mut id_map).unwrap();
        let s = serde_json::to_string(&val).unwrap();
        assert!(!s.contains("alice@secret-corp.io"));
        assert!(!s.contains("sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"));
        assert!(!s.contains("topsecret_token_value_12345"));
        assert!(s.contains("[[KIN_REDACT_"));

        NativeRedactor::restore_json_value(&mut val, &id_map);
        assert_eq!(
            val["query"],
            "Contact alice@secret-corp.io about sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12"
        );
        assert_eq!(val["nested"][0], "Bearer topsecret_token_value_12345");

        let redactor = NativeRedactor::new(RedactorConfig {
            words: vec!["Public".into()],
            allow: vec!["PUBLIC".into()],
            ..Default::default()
        });
        let args = r#"{ "value" : "Public" }"#;
        let mut counter = 1;
        let masked = redactor.mask_json_args_slice(args, &mut id_map, &mut counter);
        assert_eq!(masked, args);
    }
    #[test]
    fn stop_safeguard_results_tool_ids_restore_for_client() {
        // #4423: Auto-mode approvals carry upstream-rewritten tool_use_ids;
        // the terminal Stop must restore them to client ids before the client
        // encoder renders the message_delta.
        let mut id_map = gateway_ir::AttemptIdMap::default();
        id_map.record_tool_id("toolu_CLIENT_1", "toolu_UPSTREAM_1");
        let mut restorer = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut ev = gateway_ir::FlatStreamEvent::Stop {
            reason: gateway_ir::FlatStopReason::ToolUse,
            stop_sequence: None,
            safeguard_results: Some(serde_json::json!([
                {
                    "tool_use_ids": ["toolu_UPSTREAM_1"],
                    "status": { "tool_uses": { "toolu_UPSTREAM_1": { "verdict": "approved" } } }
                }
            ])),
        };
        restorer.restore_stream_event(&mut ev, &id_map, &mut flushed);
        match ev {
            gateway_ir::FlatStreamEvent::Stop {
                safeguard_results: Some(sg),
                ..
            } => {
                assert_eq!(sg[0]["tool_use_ids"][0], "toolu_CLIENT_1");
                assert!(sg[0]["status"]["tool_uses"]["toolu_CLIENT_1"].is_object());
                assert!(
                    sg[0]["status"]["tool_uses"]
                        .get("toolu_UPSTREAM_1")
                        .is_none()
                );
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn would_redact_fails_closed_like_sanitize() {
        // Review 2.2: uninitialized, misconfigured, or oversized — all `true`, the text stays.
        let unconfigured = NativeRedactor::unconfigured();
        assert!(unconfigured.would_redact("普通中文"));
        let broken = NativeRedactor::new(RedactorConfig {
            custom_rules: vec![CustomRedactionRule {
                label: "BAD".to_owned(),
                mode: CustomRedactionMode::Regex,
                pattern: "[unclosed(".to_owned(),
                case_insensitive: false,
            }],
            ..RedactorConfig::default()
        });
        assert!(broken.would_redact("普通中文"));
        let small = NativeRedactor::new(RedactorConfig {
            max_slice_bytes: 8,
            ..RedactorConfig::default()
        });
        assert!(small.would_redact("超过八个字节的普通中文文本"));
        // 8 bytes: exactly at the limit, and nothing to mask in it.
        assert!(!small.would_redact("12345678"));
        // A configured redactor with no detectors at all masks nothing.
        let empty = NativeRedactor::new(RedactorConfig {
            secrets: false,
            personal: false,
            ..RedactorConfig::default()
        });
        assert!(!empty.would_redact("普通中文"));
    }

    #[test]
    fn would_redact_mirrors_sanitize_hits_and_ignores_allowlist_and_placeholders() {
        let redactor = NativeRedactor::new(RedactorConfig {
            allowlist: vec!["AKIAIOSFODNN7EXAMPLE".to_owned()],
            ..RedactorConfig::default()
        });
        // Built-in secret detector (same shapes `sanitize` masks).
        assert!(redactor.would_redact("混合中文 Key: sk-proj-AbCdEfGhIjKlMnOpQrStUvWx12 请翻译"));
        assert!(redactor.would_redact("Email: alice.dev@corp.io, Phone: +86-13800138000"));
        // Allowlisted text is not sensitive here, exactly as in `sanitize`; the same shape
        // without the allowlist entry is.
        assert!(!redactor.would_redact("AKIAIOSFODNN7EXAMPLE is allowed"));
        let strict = NativeRedactor::default_configured();
        assert!(strict.would_redact("AKIAIOSFODNN7EXAMPLE is not allowed"));
        // Existing placeholders are not re-flagged.
        assert!(!redactor.would_redact("已脱敏 [[KIN_REDACT_0001]] 之后"));
        // Plain text: nothing to mask.
        assert!(!redactor.would_redact("普通中文文本 nothing special"));
        assert!(!redactor.would_redact(""));
    }
}
