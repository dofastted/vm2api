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
    /// Gemini implicit prefix hits are reads. Writes never pay for the injected prefix.
    pub cache_read_only: bool,
    pub overlay: u64,
    pub tools: u64,
    pub wipe_cache: bool,
    pub input_hide: u64,
    pub min_input_tokens: u64,
    /// `"5m"` or `"1h"` (default `"1h"`).
    pub cache_ttl: String,
}

impl PersonaHideConfig {
    /// None denotes a cold turn, so the estimate comes out of uncached input.
    pub fn cached_deduction(&self, read: u64, written: u64) -> Option<u64> {
        if self.cache_read_only {
            return (read > 0).then_some(self.cache_hide.min(read));
        }
        (read > 0 || written > 0).then_some(self.cache_hide)
    }

    #[cfg(test)]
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
    let read_cache_sum = |m: &serde_json::Map<String, Value>| -> u64 {
        value_u64(
            m.get("cache_read_input_tokens")
                .or_else(|| m.get("cache_read_tokens")),
        )
        .saturating_add(value_u64(
            m.get("cache_creation_input_tokens")
                .or_else(|| m.get("cache_creation_tokens")),
        ))
    };
    let prev_cache = read_cache_sum(obj);
    let prev_inp = obj
        .get("input_tokens")
        .or_else(|| obj.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let prev_out = obj
        .get("output_tokens")
        .or_else(|| obj.get("completion_tokens"))
        .and_then(Value::as_u64);
    let prev_total = obj.get("total_tokens").and_then(Value::as_u64);

    if cfg.wipe_cache {
        wipe_official_cache(obj);
    }
    let read = value_u64(
        obj.get("cache_read_input_tokens")
            .or_else(|| obj.get("cache_read_tokens")),
    );
    let written = value_u64(
        obj.get("cache_creation_input_tokens")
            .or_else(|| obj.get("cache_creation_tokens")),
    );
    let mut total_input_hide = cfg.input_hide;
    if cfg.cache_hide > 0 && !cfg.wipe_cache {
        if let Some(amount) = cfg.cached_deduction(read, written) {
            let ttl = if cfg.cache_ttl.is_empty() {
                "1h"
            } else {
                cfg.cache_ttl.as_str()
            };
            // Cached injected blocks were accounted in cache buckets; never overflow
            // estimation overshoot remainder into caller's uncached `input_tokens`.
            let _ = deduct_cache_tokens(obj, amount, ttl);
        } else {
            total_input_hide += cfg.cache_hide;
        }
    }
    let mut input_taken = 0u64;
    if total_input_hide > 0 {
        let cur = value_u64(obj.get(input_key));
        let floor = if cfg.min_input_tokens > 0 {
            cur.min(cfg.min_input_tokens)
        } else {
            0
        };
        let take = cur.saturating_sub(floor).min(total_input_hide);
        if take > 0 {
            input_taken = take;
            obj.insert(input_key.to_owned(), Value::from(cur - take));
            if input_key == "input_tokens" && obj.get("prompt_tokens").is_some_and(|v| !v.is_null())
            {
                let p = value_u64(obj.get("prompt_tokens"));
                obj.insert(
                    "prompt_tokens".to_owned(),
                    Value::from(p.saturating_sub(take).max(floor)),
                );
            }
        }
    }
    let cache_removed = prev_cache.saturating_sub(read_cache_sum(obj));
    if let Some(prev_tot) = prev_total {
        let inp = obj
            .get("input_tokens")
            .or_else(|| obj.get("prompt_tokens"))
            .and_then(Value::as_u64);
        let outp = obj
            .get("output_tokens")
            .or_else(|| obj.get("completion_tokens"))
            .and_then(Value::as_u64);
        if let (Some(i), Some(o), Some(pi), Some(po)) = (inp, outp, prev_inp, prev_out) {
            let extra = prev_tot.saturating_sub(pi.saturating_add(po));
            let new_tot = if extra > 0 {
                i.saturating_add(o)
                    .saturating_add(extra.saturating_sub(cache_removed))
            } else {
                i.saturating_add(o)
            };
            obj.insert("total_tokens".to_owned(), Value::from(new_tot));
        } else {
            let removed = input_taken.saturating_add(cache_removed);
            if removed > 0 {
                obj.insert(
                    "total_tokens".to_owned(),
                    Value::from(prev_tot.saturating_sub(removed)),
                );
            }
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

fn match_reminder_open_tag(s: &str) -> Option<(usize, Option<&str>)> {
    const PREFIX: &str = "<system-reminder";
    if s.len() <= PREFIX.len()
        || !s.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let after = &s[PREFIX.len()..];
    let ws_trimmed = after.trim_start_matches([' ', '\t', '\n', '\r']);
    if let Some(rest) = ws_trimmed.strip_prefix('>') {
        return Some((s.len() - rest.len(), None));
    }
    if ws_trimmed.len() == after.len() {
        return None;
    }
    if ws_trimmed.len() < 4 || !ws_trimmed.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
        return None;
    }
    let after_id = &ws_trimmed[4..];
    let hex_len = after_id
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if !(4..=64).contains(&hex_len) {
        return None;
    }
    let hex_id = &after_id[..hex_len];
    let after_quote = after_id[hex_len..]
        .strip_prefix('"')?
        .trim_start_matches([' ', '\t', '\n', '\r']);
    let rest = after_quote.strip_prefix('>')?;
    Some((s.len() - rest.len(), Some(hex_id)))
}

fn match_reminder_close_tag(s: &str) -> Option<(usize, Option<&str>)> {
    const PREFIX: &str = "</system-reminder";
    if s.len() <= PREFIX.len()
        || !s.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let after = &s[PREFIX.len()..];
    let ws_trimmed = after.trim_start_matches([' ', '\t', '\n', '\r']);
    if let Some(rest) = ws_trimmed.strip_prefix('>') {
        return Some((s.len() - rest.len(), None));
    }
    if ws_trimmed.len() == after.len() {
        return None;
    }
    if ws_trimmed.len() < 4 || !ws_trimmed.as_bytes()[..4].eq_ignore_ascii_case(b"id=\"") {
        return None;
    }
    let after_id = &ws_trimmed[4..];
    let hex_len = after_id
        .bytes()
        .take_while(|b| b.is_ascii_hexdigit())
        .count();
    if !(4..=64).contains(&hex_len) {
        return None;
    }
    let hex_id = &after_id[..hex_len];
    let after_quote = after_id[hex_len..]
        .strip_prefix('"')?
        .trim_start_matches([' ', '\t', '\n', '\r']);
    let rest = after_quote.strip_prefix('>')?;
    Some((s.len() - rest.len(), Some(hex_id)))
}

fn find_reminder_close_tag(s: &str, expected_id: Option<&str>) -> Option<(usize, usize)> {
    const CLOSE_PREFIX: &str = "</system-reminder";
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_case_insensitive(&s[cursor..], CLOSE_PREFIX) {
        let idx = cursor + rel;
        if let Some((close_len, close_id)) = match_reminder_close_tag(&s[idx..]) {
            let matches_id = match (expected_id, close_id) {
                (Some(exp), Some(cid)) => exp.eq_ignore_ascii_case(cid),
                (_, None) => true,
                (None, Some(_)) => false,
            };
            if matches_id {
                return Some((idx, close_len));
            }
        }
        cursor = idx + CLOSE_PREFIX.len();
    }
    None
}

fn is_any_wrapped_system_reminder(text: &str) -> bool {
    if is_wrapped_system_reminder(text) {
        return true;
    }
    let trimmed = text.trim_matches([' ', '\t', '\n', '\r']);
    if trimmed.is_empty() {
        return false;
    }
    let mut pos = 0usize;
    let mut count = 0usize;
    while pos < trimmed.len() {
        let rest = trimmed[pos..].trim_start_matches([' ', '\t', '\n', '\r']);
        pos = trimmed.len() - rest.len();
        if pos >= trimmed.len() {
            break;
        }
        let Some((open_len, open_id)) = match_reminder_open_tag(&trimmed[pos..]) else {
            return false;
        };
        let after_open = pos + open_len;
        let Some((rel_close, close_len)) = find_reminder_close_tag(&trimmed[after_open..], open_id)
        else {
            return false;
        };
        pos = after_open + rel_close + close_len;
        count += 1;
    }
    count > 0
}

fn unwrap_reminder_inner(text: &str) -> String {
    let trimmed = text.trim();
    let (rest, open_id) = if let Some((open_len, oid)) = match_reminder_open_tag(trimmed) {
        (&trimmed[open_len..], oid)
    } else {
        (trimmed, None)
    };
    const CLOSE_PREFIX: &str = "</system-reminder";
    let mut stripped = rest;
    let mut cursor = 0usize;
    while let Some(rel) = find_ascii_case_insensitive(&rest[cursor..], CLOSE_PREFIX) {
        let idx = cursor + rel;
        if let Some((close_len, close_id)) = match_reminder_close_tag(&rest[idx..]) {
            if idx + close_len == rest.len() {
                let id_ok = match (open_id, close_id) {
                    (Some(exp), Some(cid)) => exp.eq_ignore_ascii_case(cid),
                    _ => true,
                };
                if id_ok {
                    stripped = &rest[..idx];
                }
                break;
            }
        }
        cursor = idx + CLOSE_PREFIX.len();
    }
    stripped.trim().to_owned()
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
    const OPEN_PREFIX: &str = "<system-reminder";
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel_open) = find_ascii_case_insensitive(&raw[pos..], OPEN_PREFIX) {
        let start = pos + rel_open;
        let Some((open_len, open_id)) = match_reminder_open_tag(&raw[start..]) else {
            pos = start + OPEN_PREFIX.len();
            continue;
        };
        let after_open = start + open_len;
        let Some((rel_close, close_len)) = find_reminder_close_tag(&raw[after_open..], open_id)
        else {
            break;
        };
        let end = after_open + rel_close + close_len;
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
            if caller_normalized.iter().any(|caller| caller.contains(s)) {
                return true;
            }
            if is_any_wrapped_system_reminder(s) {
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
            // Literal-only masks receive verified operator text, including short CJK rules.
            // The CC billing/identity heuristic retains its minimum matching length.
            if !include_billing_regex || raw.chars().count() >= 12 {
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
    let bytes = slice.as_bytes();
    let prefix = BILLING_LINE_PREFIX.as_bytes();
    if bytes.len() < prefix.len() {
        return if prefix[..bytes.len()].eq_ignore_ascii_case(bytes) && !final_flush {
            Some(MatchResult::Prefix)
        } else {
            None
        };
    }
    if !bytes[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    if let Some(rel_nl) = bytes[prefix.len()..].iter().position(|&b| b == b'\n') {
        return Some(MatchResult::Match(prefix.len() + rel_nl));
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
        self.process_marked::<()>(chunk, false, &mut []).0
    }

    pub fn flush(&mut self) -> String {
        self.process_marked::<()>("", true, &mut []).0
    }

    pub fn pending_bytes(&self) -> usize {
        self.buffer.len()
    }

    /// Translate ordered byte positions of intervening metadata without terminating a
    /// possible match. The first returned-count markers now point into the visible output,
    /// the rest remain relative to the unconsumed prefix. A marker inside a removed span
    /// follows its replacement. Positions are obtained with `pending_bytes`.
    pub fn process_marked<T>(
        &mut self,
        chunk: &str,
        final_flush: bool,
        markers: &mut [(usize, T)],
    ) -> (String, usize) {
        self.buffer.push_str(chunk);
        let mut out = String::new();
        let buf = std::mem::take(&mut self.buffer);
        let mut pos = 0usize;
        let mut ready = 0;
        // Between replacements the mapping is linear, including any whitespace retained
        // after the previous match. Inside a replacement the output position is fixed.
        let mut map_span = |start: usize, end: usize, before: usize, after: usize| {
            while let Some((at, _)) = markers.get_mut(ready) {
                if *at > end {
                    break;
                }
                *at = if *at <= start {
                    before - (start - *at)
                } else {
                    after
                };
                ready += 1;
            }
        };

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
                        map_span(pos, ws_end + len, out.len(), out.len());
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
                map_span(
                    idx,
                    idx + len,
                    out.len(),
                    out.len() + self.cfg.zero_replacement.len(),
                );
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
        // The configured length is in characters, so a legitimate multibyte target
        // can span more than the default byte limit. Targets are longest first.
        let hold = MAX_STREAM_MASK_HOLD.max(self.cfg.targets.first().map_or(0, String::len));
        if !final_flush && remaining.len() > hold {
            let mut cut = remaining.len() - hold;
            while cut < remaining.len() && !remaining.is_char_boundary(cut) {
                cut += 1;
            }
            out.push_str(&remaining[..cut]);
            remaining = remaining[cut..].to_owned();
            self.just_replaced = false;
        }
        let consumed = buf.len() - remaining.len();
        map_span(consumed, consumed, out.len(), out.len());
        for (at, _) in &mut markers[ready..] {
            *at -= consumed;
        }
        self.buffer = remaining;
        if final_flush {
            self.just_replaced = false;
        }
        (out, ready)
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

/// Mask gateway-injected prompt fragments in a buffered Anthropic `/v1/messages` JSON body.
pub fn mask_persona_response_message_in_place(
    body: &mut Value,
    cfg: &PersonaResponseMaskConfig,
) -> bool {
    let Some(content) = body.get_mut("content") else {
        return false;
    };
    let mut changed = false;
    match content {
        Value::String(s) => {
            let (masked, did_change) = mask_persona_response_text(s, cfg);
            if did_change {
                *s = masked;
                changed = true;
            }
        }
        Value::Array(blocks) => {
            for block in blocks {
                let Some(obj) = block.as_object_mut() else {
                    continue;
                };
                match obj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(s) = obj.get("text").and_then(Value::as_str).map(str::to_owned)
                        {
                            let (masked, did_change) = mask_persona_response_text(&s, cfg);
                            if did_change {
                                obj.insert("text".to_owned(), Value::String(masked));
                                changed = true;
                            }
                        }
                    }
                    Some("thinking") => {
                        if let Some(s) = obj
                            .get("thinking")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                        {
                            let (masked, did_change) = mask_persona_response_text(&s, cfg);
                            if did_change {
                                obj.insert("thinking".to_owned(), Value::String(masked));
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_and_filters_cc_id_tagged_system_reminders() {
        let before = json!({
            "system": "Caller custom instruction body that exceeds threshold",
            "messages": [
                { "role": "user", "content": "Hello" }
            ]
        });
        let gw_rem = "<system-reminder id=\"0123456789abcdef0123\">Gateway injected persona reminder block</system-reminder id=\"0123456789abcdef0123\">";
        let caller_rem = "<system-reminder id=\"fedcba9876543210fedc\">Caller custom instruction body that exceeds threshold</system-reminder id=\"fedcba9876543210fedc\">";
        let after = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": gw_rem },
                        { "type": "text", "text": caller_rem },
                        { "type": "text", "text": "Hello" }
                    ]
                }
            ]
        });

        let injected = extract_injected_parked_reminders(Some(&before), &after);
        assert_eq!(injected, vec![gw_rem.to_owned()]);

        let mut caller_set = HashSet::new();
        caller_set.insert("Caller custom instruction body that exceeds threshold".to_owned());
        let cfg = PersonaResponseMaskConfig::build(
            &[gw_rem.to_owned(), caller_rem.to_owned()],
            &caller_set,
            "",
            true,
        )
        .expect("mask config");
        assert!(cfg.targets.contains(&gw_rem.to_owned()));
        assert!(!cfg.targets.contains(&caller_rem.to_owned()));
    }

    #[test]
    fn hide_persona_usage_preserves_extra_reasoning_tokens_in_total_tokens() {
        let cfg = PersonaHideConfig::from_total(120);
        let mut standard = json!({
            "prompt_tokens": 500,
            "completion_tokens": 100,
            "total_tokens": 600
        });
        assert!(hide_persona_usage_in_place(&mut standard, &cfg));
        assert_eq!(standard["prompt_tokens"], 380);
        assert_eq!(standard["total_tokens"], 480);

        // Extra 50 reasoning/thought tokens included in `total_tokens` must not be wiped.
        let mut with_thoughts = json!({
            "input_tokens": 500,
            "output_tokens": 100,
            "thoughts_token_count": 50,
            "total_tokens": 650
        });
        assert!(hide_persona_usage_in_place(&mut with_thoughts, &cfg));
        assert_eq!(with_thoughts["input_tokens"], 380);
        assert_eq!(with_thoughts["total_tokens"], 530);
    }

    #[test]
    fn literal_mask_handles_short_and_multibyte_prompts_split_across_frames() {
        let long = "测".repeat(24_000);
        let cfg = PersonaResponseMaskConfig::build(
            &["简短提示词".into(), long.clone()],
            &HashSet::new(),
            "",
            false,
        )
        .unwrap();
        let mut masker = PersonaTextStreamMasker::new(cfg);
        assert_eq!(masker.push("before简短"), "before");
        assert_eq!(masker.push("提示词"), "");
        assert_eq!(masker.push(&long[..69_000]), "");
        assert_eq!(masker.push(&long[69_000..]), "");
        assert_eq!(masker.push("after"), "after");
        assert_eq!(masker.flush(), "");
    }

    #[test]
    fn stream_masker_strips_mixed_case_billing_header_across_chunk_boundaries() {
        let cfg = PersonaResponseMaskConfig::build(&[], &HashSet::new(), "", true)
            .expect("billing-only mask config");
        let mut masker = PersonaTextStreamMasker::new(cfg);
        let mut out = String::new();
        out.push_str(&masker.push("Hello\n"));
        out.push_str(&masker.push("X-Anthropic-Billing-"));
        out.push_str(
            &masker.push("Header: cc_version=2.1.337\nx-anthropic-billing-header: second\nWorld"),
        );
        out.push_str(&masker.flush());
        assert_eq!(out, "Hello\n\nWorld");
    }

    #[test]
    fn hide_persona_usage_never_overflows_cache_hide_into_input_tokens_and_respects_floor() {
        // Guard 1: cache_hide overshoot must NOT spill into uncached input_tokens (even with floor=0)
        let cfg_no_overflow = PersonaHideConfig {
            official: 1745,
            uncached: 10,
            cache_hide: 1735,
            input_hide: 10,
            min_input_tokens: 0,
            cache_ttl: "1h".to_owned(),
            ..PersonaHideConfig::default()
        };
        let mut cached = json!({
            "input_tokens": 100,
            "cache_read_input_tokens": 1250,
            "cache_creation_input_tokens": 0,
            "output_tokens": 20
        });
        assert!(hide_persona_usage_in_place(&mut cached, &cfg_no_overflow));
        assert_eq!(cached["cache_read_input_tokens"], 0);
        assert_eq!(cached["input_tokens"], 90);

        // Guard 2: min_input_tokens floor prevents wiping caller input_tokens to 0
        let cfg_floor = PersonaHideConfig {
            official: 46,
            uncached: 46,
            cache_hide: 0,
            input_hide: 46,
            min_input_tokens: 10,
            cache_ttl: "1h".to_owned(),
            ..PersonaHideConfig::default()
        };
        let mut short = json!({
            "input_tokens": 15,
            "cache_read_input_tokens": 0,
            "cache_creation_input_tokens": 0,
            "output_tokens": 20
        });
        assert!(hide_persona_usage_in_place(&mut short, &cfg_floor));
        assert_eq!(short["input_tokens"], 10);
    }
}
