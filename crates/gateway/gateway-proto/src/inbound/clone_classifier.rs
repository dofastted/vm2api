//! Clone-harness signature matching and `blocked_clients` classification.

use super::{
    BlockedClientMatch, contains_ignore_ascii_case, extract_system_block_texts,
    has_verified_desktop_headers_map, header_str, is_verified_direct_cowork_local_agent,
    is_verified_proxied_cowork_local_agent, normalize_headers, starts_with_ignore_ascii_case,
    strip_invisible_unicode, strip_invisible_unicode_cow,
};
use aho_corasick::AhoCorasick;
use http::HeaderMap;
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

// Clone signature regexes (OpenClaw also used directly by cowork verifier; full set unified in CLONE_SIGNATURE_SET).
static CLONE_OPENCLAW_1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\brunning inside OpenClaw\b").unwrap());
static CLONE_OPENCLAW_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^## OpenClaw Control\b").unwrap());
static CLONE_OPENCLAW_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""schema"\s*:\s*"openclaw\.inbound_meta\."#).unwrap());
static CLONE_OPENCLAW_4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bdocs\.openclaw\.ai\b").unwrap());

/// SIMD Aho-Corasick pre-filter covering every literal stem required by `text_matches_clone_signature`.
/// Only patterns whose stem hits are checked with their exact regex, avoiding PikeVM scans on 40KB prompts.
static AC_CLONE_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "you are omp",                 // 0: omp_1
            "rfc 2119 keywords:",          // 1: omp_2
            "<project-context>",           // 2: omp_3
            "<system-conventions>",        // 3: omp_lit
            "<workstation>",               // 4: omp_lit / omp_3
            "oh my pi",                    // 5: omp_6 / omp_lit
            "pi coding harness",           // 6: omp_6
            "omp coding harness",          // 7: omp_6
            "running inside pi",           // 8: pi_1
            "__pi_deferred_placeholder__", // 9: pi_lit
            "you are opencode",            // 10: opencode
            "openclaw",                    // 11: openclaw 1..4
            "hermes agent",                // 12: hermes_1
            "nous research",               // 13: hermes_2 / hermes_3
            "you are codex",               // 14: codex_1 / codex_3
            "codex cli",                   // 15: codex_2
            "you are cline",               // 16: cline
            "you are roo",                 // 17: cline
            "you are kilo code",           // 18: cline
            "deepseek harness",            // 19: deepseek
            "keli agent",                  // 20: keli
            "toonflow",                    // 21: toonflow
            "codebuddy",                   // 22: codebuddy 1..3
            "workbuddy",                   // 23: codebuddy 1
            "codex desktop context",       // 24: codex_4
            "lightai",                     // 25: lightai
            "gemini cli",                  // 26: gemini_cli
            "you are antigravity",         // 27: antigravity
            "t3 code",                     // 28: t3_code
            "sillytavern",                 // 29: sillytavern
        ])
        .unwrap()
});

static CLONE_OMP_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^You are omp['’]s trusted coding assistant\.?\s*$").unwrap()
});
static CLONE_OMP_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)RFC 2119 keywords:\s*MUST,\s*REQUIRED,\s*SHOULD").unwrap());
static CLONE_OMP_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)<project-context>.*?<workstation>").unwrap());
static CLONE_OMP_4: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^ROLE\s*\n\s*=+").unwrap());
static CLONE_OMP_5: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^PROJECT\s*\n\s*=+").unwrap());
static CLONE_OMP_6: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:oh my pi|pi coding harness|omp coding harness)\b").unwrap()
});
static CLONE_PI_1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\ba coding assistant running inside pi\b").unwrap());
static CLONE_OPENCODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*You are OpenCode\b").unwrap());
static CLONE_HERMES_1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bYou are Hermes Agent\b").unwrap());
static CLONE_HERMES_2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\ban intelligent AI assistant (?:created|built) by Nous Research\b").unwrap()
});
static CLONE_HERMES_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bNous Research\b").unwrap());
static CLONE_CODEX_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou are Codex,\s*an?\s*(?:coding\s+)?agent based on GPT-").unwrap()
});
static CLONE_CODEX_2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou are a coding agent running in the Codex CLI\b").unwrap()
});
static CLONE_CODEX_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*You are Codex\b").unwrap());
static CLONE_CODEX_4: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*#{1,6}\s*Codex desktop context\b").unwrap());
static CLONE_LIGHTAI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^\s*You are\s+LightAI(?:\s+Agent)?\b|(?i)\bYou are\s+LightAI\s+Agent\b")
        .unwrap()
});
static CLONE_GEMINI_CLI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^\s*You are (?:a |an )?Gemini CLI(?:\s+agent)?\b|(?i)\bYou are (?:a |an )?Gemini CLI\s+agent\b",
    )
    .unwrap()
});
static CLONE_ANTIGRAVITY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*You are Antigravity\b").unwrap());
static CLONE_SILLYTAVERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*(?:You are\s+SillyTavern\b|\[SillyTavern\b)").unwrap());
static CLONE_CLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*You are (?:Cline|Roo|Kilo Code)\b").unwrap());
static CLONE_DEEPSEEK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bpowered by DeepSeek Harness\b").unwrap());
static CLONE_KELI_1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*你是\s*Keli Agent\b").unwrap());
static CLONE_KELI_2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bKeli Agent\b").unwrap());
static CLONE_TOONFLOW: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*你是\s*Toonflow\b").unwrap());
static CLONE_CODEBUDDY_1: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?im)^\s*(?:You are|你是)\s*(?:CodeBuddy|WorkBuddy)\b").unwrap());
static CLONE_CODEBUDDY_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)<codebuddy_background_info>").unwrap());
static CLONE_CODEBUDDY_3: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:@tencent-ai/codebuddy-code|cnb\.cool/codebuddy/codebuddy-code)").unwrap()
});

// Header clone detection regexes
static UA_OMP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:oh-my-pi|omp/|pi-coding-agent|pi-ai)\b").unwrap());
static UA_OPENCODE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bopencode\b").unwrap());
static UA_OPENCLAW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:openclaw|clawdbot|moltbot)\b").unwrap());
static UA_HERMES_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:hermes-agent|hermes/)").unwrap());
static UA_CODEX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcodex_cli(?:_rs)?\b").unwrap());
static UA_CLINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:cline|roo-code|kilo-code)\b").unwrap());
static UA_CODEBUDDY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:codebuddy|workbuddy)\b").unwrap());
static LOCAL_AGENT_EP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bcc_entrypoint\s*=\s*local-agent\b").unwrap());

// Blocked clients regexes
static T3_CODE_MARKER_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<runtime_info>\s*In case you['’]re asked:\s*you are running in T3 Code through the Claude Code harness\.").unwrap()
});
static T3_CODE_MARKER_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^## T3 Code orchestration\s*$").unwrap());

pub fn text_matches_clone_signature(raw_text: &str) -> Option<&'static str> {
    let text = strip_invisible_unicode_cow(raw_text);
    if text.trim().is_empty() {
        return None;
    }
    let s: &str = &text;

    let mut mask: u64 = 0;
    for m in AC_CLONE_PREFILTER.find_iter(s) {
        mask |= 1u64 << m.pattern().as_usize();
    }

    // Check case-sensitive ROLE/PROJECT headings only when both uppercase words appear.
    let has_role_project = memchr::memmem::find(s.as_bytes(), b"ROLE").is_some()
        && memchr::memmem::find(s.as_bytes(), b"PROJECT").is_some();

    if mask == 0 && !has_role_project {
        return None;
    }

    // Priority order matches original `text_matches_clone_signature` verbatim.
    if ((mask & (1 << 0)) != 0 && CLONE_OMP_1.is_match(s))
        || ((mask & (1 << 1)) != 0 && CLONE_OMP_2.is_match(s))
        || ((mask & ((1 << 2) | (1 << 4))) == ((1 << 2) | (1 << 4)) && CLONE_OMP_3.is_match(s))
        || ((mask & (1 << 3)) != 0 && (mask & ((1 << 4) | (1 << 5))) != 0)
        || (has_role_project && CLONE_OMP_4.is_match(s) && CLONE_OMP_5.is_match(s))
        || ((mask & ((1 << 5) | (1 << 6) | (1 << 7))) != 0 && CLONE_OMP_6.is_match(s))
    {
        return Some("omp");
    }
    if ((mask & (1 << 8)) != 0 && CLONE_PI_1.is_match(s))
        || ((mask & (1 << 9)) != 0 && s.contains("__pi_deferred_placeholder__"))
    {
        return Some("pi");
    }
    if (mask & (1 << 10)) != 0 && CLONE_OPENCODE.is_match(s) {
        return Some("opencode");
    }
    if (mask & (1 << 11)) != 0
        && (CLONE_OPENCLAW_1.is_match(s)
            || CLONE_OPENCLAW_2.is_match(s)
            || CLONE_OPENCLAW_3.is_match(s)
            || CLONE_OPENCLAW_4.is_match(s))
    {
        return Some("openclaw");
    }
    if ((mask & (1 << 12)) != 0 && CLONE_HERMES_1.is_match(s))
        || ((mask & (1 << 13)) != 0 && (CLONE_HERMES_2.is_match(s) || CLONE_HERMES_3.is_match(s)))
    {
        return Some("hermes");
    }
    if ((mask & (1 << 14)) != 0 && (CLONE_CODEX_1.is_match(s) || CLONE_CODEX_3.is_match(s)))
        || ((mask & (1 << 15)) != 0 && CLONE_CODEX_2.is_match(s))
        || ((mask & (1 << 24)) != 0 && CLONE_CODEX_4.is_match(s))
    {
        return Some("codex");
    }
    if (mask & (1 << 25)) != 0 && CLONE_LIGHTAI.is_match(s) {
        return Some("lightai");
    }
    if (mask & (1 << 26)) != 0 && CLONE_GEMINI_CLI.is_match(s) {
        return Some("gemini_cli");
    }
    if (mask & (1 << 27)) != 0 && CLONE_ANTIGRAVITY.is_match(s) {
        return Some("antigravity");
    }
    if (mask & (1 << 28)) != 0 && (T3_CODE_MARKER_1.is_match(s) || T3_CODE_MARKER_2.is_match(s)) {
        return Some("t3_code");
    }
    if (mask & (1 << 29)) != 0 && CLONE_SILLYTAVERN.is_match(s) {
        return Some("sillytavern");
    }
    if (mask & ((1 << 16) | (1 << 17) | (1 << 18))) != 0 && CLONE_CLINE.is_match(s) {
        return Some("cline");
    }
    if (mask & (1 << 19)) != 0 && CLONE_DEEPSEEK.is_match(s) {
        return Some("deepseek_harness");
    }
    if (mask & (1 << 20)) != 0 && (CLONE_KELI_1.is_match(s) || CLONE_KELI_2.is_match(s)) {
        return Some("keli_agent");
    }
    if (mask & (1 << 21)) != 0 && CLONE_TOONFLOW.is_match(s) {
        return Some("toonflow");
    }
    if (mask & ((1 << 22) | (1 << 23))) != 0
        && (CLONE_CODEBUDDY_1.is_match(s)
            || CLONE_CODEBUDDY_2.is_match(s)
            || CLONE_CODEBUDDY_3.is_match(s))
    {
        return Some("codebuddy");
    }
    None
}

/// Strict anchored matcher for third-party coding agent **system headers** (used by opt-in
/// WAF-style third-party system-prompt scrubbing). Unlike [`text_matches_clone_signature`], this
/// excludes loose documentation/reference stems (`Nous Research`, `oh my pi`, `RFC 2119 keywords`,
/// `docs.openclaw.ai`, bare `Keli Agent`) so ordinary workspace `CLAUDE.md`/`AGENTS.md` docs and
/// PR discussions never false-trigger system-prompt scrubbing or `zero_inject -> official` upgrade.
pub fn text_matches_third_party_agent_system_header(raw_text: &str) -> Option<&'static str> {
    let text = strip_invisible_unicode_cow(raw_text);
    if text.trim().is_empty() {
        return None;
    }
    let s: &str = &text;

    let mut mask: u64 = 0;
    for m in AC_CLONE_PREFILTER.find_iter(s) {
        mask |= 1u64 << m.pattern().as_usize();
    }

    let has_role_project = memchr::memmem::find(s.as_bytes(), b"ROLE").is_some()
        && memchr::memmem::find(s.as_bytes(), b"PROJECT").is_some();

    if mask == 0 && !has_role_project {
        return None;
    }

    if ((mask & (1 << 0)) != 0 && CLONE_OMP_1.is_match(s))
        || ((mask & ((1 << 2) | (1 << 4))) == ((1 << 2) | (1 << 4)) && CLONE_OMP_3.is_match(s))
        || (mask & ((1 << 3) | (1 << 4))) == ((1 << 3) | (1 << 4))
        || (has_role_project && CLONE_OMP_4.is_match(s) && CLONE_OMP_5.is_match(s))
    {
        return Some("omp");
    }
    if ((mask & (1 << 8)) != 0 && CLONE_PI_1.is_match(s))
        || ((mask & (1 << 9)) != 0 && s.contains("__pi_deferred_placeholder__"))
    {
        return Some("pi");
    }
    if (mask & (1 << 10)) != 0 && CLONE_OPENCODE.is_match(s) {
        return Some("opencode");
    }
    if (mask & (1 << 11)) != 0
        && (CLONE_OPENCLAW_1.is_match(s)
            || CLONE_OPENCLAW_2.is_match(s)
            || CLONE_OPENCLAW_3.is_match(s))
    {
        return Some("openclaw");
    }
    if ((mask & (1 << 12)) != 0 && CLONE_HERMES_1.is_match(s))
        || ((mask & (1 << 13)) != 0 && CLONE_HERMES_2.is_match(s))
    {
        return Some("hermes");
    }
    if ((mask & (1 << 14)) != 0 && (CLONE_CODEX_1.is_match(s) || CLONE_CODEX_3.is_match(s)))
        || ((mask & (1 << 15)) != 0 && CLONE_CODEX_2.is_match(s))
        || ((mask & (1 << 24)) != 0 && CLONE_CODEX_4.is_match(s))
    {
        return Some("codex");
    }
    if (mask & (1 << 25)) != 0 && CLONE_LIGHTAI.is_match(s) {
        return Some("lightai");
    }
    if (mask & (1 << 26)) != 0 && CLONE_GEMINI_CLI.is_match(s) {
        return Some("gemini_cli");
    }
    if (mask & (1 << 27)) != 0 && CLONE_ANTIGRAVITY.is_match(s) {
        return Some("antigravity");
    }
    if (mask & (1 << 28)) != 0 && (T3_CODE_MARKER_1.is_match(s) || T3_CODE_MARKER_2.is_match(s)) {
        return Some("t3_code");
    }
    if (mask & (1 << 29)) != 0 && CLONE_SILLYTAVERN.is_match(s) {
        return Some("sillytavern");
    }
    if (mask & ((1 << 16) | (1 << 17) | (1 << 18))) != 0 && CLONE_CLINE.is_match(s) {
        return Some("cline");
    }
    if (mask & (1 << 19)) != 0 && CLONE_DEEPSEEK.is_match(s) {
        return Some("deepseek_harness");
    }
    if (mask & (1 << 20)) != 0 && CLONE_KELI_1.is_match(s) {
        return Some("keli_agent");
    }
    if (mask & (1 << 21)) != 0 && CLONE_TOONFLOW.is_match(s) {
        return Some("toonflow");
    }
    if (mask & ((1 << 22) | (1 << 23))) != 0
        && (CLONE_CODEBUDDY_1.is_match(s)
            || CLONE_CODEBUDDY_2.is_match(s)
            || CLONE_CODEBUDDY_3.is_match(s))
    {
        return Some("codebuddy");
    }
    None
}

pub(super) fn detect_clone_harness_map(
    h: &BTreeMap<String, String>,
    body: &Value,
) -> Option<&'static str> {
    let ua = strip_invisible_unicode(header_str(h, "user-agent"));
    if UA_OMP_RE.is_match(&ua) {
        return Some("omp");
    }
    if UA_OPENCODE_RE.is_match(&ua) {
        return Some("opencode");
    }
    if UA_OPENCLAW_RE.is_match(&ua) {
        return Some("openclaw");
    }
    if UA_HERMES_RE.is_match(&ua) {
        return Some("hermes");
    }
    if UA_CODEX_RE.is_match(&ua)
        || header_str(h, "originator")
            .to_ascii_lowercase()
            .starts_with("codex_")
        || !header_str(h, "x-codex-installation-id").is_empty()
    {
        return Some("codex");
    }
    if UA_CLINE_RE.is_match(&ua) {
        return Some("cline");
    }
    if UA_CODEBUDDY_RE.is_match(&ua) {
        return Some("codebuddy");
    }

    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let raw_name = tool
                .get("name")
                .or_else(|| tool.get("function").and_then(|f| f.get("name")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let name = strip_invisible_unicode(raw_name);
            let name = name.trim();
            if name == "__pi_deferred_placeholder__" {
                return Some("pi");
            }
            if starts_with_ignore_ascii_case(name, "mcp__openclaw__") {
                return Some("openclaw");
            }
        }
    }

    let blocks = extract_system_block_texts(body.get("system"));
    if blocks.is_empty() {
        return None;
    }
    let cleaned: Vec<Cow<'_, str>> = blocks
        .iter()
        .map(|b| strip_invisible_unicode_cow(b))
        .collect();
    for block in &cleaned {
        if let Some(hit) = text_matches_clone_signature(block) {
            return Some(hit);
        }
    }
    let combined: Cow<'_, str> = if cleaned.len() == 1 {
        Cow::Borrowed(cleaned[0].as_ref())
    } else {
        let joined: String = cleaned
            .iter()
            .map(Cow::as_ref)
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(hit) = text_matches_clone_signature(&joined) {
            return Some(hit);
        }
        Cow::Owned(joined)
    };
    if contains_ignore_ascii_case(&combined, "local-agent") && LOCAL_AGENT_EP_RE.is_match(&combined)
    {
        let cleaned_owned: Vec<String> = cleaned.into_iter().map(Cow::into_owned).collect();
        let cleaned = cleaned_owned;
        if has_verified_desktop_headers_map(h) {
            return None;
        }
        if is_verified_direct_cowork_local_agent(h, body, &cleaned) {
            return None;
        }
        if is_verified_proxied_cowork_local_agent(h, body, &cleaned) {
            return None;
        }
        return Some("omp_local_agent");
    }
    None
}

pub fn detect_clone_harness(headers: &HeaderMap, body: &Value) -> Option<&'static str> {
    detect_clone_harness_map(&normalize_headers(headers), body)
}

/// Check `routing.compatibility.blocked_clients` (`blocked-clients.mjs`).
/// Reads ONLY Anthropic `system` and `tools`, never user conversation messages.
pub fn blocked_client_for(body: &Value, routing: &Value) -> Option<BlockedClientMatch> {
    let map = routing
        .get("compatibility")
        .and_then(|c| c.get("blocked_clients"))
        .and_then(Value::as_object)?;

    let openclaw_on = map.get("openclaw").and_then(Value::as_bool) == Some(true);
    let t3_on = map.get("t3_code").and_then(Value::as_bool) == Some(true);
    if !openclaw_on && !t3_on {
        return None;
    }

    let texts = extract_system_block_texts(body.get("system"));
    let tool_names: Vec<&str> = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| {
                    t.get("name")
                        .or_else(|| t.get("function").and_then(|f| f.get("name")))
                        .and_then(Value::as_str)
                })
                .collect()
        })
        .unwrap_or_default();

    if openclaw_on {
        let hit_tool = tool_names.iter().any(|n| {
            let cleaned = strip_invisible_unicode(n);
            starts_with_ignore_ascii_case(cleaned.trim(), "mcp__openclaw__")
        });
        let hit_sys = texts.iter().any(|t| {
            CLONE_OPENCLAW_1.is_match(t)
                || CLONE_OPENCLAW_2.is_match(t)
                || CLONE_OPENCLAW_3.is_match(t)
                || CLONE_OPENCLAW_4.is_match(t)
        });
        if hit_tool || hit_sys {
            return Some(BlockedClientMatch {
                id: "openclaw",
                label: "OpenClaw",
            });
        }
    }

    if t3_on {
        let hit_tool = tool_names.iter().any(|n| {
            let cleaned = strip_invisible_unicode(n);
            starts_with_ignore_ascii_case(cleaned.trim(), "mcp__t3-code__")
        });
        let hit_sys = texts
            .iter()
            .any(|t| T3_CODE_MARKER_1.is_match(t) || T3_CODE_MARKER_2.is_match(t));
        if hit_tool || hit_sys {
            return Some(BlockedClientMatch {
                id: "t3_code",
                label: "T3 Code",
            });
        }
    }

    None
}
