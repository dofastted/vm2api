//! Persona usage hiding and streaming response masking
//! (`src/lib/identity/crs-persona-usage.mjs`).

use crate::body_prep::{is_wrapped_system_reminder, strip_billing_lines_from_text};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};

const BILLING_LINE_PREFIX: &str = "x-anthropic-billing-header:";
const MAX_STREAM_MASK_HOLD: usize = 65_536;

/// Token hiding configuration for client-facing usage adjustments.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PersonaHideConfig {
    pub official: u64,
    pub uncached: u64,
    pub cache_hide: u64,
    pub overlay: u64,
    pub tools: u64,
    pub wipe_cache: bool,
    pub input_hide: u64,
    /// `"5m"` or `"1h"` (default `"1h"`).
    pub cache_ttl: String,
}

impl PersonaHideConfig {
    pub fn from_total(total: u64) -> Self {
        Self {
            official: total,
            uncached: total,
            input_hide: total,
            cache_ttl: "1h".to_owned(),
            ..Default::default()
        }
    }

    pub fn is_active(&self) -> bool {
        self.official > 0
            || self.overlay > 0
            || self.tools > 0
            || self.wipe_cache
            || self.input_hide > 0
            || self.cache_hide > 0
    }
}

fn value_u64(v: Option<&Value>) -> u64 {
    v.and_then(Value::as_u64).unwrap_or(0)
}

fn wipe_official_cache(usage: &mut serde_json::Map<String, Value>) {
    for key in [
        "cache_read_input_tokens",
        "cache_read_tokens",
        "cache_creation_input_tokens",
        "cache_creation_tokens",
    ] {
        if usage.get(key).is_some_and(|v| !v.is_null()) {
            usage.insert(key.to_owned(), Value::from(0u64));
        }
    }
    if let Some(cc) = usage
        .get_mut("cache_creation")
        .and_then(Value::as_object_mut)
    {
        for key in ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"] {
            if cc.get(key).is_some_and(|v| !v.is_null()) {
                cc.insert(key.to_owned(), Value::from(0u64));
            }
        }
    }
}

fn deduct_cache_tokens(
    usage: &mut serde_json::Map<String, Value>,
    mut rem: u64,
    cache_ttl: &str,
) -> u64 {
    let read_key = if usage
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
    {
        Some("cache_read_input_tokens")
    } else if usage.get("cache_read_tokens").is_some_and(|v| !v.is_null()) {
        Some("cache_read_tokens")
    } else {
        None
    };
    if let Some(rk) = read_key {
        let cur = value_u64(usage.get(rk));
        if rem > 0 && cur > 0 {
            let take = cur.min(rem);
            usage.insert(rk.to_owned(), Value::from(cur - take));
            if rk == "cache_read_input_tokens"
                && usage.get("cache_read_tokens").is_some_and(|v| !v.is_null())
            {
                let alt = value_u64(usage.get("cache_read_tokens"));
                usage.insert(
                    "cache_read_tokens".to_owned(),
                    Value::from(alt.saturating_sub(take)),
                );
            }
            rem -= take;
        }
    }

    let create_key = if usage
        .get("cache_creation_input_tokens")
        .is_some_and(|v| !v.is_null())
    {
        Some("cache_creation_input_tokens")
    } else if usage
        .get("cache_creation_tokens")
        .is_some_and(|v| !v.is_null())
    {
        Some("cache_creation_tokens")
    } else {
        None
    };
    if let Some(ck) = create_key {
        let cur = value_u64(usage.get(ck));
        if rem > 0 && cur > 0 {
            let take = cur.min(rem);
            usage.insert(ck.to_owned(), Value::from(cur - take));
            if ck == "cache_creation_input_tokens"
                && usage
                    .get("cache_creation_tokens")
                    .is_some_and(|v| !v.is_null())
            {
                let alt = value_u64(usage.get("cache_creation_tokens"));
                usage.insert(
                    "cache_creation_tokens".to_owned(),
                    Value::from(alt.saturating_sub(take)),
                );
            }
            if let Some(cc) = usage
                .get_mut("cache_creation")
                .and_then(Value::as_object_mut)
            {
                let mut split_rem = take;
                let keys = if cache_ttl == "5m" {
                    ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"]
                } else {
                    ["ephemeral_1h_input_tokens", "ephemeral_5m_input_tokens"]
                };
                for k in keys {
                    if split_rem == 0 {
                        break;
                    }
                    let c = value_u64(cc.get(k));
                    if c > 0 {
                        let t = c.min(split_rem);
                        cc.insert(k.to_owned(), Value::from(c - t));
                        split_rem -= t;
                    }
                }
            }
            rem -= take;
        }
    }
    rem
}

/// Apply persona usage hiding in-place to a usage JSON object.
pub fn hide_persona_usage_in_place(usage: &mut Value, cfg: &PersonaHideConfig) -> bool {
    if !cfg.is_active() {
        return false;
    }
    let Some(obj) = usage.as_object_mut() else {
        return false;
    };
    let input_key = if obj.get("input_tokens").is_some_and(|v| !v.is_null()) {
        "input_tokens"
    } else if obj.get("prompt_tokens").is_some_and(|v| !v.is_null()) {
        "prompt_tokens"
    } else {
        "input_tokens"
    };
    if cfg.wipe_cache {
        wipe_official_cache(obj);
    }
    let has_upstream_cache = value_u64(
        obj.get("cache_read_input_tokens")
            .or_else(|| obj.get("cache_read_tokens")),
    ) > 0
        || value_u64(
            obj.get("cache_creation_input_tokens")
                .or_else(|| obj.get("cache_creation_tokens")),
        ) > 0;
    let mut total_input_hide = cfg.input_hide;
    if cfg.cache_hide > 0 && !cfg.wipe_cache {
        if has_upstream_cache {
            let ttl = if cfg.cache_ttl.is_empty() {
                "1h"
            } else {
                cfg.cache_ttl.as_str()
            };
            total_input_hide += deduct_cache_tokens(obj, cfg.cache_hide, ttl);
        } else {
            total_input_hide += cfg.cache_hide;
        }
    }
    if total_input_hide > 0 {
        let cur = value_u64(obj.get(input_key));
        let take = cur.min(total_input_hide);
        if take > 0 {
            obj.insert(input_key.to_owned(), Value::from(cur - take));
            if input_key == "input_tokens" && obj.get("prompt_tokens").is_some_and(|v| !v.is_null())
            {
                let p = value_u64(obj.get("prompt_tokens"));
                obj.insert(
                    "prompt_tokens".to_owned(),
                    Value::from(p.saturating_sub(take)),
                );
            }
        }
    }
    if obj.get("total_tokens").is_some_and(|v| !v.is_null()) {
        let inp = obj
            .get("input_tokens")
            .or_else(|| obj.get("prompt_tokens"))
            .and_then(Value::as_u64);
        let outp = obj
            .get("output_tokens")
            .or_else(|| obj.get("completion_tokens"))
            .and_then(Value::as_u64);
        if let (Some(i), Some(o)) = (inp, outp) {
            obj.insert("total_tokens".to_owned(), Value::from(i + o));
        }
    }
    true
}

/// Apply persona usage hiding in-place to an SSE event (`message_start` or `message_delta`).
pub fn hide_persona_usage_in_event(event: &mut Value, cfg: &PersonaHideConfig) -> bool {
    if !cfg.is_active() {
        return false;
    }
    let Some(obj) = event.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    if let Some(usage) = obj.get_mut("usage") {
        changed |= hide_persona_usage_in_place(usage, cfg);
    }
    if let Some(usage) = obj
        .get_mut("message")
        .and_then(Value::as_object_mut)
        .and_then(|m| m.get_mut("usage"))
    {
        changed |= hide_persona_usage_in_place(usage, cfg);
    }
    changed
}

/// Streaming response mask configuration (longest-first targets + optional billing-line stripping).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PersonaResponseMaskConfig {
    pub targets: Vec<String>,
    first_chars: BTreeSet<char>,
    pub include_billing_regex: bool,
    pub zero_replacement: String,
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    (0..=(h.len() - n.len())).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

fn unwrap_reminder_inner(text: &str) -> String {
    let trimmed = text.trim();
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let rest = if trimmed
        .as_bytes()
        .get(..OPEN.len())
        .is_some_and(|b| b.eq_ignore_ascii_case(OPEN.as_bytes()))
    {
        &trimmed[OPEN.len()..]
    } else {
        trimmed
    };
    let rest = if rest.len() >= CLOSE.len()
        && rest.as_bytes()[rest.len() - CLOSE.len()..].eq_ignore_ascii_case(CLOSE.as_bytes())
    {
        &rest[..rest.len() - CLOSE.len()]
    } else {
        rest
    };
    rest.trim().to_owned()
}

fn extract_text_list(val: Option<&Value>) -> Vec<String> {
    let Some(v) = val else {
        return Vec::new();
    };
    match v {
        Value::String(s) if !s.trim().is_empty() => vec![s.clone()],
        Value::Array(arr) => arr
            .iter()
            .filter_map(|item| match item {
                Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
                Value::Object(obj) => obj
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|t| !t.trim().is_empty())
                    .map(str::to_owned),
                _ => None,
            })
            .collect(),
        Value::Object(obj) => obj
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .map(|t| vec![t.to_owned()])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn extract_parked_reminders_from_messages(messages: Option<&Value>) -> Vec<String> {
    let Some(arr) = messages.and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(first_user) = arr
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return Vec::new();
    };
    let raw = match first_user.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("text").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    if raw.is_empty() {
        return Vec::new();
    }
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel_open) = find_ascii_case_insensitive(&raw[pos..], OPEN) {
        let start = pos + rel_open;
        let after_open = start + OPEN.len();
        let Some(rel_close) = find_ascii_case_insensitive(&raw[after_open..], CLOSE) else {
            break;
        };
        let end = after_open + rel_close + CLOSE.len();
        let block = raw[start..end].trim();
        if !block.is_empty() {
            out.push(block.to_owned());
        }
        pos = end;
    }
    out
}

fn build_caller_relocated_known_set(before: &Value) -> HashSet<String> {
    let mut known = HashSet::new();
    let mut add_text = |value: &str| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return;
        }
        known.insert(trimmed.to_owned());
        let stripped = strip_billing_lines_from_text(trimmed);
        let stripped_trimmed = stripped.trim();
        if !stripped_trimmed.is_empty() {
            known.insert(stripped_trimmed.to_owned());
        }
        let inner = unwrap_reminder_inner(if stripped_trimmed.is_empty() {
            trimmed
        } else {
            stripped_trimmed
        });
        if !inner.is_empty() {
            known.insert(inner);
        }
    };
    for t in extract_text_list(before.get("system")) {
        add_text(&t);
    }
    if let Some(msgs) = before.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if role == "system" || role == "developer" {
                for t in extract_text_list(msg.get("content")) {
                    add_text(&t);
                }
            }
        }
    }
    known
}

/// Extract truly gateway-injected `<system-reminder>` blocks from `after.messages[firstUser]`,
/// explicitly excluding both pre-existing reminders and caller-migrated `<system-reminder>` blocks
/// relocated from `before.system` or `before.messages[].role == "system" | "developer"` (`#3057`).
pub fn extract_injected_parked_reminders(before: Option<&Value>, after: &Value) -> Vec<String> {
    let after_reminders = extract_parked_reminders_from_messages(after.get("messages"));
    if after_reminders.is_empty() {
        return Vec::new();
    }
    let before_reminders: HashSet<String> = before
        .map(|b| {
            extract_parked_reminders_from_messages(b.get("messages"))
                .into_iter()
                .collect()
        })
        .unwrap_or_default();
    let caller_known = before
        .map(build_caller_relocated_known_set)
        .unwrap_or_default();
    let mut caller_known_sorted: Vec<&str> = caller_known.iter().map(String::as_str).collect();
    caller_known_sorted.sort_by_key(|b| std::cmp::Reverse(b.len()));

    let mut injected = Vec::new();
    for reminder in after_reminders {
        if before_reminders.contains(&reminder) {
            continue;
        }
        let inner = unwrap_reminder_inner(&reminder);
        if inner.is_empty() {
            continue;
        }
        if caller_known.contains(&reminder) || caller_known.contains(&inner) {
            continue;
        }
        if !caller_known_sorted.is_empty() {
            let mut rest = inner.clone();
            for known in &caller_known_sorted {
                if !known.is_empty() && rest.contains(known) {
                    rest = rest.replace(known, "");
                }
            }
            if rest.trim().is_empty() {
                continue;
            }
        }
        injected.push(reminder);
    }
    injected
}

impl PersonaResponseMaskConfig {
    pub fn build(
        injected_texts: &[String],
        caller_texts: &HashSet<String>,
        zero_replacement: impl Into<String>,
        include_billing_regex: bool,
    ) -> Option<Self> {
        // Normalize caller texts (including unwrapped `<system-reminder>` inner text and
        // billing-stripped variants) so caller-migrated `<system-reminder>` blocks are NEVER masked.
        let mut caller_normalized: HashSet<String> = HashSet::with_capacity(caller_texts.len() * 2);
        for c in caller_texts {
            let ct = c.trim();
            if ct.is_empty() {
                continue;
            }
            caller_normalized.insert(ct.to_owned());
            let stripped = strip_billing_lines_from_text(ct);
            let st = stripped.trim();
            if !st.is_empty() {
                caller_normalized.insert(st.to_owned());
            }
            let inner = unwrap_reminder_inner(if st.is_empty() { ct } else { st });
            if !inner.is_empty() {
                caller_normalized.insert(inner);
            }
        }
        let is_caller_text = |s: &str| -> bool {
            if caller_normalized.contains(s) {
                return true;
            }
            if is_wrapped_system_reminder(s) {
                let inner = unwrap_reminder_inner(s);
                if !inner.is_empty() && caller_normalized.contains(&inner) {
                    return true;
                }
            }
            false
        };

        let mut target_set: HashSet<String> = HashSet::new();
        for item in injected_texts {
            let raw = item.trim();
            if raw.is_empty()
                || raw == "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"
                || is_blank_identity_slot(raw)
            {
                continue;
            }
            if is_caller_text(raw) {
                continue;
            }
            if raw.chars().count() >= 12 {
                target_set.insert(raw.to_owned());
            }
            for para in raw.split("\n\n") {
                let p = para.trim();
                if p.chars().count() >= 60 && !is_caller_text(p) {
                    target_set.insert(p.to_owned());
                }
            }
        }
        let mut targets: Vec<String> = target_set.into_iter().collect();
        targets.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        if targets.is_empty() && !include_billing_regex {
            return None;
        }
        let mut first_chars = BTreeSet::new();
        for t in &targets {
            if let Some(ch) = t.chars().next() {
                first_chars.insert(ch);
            }
        }
        if include_billing_regex {
            first_chars.insert('x');
            first_chars.insert('X');
        }
        Some(Self {
            targets,
            first_chars,
            include_billing_regex,
            zero_replacement: zero_replacement.into(),
        })
    }
}

fn is_blank_identity_slot(text: &str) -> bool {
    text.chars().all(|c| {
        c.is_whitespace() || matches!(c, '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}')
    })
}

enum MatchResult {
    Prefix,
    Match(usize),
}

fn billing_prefix_match(slice: &str, final_flush: bool) -> Option<MatchResult> {
    let lower = slice.to_ascii_lowercase();
    if BILLING_LINE_PREFIX.starts_with(&lower) {
        return if final_flush {
            None
        } else {
            Some(MatchResult::Prefix)
        };
    }
    if !lower.starts_with(BILLING_LINE_PREFIX) {
        return None;
    }
    if let Some(nl) = slice.find('\n') {
        return Some(MatchResult::Match(nl));
    }
    if final_flush {
        Some(MatchResult::Match(slice.len()))
    } else {
        Some(MatchResult::Prefix)
    }
}

fn match_target_at(
    buf: &str,
    byte_idx: usize,
    cfg: &PersonaResponseMaskConfig,
    final_flush: bool,
) -> Option<MatchResult> {
    let slice = &buf[byte_idx..];
    if cfg.include_billing_regex {
        if let Some(b) = billing_prefix_match(slice, final_flush) {
            return Some(b);
        }
    }
    let mut best_len = 0usize;
    let mut has_prefix = false;
    for t in &cfg.targets {
        if slice.len() >= t.len() {
            if slice.starts_with(t.as_str()) && t.len() > best_len {
                best_len = t.len();
            }
        } else if !final_flush && t.starts_with(slice) {
            has_prefix = true;
        }
    }
    if best_len > 0 {
        if !final_flush {
            for t in &cfg.targets {
                if t.len() > best_len && t.starts_with(slice) {
                    return Some(MatchResult::Prefix);
                }
            }
        }
        return Some(MatchResult::Match(best_len));
    }
    if has_prefix {
        return Some(MatchResult::Prefix);
    }
    None
}

/// Incremental UTF-8-safe text stream masker matching `createPersonaResponseTextStreamMasker`.
#[derive(Clone, Debug)]
pub struct PersonaTextStreamMasker {
    cfg: PersonaResponseMaskConfig,
    buffer: String,
    just_replaced: bool,
}

impl PersonaTextStreamMasker {
    pub fn new(cfg: PersonaResponseMaskConfig) -> Self {
        Self {
            cfg,
            buffer: String::new(),
            just_replaced: false,
        }
    }

    pub fn push(&mut self, chunk: &str) -> String {
        if chunk.is_empty() {
            return String::new();
        }
        self.buffer.push_str(chunk);
        self.scan(false)
    }

    pub fn flush(&mut self) -> String {
        let out = self.scan(true);
        self.buffer.clear();
        self.just_replaced = false;
        out
    }

    fn scan(&mut self, final_flush: bool) -> String {
        let mut out = String::new();
        let buf = std::mem::take(&mut self.buffer);
        let mut pos = 0usize;

        while pos < buf.len() {
            if self.just_replaced {
                let mut ws_end = pos;
                for (rel, ch) in buf[pos..].char_indices() {
                    if ch.is_whitespace() {
                        ws_end = pos + rel + ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if ws_end == buf.len() {
                    if !final_flush {
                        break;
                    }
                    out.push_str(&buf[pos..]);
                    pos = buf.len();
                    self.just_replaced = false;
                    break;
                }
                match match_target_at(&buf, ws_end, &self.cfg, final_flush) {
                    Some(MatchResult::Prefix) => break,
                    Some(MatchResult::Match(len)) => {
                        pos = ws_end + len;
                        continue;
                    }
                    None => {
                        out.push_str(&buf[pos..ws_end]);
                        pos = ws_end;
                        self.just_replaced = false;
                        continue;
                    }
                }
            }

            let mut found_match: Option<(usize, usize)> = None;
            let mut found_prefix_at: Option<usize> = None;

            for (rel, ch) in buf[pos..].char_indices() {
                if !self.cfg.first_chars.contains(&ch) {
                    continue;
                }
                let abs = pos + rel;
                match match_target_at(&buf, abs, &self.cfg, final_flush) {
                    Some(MatchResult::Prefix) => {
                        found_prefix_at = Some(abs);
                        break;
                    }
                    Some(MatchResult::Match(len)) => {
                        found_match = Some((abs, len));
                        break;
                    }
                    None => {}
                }
            }

            if let Some((idx, len)) = found_match {
                out.push_str(&buf[pos..idx]);
                out.push_str(&self.cfg.zero_replacement);
                pos = idx + len;
                self.just_replaced = true;
                continue;
            }

            if let Some(prefix_idx) = found_prefix_at {
                out.push_str(&buf[pos..prefix_idx]);
                pos = prefix_idx;
                break;
            }

            out.push_str(&buf[pos..]);
            pos = buf.len();
        }

        let mut remaining = buf[pos..].to_owned();
        if !final_flush && remaining.len() > MAX_STREAM_MASK_HOLD {
            let mut cut = remaining.len() - MAX_STREAM_MASK_HOLD;
            while cut < remaining.len() && !remaining.is_char_boundary(cut) {
                cut += 1;
            }
            out.push_str(&remaining[..cut]);
            remaining = remaining[cut..].to_owned();
            self.just_replaced = false;
        }
        self.buffer = remaining;
        out
    }
}

pub fn mask_persona_response_text(text: &str, cfg: &PersonaResponseMaskConfig) -> (String, bool) {
    if text.is_empty() {
        return (String::new(), false);
    }
    let mut masker = PersonaTextStreamMasker::new(cfg.clone());
    let mut masked = masker.push(text);
    masked.push_str(&masker.flush());
    let changed = masked != text;
    (masked, changed)
}
