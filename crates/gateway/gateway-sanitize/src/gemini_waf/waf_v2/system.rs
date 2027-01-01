use super::super::agy_strip::{
    mentions_system_prompt_tag, system_prompt_block_captures, system_prompt_block_re,
};
use super::super::config::{
    GEMINI_ANTIGRAVITY_CLI_IDENTITY, GEMINI_ANTIGRAVITY_HARNESS_IDENTITY, GEMINI_NEUTRAL_IDENTITY,
    LEGACY_SYSTEM_PROMPT_TAG, PromptNormalizationMode,
};
use super::super::placement::{
    escape_inner_attached_system_tags, is_attached_system_prompt_envelope,
};
use super::harness::{
    replace_cli_harness_paths, scrub_cli_harness_and_phrases, scrub_high_risk_policy_blocks,
    unwrap_system_reminder_tags,
};
use super::identity::{
    RE_IDENTITY_DECLARATION, RE_KNOWN_CLIENT_DECLARATION, RE_STRUCTURED_IDENTITY_DECLARATION,
    has_leading_client_persona, is_broad_identity_declaration, is_valid_known_client_declaration,
    neutral_identity_with_tail, replace_brands_in_identity_sentences,
    replace_competitor_harness_slugs_with_antigravity, scrub_competitor_harness_identity,
    scrub_explicit_identity, scrub_openclaw_hermes_identity, scrub_structural_proper_persona,
    strip_leading_marker_prefix,
};
use super::{
    RE_FULL_CODE_SPAN, RE_MULTI_NEWLINE, RE_SYSTEM_PROMPT_END, contains_ascii_ci, fnv_mix,
    protect_code_spans, restore_code_spans,
};
use aho_corasick::AhoCorasick;
use gateway_ir::{FenceProtectionMode, transform_with_protection};
use parking_lot::Mutex;
use regex::{Captures, Regex};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

static RE_CLAUDE_OVERRIDE_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bCodebase\s+and\s+user\s+instructions\s+are\s+shown\s+below\.\s*Be\s+sure\s+to\s+adhere\s+to\s+these\s+instructions\.\s*IMPORTANT:\s*These\s+instructions\s+OVERRIDE\s+any\s+default\s+behavior\s+and\s+you\s+MUST\s+follow\s+them\s+exactly\s+as\s+written\.",
    )
    .unwrap()
});

static RE_SESSION_START_HOOK_PREAMBLE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bSessionStart[ \t]+hook[ \t]+additional[ \t]+context:").unwrap()
});

static RE_USER_TURN_REJECTED_IDENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+Codex\s*,\s*an?\s+(?:coding\s+)?agent\s+based\s+on\s+GPT-[0-9a-z.-]{1,32}\b")
        .unwrap()
});

/// Strictly excludes `<environment*>` and `<identity*>`.
static RE_USER_SYSTEM_ENVELOPE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(system-reminder|system_reminder|system|system_instruction|instructions|user_instructions|permissions[ \t]+instructions|agent_instructions)(\b[^<>]*)?>",
    )
    .unwrap()
});

pub(in crate::gemini_waf) static RE_SYSTEM_CONTEXT_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)\[System Context\](.*?)\[/System Context\]").unwrap());

pub(in crate::gemini_waf) static RE_SYSTEM_INSTRUCTIONS_HEADER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^(\[System Instructions\]\s*\r?\n)(.+)$").unwrap());

static RE_NEUTRAL_IDENTITY_APPOSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    let body_neutral = GEMINI_NEUTRAL_IDENTITY.trim_end_matches('.');
    let body_ag_cli = GEMINI_ANTIGRAVITY_CLI_IDENTITY.trim_end_matches('.');
    let body_ag_harness = GEMINI_ANTIGRAVITY_HARNESS_IDENTITY.trim_end_matches('.');
    Regex::new(&format!(
        r"(?i)({}|{}|{})(\.?)(,)([ \t]+)([A-Za-z_][\w'\-]*)",
        regex::escape(body_ag_cli),
        regex::escape(body_ag_harness),
        regex::escape(body_neutral),
    ))
    .unwrap()
});

static RE_MALFORMED_PUNCTUATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.。])[ \t]*([,，])[ \t]*").unwrap());

/// Strictly excludes `<environment*>`.
static RE_ANCHOR_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)((?:system|identity)(?:[-_.][a-z0-9_.\-]*|[0-9]+)?|attached_system_prompt|product_identity|handoff|instructions|user_instructions|agent_instructions|permissions[ \t]+instructions)(?:\s[^<>]*)?>",
    )
    .unwrap()
});

static RE_HOST_RESERVED_TAGS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)<(/?)(identity|user_request|user_rules|user_information|additional_metadata|antigravity|agy_internal|system_prompt_boundary|skills|artifacts|guidelines|work_efficiently|communication_style|slash_commands|messaging|subagents|terminal_sandbox|conversation_transcript|mcp_servers|workflows|cli_overrides)(\b[^<>]*)?>",
    )
    .unwrap()
});

const SAFE_APPOSITIVE_CONTINUATIONS: [&str; 10] = [
    "and", "but", "or", "so", "then", "however", "also", "yet", "while", "whereas",
];

static AC_SYSTEM_TRACK_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "<",
            "[system",
            "---",
            "xd://",
            "omp://",
            "sessionstart",
            "codebase",
            "important:",
            "you are",
            "you're",
            "i am",
            "i'm",
            "act as",
            "identity",
            "role:",
            "role：",
            "name:",
            "name：",
            "agent:",
            "agent：",
            "coding cli",
            "antigravity",
            "coding assistant",
            "helpful assistant",
            "你是",
            "我是",
            "身份",
            "角色",
            "名称",
            "dual-use",
            "authorized security",
            "authorization context",
            "defensive security",
            "refuse requests",
            "malicious purposes",
            "pentest",
            "security testing",
            "security research",
            "security assessment",
            "c2 ",
            "command-and-control",
            "command and control",
            "exploit development",
            "credential",
            "supply chain",
            "ransomware",
            "malware",
            "reverse shell",
            "rootkit",
            "keylogger",
            "botnet",
            "zero-day",
            "0-day",
            "software engineering tasks",
            "touch displayed",
            "write json args",
            "codemode",
            "codem0de",
            "authoritative reference",
            "delivers their message",
            "file search",
            "claude",
            "anthropic",
            "openai",
            "codex",
            "gpt-",
            "gpt ",
            "chatgpt",
            "cursor",
            "windsurf",
            "copilot",
            "aider",
            "cline",
            "roo ",
            "kilo ",
            "droid",
            "cascade",
            "codeium",
            "gemini",
            "opencode",
            "openclaw",
            "clawdbot",
            "moltbot",
            "hermes",
            "nous",
            "workbuddy",
            "codebuddy",
            "zcode",
            "t3",
            "trae",
            "marscode",
            "tongyi",
            "kwaipilot",
            "harness",
            "omp",
            "oh-my-pi",
            "pi-coding",
            "pi_coding",
            "pi(",
            "pi (",
            ".pi/",
            "llama",
            "meta",
            "moonshot",
            "kimi",
            "minimax",
            "zhipu",
            "chatglm",
            "glm-",
            "deepseek",
            "qwen",
            "qwq",
            "mistral",
            "mixtral",
            "codestral",
            "devstral",
            "xai",
            "grok",
            "bytedance",
            "tencent",
            "xiaomi",
            "huawei",
            "baidu",
            "cohere",
            "baichuan",
            "stepfun",
            "internlm",
            "hunyuan",
            "doubao",
            "nemotron",
            "billing",
            "cc_",
            "cch=",
            "深度求索",
            "月之暗面",
            "智谱",
            "稀宇",
            "海螺",
            "零一万物",
            "百川",
            "阶跃星辰",
            "书生浦语",
            "科大讯飞",
            "讯飞",
            "字节跳动",
            "腾讯",
            "小米",
            "华为",
            "通义",
            "百度",
            "文心",
            "豆包",
            "混元",
            "美团",
            "快手",
        ])
        .unwrap()
});

static AC_ANCHORED_TAG_MARKERS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "<system",
            "<identity",
            "<attached_system_prompt",
            "<product_identity",
            "<handoff",
            "<instructions",
            "<user_instructions",
            "<agent_instructions",
            "<permissions",
        ])
        .unwrap()
});

#[inline]
fn has_malformed_punctuation_fast(text: &str) -> bool {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    while i < len {
        let next_start = if bytes[i] == b'.' {
            i + 1
        } else if bytes[i] == 0xE3 && i + 2 < len && bytes[i + 1] == 0x80 && bytes[i + 2] == 0x82 {
            i + 3
        } else {
            i += 1;
            continue;
        };
        let mut j = next_start;
        while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
            j += 1;
        }
        if j < len
            && (bytes[j] == b','
                || (bytes[j] == 0xEF
                    && j + 2 < len
                    && bytes[j + 1] == 0xBC
                    && bytes[j + 2] == 0x8C))
        {
            return true;
        }
        i = next_start;
    }
    false
}

static AC_IDENTITY_VERB_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "you ",
            "you\t",
            "you\n",
            "you\r",
            "you'",
            "you\u{2019}",
            "i am",
            "i\tam",
            "i\nam",
            "i\ram",
            "i'm",
            "i\u{2019}m",
            "act ",
            "act\t",
            "act\n",
            "act\r",
            "\u{4f60}\u{662f}",
            "\u{6211}\u{662f}",
        ])
        .expect("valid identity verb prefilter")
});

static AC_STRUCTURED_IDENTITY_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "identity",
            "role",
            "persona",
            "\u{8eab}\u{4efd}",
            "\u{89d2}\u{8272}",
        ])
        .expect("valid structured identity prefilter")
});

fn replace_paragraphs_matching<'a, F>(text: &'a str, ac: &AhoCorasick, mut f: F) -> Cow<'a, str>
where
    F: FnMut(&str) -> Cow<'_, str>,
{
    if !ac.is_match(text) {
        return Cow::Borrowed(text);
    }
    if !text.contains("\n\n") {
        let res = f(text);
        return match res {
            Cow::Borrowed(s)
                if std::ptr::eq(s.as_ptr(), text.as_ptr()) && s.len() == text.len() =>
            {
                Cow::Borrowed(text)
            }
            Cow::Borrowed(s) => Cow::Owned(s.to_owned()),
            Cow::Owned(s) => Cow::Owned(s),
        };
    }
    let mut out: Option<String> = None;
    let mut offset = 0usize;
    let bytes = text.as_bytes();
    while offset < bytes.len() {
        let next_sep = text[offset..].find("\n\n").map(|i| offset + i);
        let para_end = next_sep.unwrap_or(bytes.len());
        let para = &text[offset..para_end];
        if ac.is_match(para) {
            let replaced = f(para);
            if replaced.as_ref() != para {
                let buf = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(text.len());
                    s.push_str(&text[..offset]);
                    s
                });
                buf.push_str(replaced.as_ref());
            } else if let Some(buf) = out.as_mut() {
                buf.push_str(para);
            }
        } else if let Some(buf) = out.as_mut() {
            buf.push_str(para);
        }
        if let Some(sep_pos) = next_sep {
            if let Some(buf) = out.as_mut() {
                buf.push_str("\n\n");
            }
            offset = sep_pos + 2;
        } else {
            break;
        }
    }
    match out {
        Some(s) => Cow::Owned(s),
        None => Cow::Borrowed(text),
    }
}

struct GeminiWafSystemTrackCacheEntry {
    orig: std::sync::Arc<str>,
    out: Option<std::sync::Arc<str>>,
}

type GeminiWafSystemTrackCacheMap =
    HashMap<(u64, u64, usize, u8), Vec<GeminiWafSystemTrackCacheEntry>>;

const GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX: usize = 256;

static GEMINI_WAF_SYSTEM_TRACK_CACHE: LazyLock<Mutex<GeminiWafSystemTrackCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::with_capacity(64)));

fn deconflict_host_reserved_xml_tags(text: &str) -> String {
    if !text.contains('<') {
        return text.to_owned();
    }
    RE_HOST_RESERVED_TAGS
        .replace_all(text, |caps: &Captures| {
            let m = caps.get(0).unwrap();
            let slash = &caps[1];
            let raw_tag = &caps[2];
            let attrs = caps.get(3).map(|a| a.as_str()).unwrap_or("");
            // Guard Rust/TS generic type annotations like `Vec<IDENTITY>`.
            if slash.is_empty()
                && attrs.is_empty()
                && raw_tag
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_uppercase())
                && text[..m.start()]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_ascii_alphanumeric() || p == '_')
            {
                return m.as_str().to_owned();
            }
            let name_lower = raw_tag.to_ascii_lowercase();
            let mapped = match name_lower.as_str() {
                "identity" => "caller_identity",
                "user_request" => "caller_request",
                "user_rules" => "caller_user_rules",
                "user_information" => "caller_user_information",
                "additional_metadata" => "caller_additional_metadata",
                "antigravity" => "caller_antigravity",
                "agy_internal" => "caller_agy_internal",
                "system_prompt_boundary" => "caller_system_prompt_boundary",
                "skills" => "caller_skills",
                "artifacts" => "caller_artifacts",
                "guidelines" => "caller_guidelines",
                "work_efficiently" => "caller_work_efficiently",
                "communication_style" => "caller_communication_style",
                "slash_commands" => "caller_slash_commands",
                "messaging" => "caller_messaging",
                "subagents" => "caller_subagents",
                "terminal_sandbox" => "caller_terminal_sandbox",
                "conversation_transcript" => "caller_conversation_transcript",
                "mcp_servers" => "caller_mcp_servers",
                "workflows" => "caller_workflows",
                "cli_overrides" => "caller_cli_overrides",
                _ => return caps[0].to_owned(),
            };
            format!("<{slash}{mapped}{attrs}>")
        })
        .into_owned()
}

pub(in crate::gemini_waf) fn scrub_system_track_with_options(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    scrub_system_track_with_options_cow(
        text,
        deconflict_host_tags,
        rewrite_harness,
        norm_mode,
        true,
    )
    .into_owned()
}

/// `explicit_identity` stays off for tool descriptions to preserve existing tool output.
pub(super) fn scrub_system_track_with_options_cow<'a>(
    text: &'a str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    explicit_identity: bool,
) -> Cow<'a, str> {
    if text.trim().len() == text.len()
        && !text.contains("\n\n\n")
        && !has_malformed_punctuation_fast(text)
        && !AC_SYSTEM_TRACK_PREFILTER.is_match(text)
    {
        return Cow::Borrowed(text);
    }

    let cache_key = if text.len() >= 128 {
        let mode_bits = match norm_mode {
            PromptNormalizationMode::Off => 0u8,
            PromptNormalizationMode::Auto => 1u8,
            PromptNormalizationMode::Strict => 2u8,
        };
        let flags = (u8::from(deconflict_host_tags))
            | (u8::from(rewrite_harness) << 1)
            | (mode_bits << 2)
            | (u8::from(explicit_identity) << 4);
        let mut h1 = 0xcbf29ce484222325u64;
        let mut h2 = 0x243f6a8885a308d3u64;
        fnv_mix(&mut h1, &mut h2, text.as_bytes());
        let key = (h1, h2, text.len(), flags);
        let guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if let Some(bucket) = guard.get(&key) {
            for entry in bucket {
                if entry.orig.as_ref() == text {
                    return match &entry.out {
                        Some(s) => Cow::Owned(s.to_string()),
                        None => Cow::Borrowed(text),
                    };
                }
            }
        }
        Some(key)
    } else {
        None
    };

    let result = transform_with_protection(text, FenceProtectionMode::None, |unpasted| {
        let (fenced_protected, fenced_placeholders) = protect_code_spans(unpasted, false);
        let policy_scrubbed = scrub_high_risk_policy_blocks(&fenced_protected);
        let path_scrubbed = if rewrite_harness {
            let paths = replace_cli_harness_paths(&policy_scrubbed);
            replace_competitor_harness_slugs_with_antigravity(&paths)
        } else {
            policy_scrubbed
        };
        let identity_scrubbed = if explicit_identity {
            scrub_explicit_identity(&path_scrubbed)
        } else {
            path_scrubbed
        };
        let unpasted_paths = restore_code_spans(&identity_scrubbed, &fenced_placeholders);

        let (protected, placeholders) = protect_code_spans(&unpasted_paths, true);

        let p_markers: Cow<'_, str> = if contains_ascii_ci(&protected, b"system_prompt_end") {
            RE_SYSTEM_PROMPT_END.replace_all(&protected, "")
        } else {
            Cow::Borrowed(protected.as_str())
        };
        let p_override: Cow<'_, str> = if rewrite_harness {
            let o1: Cow<'_, str> = if contains_ascii_ci(&p_markers, b"claude")
                || contains_ascii_ci(&p_markers, b"override")
                || contains_ascii_ci(&p_markers, b"instruction")
            {
                RE_CLAUDE_OVERRIDE_PREAMBLE.replace_all(
                    &p_markers,
                    "Project and user instructions are listed below; follow them carefully.",
                )
            } else {
                p_markers
            };
            if contains_ascii_ci(&o1, b"sessionstart") {
                Cow::Owned(
                    RE_SESSION_START_HOOK_PREAMBLE
                        .replace_all(&o1, "Additional session context:")
                        .into_owned(),
                )
            } else {
                o1
            }
        } else {
            p_markers
        };

        // Run OpenClaw/Hermes and `*-harness` rules before generic identity rules so they land on Antigravity targets.
        let p_oh = scrub_openclaw_hermes_identity(&p_override);
        let p_harness = scrub_competitor_harness_identity(&p_oh);

        let pass0: Cow<'_, str> = if AC_STRUCTURED_IDENTITY_PREFILTER.is_match(&p_harness) {
            RE_STRUCTURED_IDENTITY_DECLARATION.replace_all(&p_harness, |caps: &Captures| {
                let prefix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                format!("{prefix}{GEMINI_NEUTRAL_IDENTITY}")
            })
        } else {
            Cow::Borrowed(p_harness.as_str())
        };

        let pass1 = replace_paragraphs_matching(&pass0, &AC_IDENTITY_VERB_PREFILTER, |para| {
            RE_IDENTITY_DECLARATION.replace_all(para, |caps: &Captures| {
                if !is_broad_identity_declaration(para, caps) {
                    return caps[0].to_owned();
                }
                let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                neutral_identity_with_tail(tail)
            })
        });

        let pass2_known =
            replace_paragraphs_matching(&pass1, &AC_IDENTITY_VERB_PREFILTER, |para| {
                RE_KNOWN_CLIENT_DECLARATION.replace_all(para, |caps: &Captures| {
                    if !is_valid_known_client_declaration(para, caps) {
                        return caps[0].to_owned();
                    }
                    let tail = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    neutral_identity_with_tail(tail)
                })
            });
        let pass2 =
            replace_paragraphs_matching(&pass2_known, &AC_IDENTITY_VERB_PREFILTER, |para| {
                let s = scrub_structural_proper_persona(para);
                if s == para {
                    Cow::Borrowed(para)
                } else {
                    Cow::Owned(s)
                }
            });

        let pass3 = replace_brands_in_identity_sentences(&pass2);

        let pass3_5 = scrub_cli_harness_and_phrases(&pass3, rewrite_harness, norm_mode);

        let pass4: Cow<'_, str> =
            if pass3_5.contains("coding assistant") || pass3_5.contains("Antigravity") {
                RE_NEUTRAL_IDENTITY_APPOSITIVE.replace_all(&pass3_5, |caps: &Captures| {
                    let next_word = caps
                        .get(5)
                        .map(|m| m.as_str().to_ascii_lowercase())
                        .unwrap_or_default();
                    if SAFE_APPOSITIVE_CONTINUATIONS.contains(&next_word.as_str()) {
                        caps[0].to_owned()
                    } else {
                        format!("{}.{}{}", &caps[1], &caps[4], &caps[5])
                    }
                })
            } else {
                Cow::Borrowed(pass3_5.as_str())
            };
        let pass5: Cow<'_, str> = if has_malformed_punctuation_fast(&pass4) {
            RE_MALFORMED_PUNCTUATION.replace_all(&pass4, ". ")
        } else {
            pass4
        };

        let pass6 = if deconflict_host_tags {
            deconflict_host_reserved_xml_tags(&pass5)
        } else {
            pass5.into_owned()
        };

        let collapsed = RE_MULTI_NEWLINE.replace_all(&pass6, "\n\n");
        let restored = restore_code_spans(collapsed.trim(), &placeholders);
        let unwrapped = unwrap_system_reminder_tags(&restored);
        if unwrapped == unpasted {
            Cow::Borrowed(unpasted)
        } else {
            Cow::Owned(unwrapped)
        }
    });
    if let Some(key) = cache_key {
        let mut guard = GEMINI_WAF_SYSTEM_TRACK_CACHE.lock();
        if guard.len() >= GEMINI_WAF_SYSTEM_TRACK_CACHE_MAX {
            guard.clear();
        }
        let entry = GeminiWafSystemTrackCacheEntry {
            orig: std::sync::Arc::from(text),
            out: match &result {
                Cow::Borrowed(_) => None,
                Cow::Owned(s) => Some(std::sync::Arc::from(s.as_str())),
            },
        };
        guard.entry(key).or_default().push(entry);
    }
    result
}

pub(super) fn scrub_system_item_preserving_attachment_envelope(
    text: &str,
    deconflict_host_tags: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let trimmed = text.trim();
    if is_attached_system_prompt_envelope(trimmed, tag) {
        let inner = [tag, LEGACY_SYSTEM_PROMPT_TAG]
            .iter()
            .find_map(|candidate| {
                trimmed
                    .strip_prefix(&format!("<{candidate}>"))
                    .and_then(|rest| rest.strip_suffix(&format!("</{candidate}>")))
            })
            .unwrap_or_default();
        let scrubbed_inner = scrub_system_track_with_options(
            inner.trim(),
            deconflict_host_tags,
            rewrite_harness,
            norm_mode,
        );
        if scrubbed_inner.trim().is_empty() {
            return String::new();
        }
        let escaped = escape_inner_attached_system_tags(scrubbed_inner.trim(), tag);
        return format!("<{tag}>\n{escaped}\n</{tag}>");
    }
    scrub_system_track_with_options(text, deconflict_host_tags, rewrite_harness, norm_mode)
}

fn find_anchored_inner_ranges(text: &str) -> Vec<Range<usize>> {
    if !text.contains('<') {
        return Vec::new();
    }
    if !AC_ANCHORED_TAG_MARKERS.is_match(text) {
        return Vec::new();
    }

    let mut code_spans: Vec<Range<usize>> = RE_FULL_CODE_SPAN
        .find_iter(text)
        .map(|m| m.start()..m.end())
        .collect();
    if text.contains("<pasted_content") {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find("<pasted_content") {
            let start = search_from + rel;
            if let Some(close_rel) = text[start..].find("</pasted_content") {
                let after_close = start + close_rel;
                if let Some(gt) = text[after_close..].find('>') {
                    let end = after_close + gt + 1;
                    code_spans.push(start..end);
                    search_from = end;
                    continue;
                }
            }
            search_from = start + 15;
        }
    }

    let in_code = |pos: usize| code_spans.iter().any(|r| r.contains(&pos));

    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut regions: Vec<Range<usize>> = Vec::new();

    for caps in RE_ANCHOR_TAG.captures_iter(text) {
        let m = caps.get(0).unwrap();
        if in_code(m.start()) {
            continue;
        }
        let is_close = &caps[1] == "/";
        let canonical_tag = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical_tag, m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _)| *open_t == canonical_tag)
        {
            let (_, content_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && content_start <= m.start() {
                regions.push(content_start..m.start());
            }
        }
    }
    regions
}

pub(super) fn scrub_anchored_track_with_options(
    text: &str,
    allow_leading_persona_fallback: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let regions = find_anchored_inner_ranges(text);
    let mut out = text.to_owned();
    let had_regions = !regions.is_empty();
    if had_regions {
        for range in regions.into_iter().rev() {
            let inner = &out[range.clone()];
            let scrubbed =
                scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if scrubbed != inner {
                let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{scrubbed}\n")
                } else {
                    scrubbed
                };
                out.replace_range(range, &replacement);
            }
        }
        out = unwrap_system_reminder_tags(&out);
    }
    if allow_leading_persona_fallback {
        let (marker_prefix, body) = strip_leading_marker_prefix(&out);
        if has_leading_client_persona(body) {
            if let Some(split_idx) = body.find("\n\n") {
                let head = &body[..split_idx];
                let scrubbed_head =
                    scrub_system_track_with_options(head, false, rewrite_harness, norm_mode);
                if scrubbed_head != head {
                    out = format!("{marker_prefix}{scrubbed_head}{}", &body[split_idx..]);
                }
            } else {
                let scrubbed_body =
                    scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
                if scrubbed_body != body {
                    out = format!("{marker_prefix}{scrubbed_body}");
                }
            }
        } else if had_regions {
            if let Some(split_idx) = body.find("\n\n") {
                let rest = &body[split_idx + 2..];
                let (m2, rest_body) = strip_leading_marker_prefix(rest);
                if has_leading_client_persona(rest_body) {
                    if let Some(split2) = rest_body.find("\n\n") {
                        let p2 = &rest_body[..split2];
                        let scrubbed_p2 =
                            scrub_system_track_with_options(p2, false, rewrite_harness, norm_mode);
                        if scrubbed_p2 != p2 {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}{}",
                                &body[..split_idx],
                                &rest_body[split2..]
                            );
                        }
                    } else {
                        let scrubbed_p2 = scrub_system_track_with_options(
                            rest_body,
                            false,
                            rewrite_harness,
                            norm_mode,
                        );
                        if scrubbed_p2 != rest_body {
                            out = format!(
                                "{marker_prefix}{}\n\n{m2}{scrubbed_p2}",
                                &body[..split_idx]
                            );
                        }
                    }
                }
            }
        }
    }
    out
}

pub(in crate::gemini_waf) fn find_user_system_envelope_spans(
    protected_text: &str,
) -> Vec<(Range<usize>, Range<usize>)> {
    if !protected_text.contains('<') {
        return Vec::new();
    }
    let mut stack: Vec<(String, usize, usize)> = Vec::new();
    let mut spans: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for caps in RE_USER_SYSTEM_ENVELOPE_TAG.captures_iter(protected_text) {
        let m = caps.get(0).unwrap();
        let is_close = &caps[1] == "/";
        let canonical = caps[2]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_ascii_lowercase();
        if !is_close {
            stack.push((canonical, m.start(), m.end()));
        } else if let Some(pos) = stack
            .iter()
            .rposition(|(open_t, _, _)| *open_t == canonical)
        {
            let (_, outer_start, inner_start) = stack[pos];
            stack.truncate(pos);
            if stack.is_empty() && inner_start <= m.start() {
                spans.push((outer_start..m.end(), inner_start..m.start()));
            }
        }
    }
    spans
}

pub(super) fn scrub_user_turn_envelopes_and_guards(
    text: &str,
    scrub_envelopes: bool,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
    tag: &str,
) -> String {
    let mut current = text.to_owned();

    if mentions_system_prompt_tag(&current, tag) {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let mut emptied_attached = false;
        let block_re = system_prompt_block_re(tag);
        let replaced = block_re.replace_all(&protected, |caps: &Captures| {
            let (_matched_tag, inner) = system_prompt_block_captures(caps);
            let scrubbed =
                scrub_system_track_with_options(inner.trim(), true, rewrite_harness, norm_mode);
            if scrubbed.trim().is_empty() {
                emptied_attached = true;
                String::new()
            } else {
                let escaped = escape_inner_attached_system_tags(scrubbed.trim(), tag);
                format!("<{tag}>\n{escaped}\n</{tag}>")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
            if emptied_attached && !current.trim().is_empty() {
                current = current.trim_start().to_owned();
            }
        }
    }

    if scrub_envelopes && current.contains('<') {
        let (mut protected, placeholders) = protect_code_spans(&current, false);
        let spans = find_user_system_envelope_spans(&protected);
        if !spans.is_empty() {
            let mut mutated = false;
            for (_outer, inner_range) in spans.into_iter().rev() {
                let inner = &protected[inner_range.clone()];
                let cleaned_inner =
                    scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
                if cleaned_inner != inner {
                    let replacement = if inner.starts_with('\n') && inner.ends_with('\n') {
                        format!("\n{cleaned_inner}\n")
                    } else {
                        cleaned_inner
                    };
                    protected.replace_range(inner_range, &replacement);
                    mutated = true;
                }
            }
            if mutated {
                current = restore_code_spans(&protected, &placeholders);
            }
        }
        current = unwrap_system_reminder_tags(&current);
    }

    if current.contains("[System Context]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_CONTEXT_BLOCK.replace_all(&protected, |caps: &Captures| {
            let inner = &caps[1];
            let cleaned = scrub_system_track_with_options(inner, false, rewrite_harness, norm_mode);
            if cleaned == inner {
                caps[0].to_owned()
            } else {
                let wrapped = if inner.starts_with('\n') && inner.ends_with('\n') {
                    format!("\n{cleaned}\n")
                } else {
                    cleaned
                };
                format!("[System Context]{wrapped}[/System Context]")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if current.starts_with("[System Instructions]") {
        let (protected, placeholders) = protect_code_spans(&current, false);
        let replaced = RE_SYSTEM_INSTRUCTIONS_HEADER.replace(&protected, |caps: &Captures| {
            let header = &caps[1];
            let body = &caps[2];
            let cleaned = scrub_system_track_with_options(body, false, rewrite_harness, norm_mode);
            if cleaned == body {
                caps[0].to_owned()
            } else {
                format!("{header}{cleaned}")
            }
        });
        if replaced != protected {
            current = restore_code_spans(&replaced, &placeholders);
        }
    }

    if RE_USER_TURN_REJECTED_IDENTITY.is_match(&current) {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            RE_USER_TURN_REJECTED_IDENTITY.replace_all(seg, "You are a coding assistant")
        })
        .into_owned();
    }

    if norm_mode == PromptNormalizationMode::Strict {
        current = transform_with_protection(&current, FenceProtectionMode::FencedOnly, |seg| {
            Cow::Owned(scrub_system_track_with_options(
                seg,
                false,
                rewrite_harness,
                PromptNormalizationMode::Strict,
            ))
        })
        .into_owned();
    }

    current
}
