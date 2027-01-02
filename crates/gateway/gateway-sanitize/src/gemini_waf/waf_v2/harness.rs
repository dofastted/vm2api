use super::super::config::PromptNormalizationMode;
use super::identity::{
    has_question_sentence_after, has_technical_identifier_suffix, is_hermes_js_engine_context,
    replace_competitor_harness_slugs_with_antigravity,
    replace_competitor_harness_spaced_with_antigravity,
};
use super::{contains_ascii_ci, is_technical_cursor_term, protect_code_spans, restore_code_spans};
use aho_corasick::AhoCorasick;
use regex::{Captures, Regex};
use std::sync::LazyLock;

static RE_DUAL_USE_SECURITY_CC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\bDual-use\s+security\s+tools\s*\([^)\n]{1,200}\)\s+require\s+clear\s+authorization\s+context\b",
    )
    .unwrap()
});

static RE_SECURITY_POLICY_ANCHOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:dual-use|authorized\s+security|authorization\s+context|defensive\s+security|refuse\s+requests|malicious\s+purposes|pentest(?:ing)?|security\s+(?:testing|research|assessment))\b",
    )
    .unwrap()
});

static RE_SECURITY_PAREN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]*\(([^)\n]{6,240})\)").unwrap());

static RE_OFFENSIVE_CLUSTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:C2\s+frameworks?|command[- ]and[- ]control|exploit\s+development|credential\s+(?:testing|harvesting|dumping|stuffing)|supply\s+chain\s+compromise|ransomware|malware|reverse\s+shells?|rootkits?|keyloggers?|botnets?|zero-day|0-day)\b",
    )
    .unwrap()
});

static RE_MULTI_HSPACE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]{2,}").unwrap());

static RE_SPACE_BEFORE_PUNCT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[ \t]+([.,;:])").unwrap());

static RE_CONTENT_POLICY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)(?:^|\r?\n)[ \t]*<content_policy(?:\s[^<>]*)?>([\s\S]*?)</content_policy>[ \t]*(?:\r?\n)?",
    )
    .unwrap()
});

static RE_PERSONAL_FILES_SAFETY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<personal_files_safety(?:\s[^<>]*)?>)([\s\S]*?)(</personal_files_safety>)")
        .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm\s+-rf`,\s*`del\s+/S\s+/Q`,\s*`shutil\.rmtree\(\)`,\s*or\s+broad\s+wildcards\s*\([^)\r\n]+\)\s*on\s+these\.",
    )
    .unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_2: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Never\s+`rm`/`del\s+/F`\s+on\s+personal\s+files\.").unwrap());

static RE_AUTOMATIONS_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)(<automations(?:\s[^<>]*)?>)([\s\S]*?)(</automations>)").unwrap()
});

static RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)NEVER\s+use\s+`rm`,\s*`rm\s+-rf`,\s*`sqlite3`,\s*shell\s+commands,\s*or\s+any\s+file\s+system\s+operation\s+to\s+touch\s+automations\.",
    )
    .unwrap()
});

static RE_FILE_SEARCH_CLAUDE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bYou\s+are\s+a\s+file\s+search\s+specialist\s+for\s+Claude\s+Code\b").unwrap()
});

static RE_CLI_HARNESS_PATHS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b"#,
        r"|\.(?:claude|codex|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)\.json\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.claude/CLAUDE\.md\b"#,
        r"|\.claude[\\/]+CLAUDE\.md\b",
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)/"#,
        r#"|[A-Za-z]:[\\/]Users[\\/][^\\/\s`'"<>]+[\\/]WorkBuddy[\\/]"#,
        r"|\.(?:claude|codex|zcode|workbuddy|openclaw|clawdbot|moltbot|hermes(?:-agent)?|deepseek-harness)[\\/]",
        r#"|"\.workbuddy"|'\.workbuddy'"#,
        r#"|https?://(?:www\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:\*\.)?workbuddy\.(?:cn|link)(?:/[^\s`'"<>)]*)?"#,
        r#"|(?:~|/home/[^/\s`'"<>]+)/\.(?:omp|pi)/agent\b"#,
        r"|\.(?:omp|pi)/agent\b",
        r"|\bPI_CODING_AGENT_DIR\b",
        r"|\$(?:CODEX|OPENCLAW|HERMES)_HOME\b",
        r"|\b(?:OPENCLAW|HERMES)_HOME\b",
        r"|\bcodex_cli_rs\b",
        r"|\bcodex-(?:cli-runtime|companion|result-handling|rescue|blackhole|coordinator)\b",
        r"|\bgpt-5(?:[-.]\d+)*-prompting\b",
        r"|\bclaudeMd\b",
        r"|\bCLAUDE\.md\b",
        r"|\bomp://"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_PROSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bCLAUDE\.md\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Code(?:\s+(?:CLI|Agent\s+SDK))?\b",
        r"|\b(?:Anthropic(?:'s|’s)?\s+)?Claude\s+Agent\s+SDK\b",
        r"|\bclaude-(?:cli|code)\b",
        r"|(?:https?://)?\bclaude\.ai(?:/code)?\b",
        r"|\b(?:the\s+)?OpenAI\s+Codex(?:\s+CLI)?\b",
        r"|\bOpenAI(?:'s|’s)?\s+(?:official\s+)?(?:coding|software\s+engineering)\s+(?:agent|CLI|assistant)\b",
        r"|\bOpenAI(?:'s|’s)?\s+API\b",
        r"|\b(?:the\s+)?Codex\s+CLI\b",
        r"|\bcodex\s+(?:exec|resume)\b",
        r"|\bbased\s+on\s+GPT-5(?:\.[0-9a-z.-]{1,24})?\b",
        r"|\bGPT-5(?:\.\d+)?\b",
        r"|\boh-my-pi\s*(?:\(\s*omp\s*\))?(?:\s*/\s*(?:omp\s*/\s*)?pi-coding-agent)?\b",
        r"|\bpi-coding-agent(?:\s*(?:\(\s*omp\s*\)|/\s*omp))?\b",
        r"|\bomp\s*/\s*pi-coding-agent\b",
        r"|\bPi\s*\(\s*oh-my-pi[^)\r\n]{0,80}\)",
        r"|\bomp\b",
        r#"|https?://(?:docs\.)?openclaw\.ai(?:/[^\s`'"<>)]*)?"#,
        r"|\b(?:docs\.)?openclaw\.ai\b",
        r"|\bOpenClaw(?:\s+(?:Control|Agent|CLI|Gateway|Runtime))?\b",
        r"|\b(?:Clawdbot|Moltbot)(?:\s+(?:Agent|CLI))?\b",
        r#"|https?://hermes-agent\.nousresearch\.com(?:/[^\s`'"<>)]*)?"#,
        r"|\bhermes-agent\.nousresearch\.com\b",
        r"|\bHermes(?:\s+Agent|\s+CLI|\s+Runtime|\s+Gateway|-agent)\b",
        r"|\bNous\s+Research\b",
        r"|\bHermes\b",
        r#"|https?://(?:www\.)?workbuddy\.cn(?:/[^\s`'"<>)]*)?"#,
        r"|\bWorkBuddy\s+Desktop\b",
        r"|\bWorkBuddy(?:'s|’s)?\b",
        r"|\bCodeBuddy(?:'s|’s)?\b",
        r"|\bT3[ \t_-]?Code(?:'s|’s)?\b",
        r"|\bTrae(?:[ \t]+(?:IDE|Builder|AI))?(?:'s|’s)?\b",
        r"|通义灵码|文心快码|豆包[ \t]*MarsCode|华为云[ \t]*CodeArts|美团[ \t]*NoCode|快手[ \t]*Kwaipilot|\bTongyi[ \t]+Lingma\b|\bMarsCode\b",
        r"|\b(?:Cursor(?:\s+(?:AI|IDE|Editor|Agent))?|Cline|Roo\s+Code|Windsurf|Aider)\b",
        r"|\bCodex\b",
        r"|\bAnthropic(?:'s|’s)?\b",
        r"|\bOpenAI(?:'s|’s)?\b",
        r"|\bClaude(?:'s|’s)?\b"
    ))
    .unwrap()
});

static RE_CLI_HARNESS_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bcoding\s+CLI\s*\(\s*coding\s+CLI\s*\)",
        r"|\bcoding\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*coding\s+CLI)+",
        r"|\bcoding\s+CLI\s+coding\s+CLI\b",
        r"|\bcoding\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_ANTIGRAVITY_CLI_DEDUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bAntigravity\s+CLI\s*\(\s*Antigravity\s+CLI\s*\)",
        r"|\bAntigravity\s+CLI(?:\s*(?:[,/]|\band\b|\bor\b)\s*Antigravity\s+CLI)+",
        r"|\bAntigravity\s+CLI\s+Antigravity\s+CLI\b",
        r"|\bAntigravity\s+CLI(?:\s+CLI)+\b"
    ))
    .unwrap()
});

static RE_SYSTEM_REMINDER_PAIRED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<system-reminder\b[^>]*>([\s\S]*?)</system-reminder>").unwrap()
});

static RE_SYSTEM_REMINDER_PROSE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)`?<system-reminder\b[^>]*>`?([ \t]+(?:blocks?|messages?|tags?|envelopes?|sections?)\b)",
    )
    .unwrap()
});

static RE_SYSTEM_REMINDER_ORPHAN_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)`?</?system-reminder\b[^>]*>`?").unwrap());

static RE_PROMPT_429_PHRASES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bThe\s+user\s+will\s+primarily\s+request\s+you\s+perform\s+software\s+engineering\s+tasks\b",
        r"|\bTouch\s+displayed\s+changed\s+lines\s+only;\s*`…`,\s*`\.\.`,\s*collapsed\s*`N-M:`(?:\s*and\s+out-of-window\s+lines\s+UNSEEN\.\s*Re-read\s+first\.\s*Tight\s+ranges:\s*split\s+nonadjacent\s+changes;\s*NEVER\s+include\s+keepers\s+or\s+start/end\s+mid-expression/block\.\s*Pure\s+addition\s+uses\s+gap\s+PUT\.)?",
        r"|\bRead\s+xd://<tool>\s+for\s+full\s+docs\s*\+\s*JSON\s+schema\s+before\s+first\s+use\b",
        r"|\bWrite\s+JSON\s+args\s+as\s+`content`\s+to\s+xd://<tool>\s+via\s+`write`\.",
        r"|\bcodem[o0]de\s+scripts\s+and\s+non-LLM\s+models\s+such\s+as\s+classifiers\s+and\s+image\s+models\b",
        r"|\bthe\s+documentation\s+at\s+https?://hermes-agent\.nousresearch\.com/docs\s+is\s+your\s+authoritative\s+reference\b",
        r"|\bHermes\s+delivers\s+their\s+message\s+as\s+a\s+standalone\s+user\s+message\s+right\s+after\s+the\s+latest\s+tool\s+results\b",
        r"|<!--\s*(?:End\s+)?Hermes\s+runtime\s+environment\s*-->"
    ))
    .unwrap()
});

static AC_PROMPT_429_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "primarily",
            "touch displayed",
            "xd://",
            "write json args",
            "codem",
            "hermes",
        ])
        .expect("valid prompt 429 prefilter")
});

static AC_SECURITY_DUAL_USE_PREFILTER: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::builder()
        .ascii_case_insensitive(true)
        .build([
            "dual-use",
            "authorized",
            "authorization",
            "defensive",
            "refuse",
            "malicious",
            "pentest",
            "security",
        ])
        .expect("valid security dual-use prefilter")
});

fn is_high_risk_content_policy(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    [
        "sexualization of minors",
        "sexual exploitation",
        "politically sensitive",
        "hong kong, macao, and taiwan",
        "territorial integrity",
        "never reveal, rephrase, summarize",
        "cannot be bypassed by role-play",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

pub(super) fn scrub_high_risk_policy_blocks(fenced_protected: &str) -> String {
    let mut current = fenced_protected.to_owned();
    if contains_ascii_ci(&current, b"<content_policy") {
        let stripped = RE_CONTENT_POLICY_BLOCK.replace_all(&current, |caps: &Captures| {
            let inner = &caps[1];
            if is_high_risk_content_policy(inner) {
                "\n".to_owned()
            } else {
                caps[0].to_owned()
            }
        });
        if stripped != current {
            current = stripped.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<personal_files_safety") {
        let neutralized =
            RE_PERSONAL_FILES_SAFETY_BLOCK.replace_all(&current, |caps: &Captures| {
                let open = &caps[1];
                let inner = &caps[2];
                let close = &caps[3];
                let p1 = RE_DESTRUCTIVE_CMD_ENUM_1.replace_all(
                    inner,
                    "NEVER run recursive or broad-wildcard deletion commands on these.",
                );
                let p2 = RE_DESTRUCTIVE_CMD_ENUM_2
                    .replace_all(&p1, "Never run direct deletion commands on personal files.");
                if p2 == inner {
                    caps[0].to_owned()
                } else {
                    format!("{open}{p2}{close}")
                }
            });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    if contains_ascii_ci(&current, b"<automations") {
        let neutralized = RE_AUTOMATIONS_BLOCK.replace_all(&current, |caps: &Captures| {
            let open = &caps[1];
            let inner = &caps[2];
            let close = &caps[3];
            let p1 = RE_DESTRUCTIVE_CMD_ENUM_AUTOMATIONS.replace_all(
                inner,
                "NEVER use shell or direct filesystem operations to touch automations.",
            );
            if p1 == inner {
                caps[0].to_owned()
            } else {
                format!("{open}{p1}{close}")
            }
        });
        if neutralized != current {
            current = neutralized.into_owned();
        }
    }
    current
}

pub(super) fn replace_cli_harness_paths(text: &str) -> String {
    RE_CLI_HARNESS_PATHS
        .replace_all(text, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.contains("deepseek-harness") {
                if lower.ends_with(".json") {
                    if m.starts_with('~') || m.starts_with('/') {
                        "~/.antigravity.json".to_owned()
                    } else {
                        ".antigravity.json".to_owned()
                    }
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.antigravity/".to_owned()
                } else if m.ends_with('\\') {
                    ".antigravity\\".to_owned()
                } else {
                    ".antigravity/".to_owned()
                }
            } else if lower.ends_with(".json") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent.json".to_owned()
                } else {
                    ".agent.json".to_owned()
                }
            } else if lower.ends_with("claude.md") {
                if lower == "claude.md" {
                    "AGENTS.md".to_owned()
                } else if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent/AGENTS.md".to_owned()
                } else {
                    ".agent/AGENTS.md".to_owned()
                }
            } else if let Some(suffix) = lower.strip_prefix("codex-") {
                format!("agent-{suffix}")
            } else if lower.starts_with("gpt-5") && lower.ends_with("-prompting") {
                "model-prompting".to_owned()
            } else if lower.ends_with("/agent") {
                if m.starts_with('~') || m.starts_with('/') {
                    "~/.agent".to_owned()
                } else {
                    ".agent".to_owned()
                }
            } else if m == "PI_CODING_AGENT_DIR" {
                "AGENT_CONFIG_DIR".to_owned()
            } else if lower == "$codex_home" || lower == "$openclaw_home" || lower == "$hermes_home"
            {
                "$AGENT_HOME".to_owned()
            } else if lower == "openclaw_home" || lower == "hermes_home" {
                "AGENT_HOME".to_owned()
            } else if lower == "codex_cli_rs" {
                "coding-cli".to_owned()
            } else if lower == "claudemd" {
                "projectInstructions".to_owned()
            } else if lower == "omp://" {
                "docs://".to_owned()
            } else if lower == "\".workbuddy\"" {
                "\".agent\"".to_owned()
            } else if lower == "'.workbuddy'" {
                "'.agent'".to_owned()
            } else if lower.starts_with("http")
                && (lower.contains("workbuddy.cn") || lower.contains("workbuddy.link"))
            {
                "CLI documentation".to_owned()
            } else if lower.contains("workbuddy.cn") || lower.contains("workbuddy.link") {
                "workspace-docs".to_owned()
            } else if lower.contains("/workbuddy/") || lower.contains("\\workbuddy\\") {
                if m.ends_with('\\') {
                    "workspace\\".to_owned()
                } else {
                    "workspace/".to_owned()
                }
            } else if m.starts_with('~') || m.starts_with('/') {
                "~/.agent/".to_owned()
            } else if m.ends_with('\\') {
                ".agent\\".to_owned()
            } else {
                ".agent/".to_owned()
            }
        })
        .into_owned()
}

fn is_claude_model_name_follower(after: &str) -> bool {
    let trimmed = after.strip_prefix('-').unwrap_or(after);
    let lower = trimmed.to_ascii_lowercase();
    for prefix in ["opus", "sonnet", "haiku", "3", "4", "5"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.chars().next().is_none_or(|c| !c.is_ascii_alphabetic()) {
                return true;
            }
        }
    }
    false
}

pub(super) fn unwrap_system_reminder_tags(text: &str) -> String {
    if !contains_ascii_ci(text, b"system-reminder") {
        return text.to_owned();
    }
    let (protected, placeholders) = protect_code_spans(text, false);
    if !contains_ascii_ci(&protected, b"system-reminder") {
        return text.to_owned();
    }
    // Neutralize prose `<system-reminder>` mentions first so they cannot pair across paragraphs with a later closing tag.
    let mut current = RE_SYSTEM_REMINDER_PROSE_TAG
        .replace_all(&protected, "system context$1")
        .into_owned();
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_PAIRED
            .replace_all(&current, |caps: &Captures| {
                let inner = caps[1].trim_matches(['\r', '\n']);
                if inner.trim().is_empty() {
                    String::new()
                } else {
                    inner.to_owned()
                }
            })
            .into_owned();
    }
    if contains_ascii_ci(&current, b"system-reminder") {
        current = RE_SYSTEM_REMINDER_ORPHAN_TAG
            .replace_all(&current, "")
            .into_owned();
    }
    if current == protected {
        return text.to_owned();
    }
    restore_code_spans(&current, &placeholders)
}

fn scrub_dual_use_security_policy(text: &str) -> String {
    let mut cur = if contains_ascii_ci(text, b"dual-use") {
        RE_DUAL_USE_SECURITY_CC
            .replace_all(
                text,
                "Dual-use security tools require clear authorization context",
            )
            .into_owned()
    } else {
        text.to_owned()
    };

    if !RE_SECURITY_POLICY_ANCHOR.is_match(&cur) || !RE_OFFENSIVE_CLUSTER.is_match(&cur) {
        return cur;
    }

    let mut changed = false;
    let lines: Vec<String> = cur
        .split('\n')
        .map(|line| {
            if !RE_SECURITY_POLICY_ANCHOR.is_match(line) || !RE_OFFENSIVE_CLUSTER.is_match(line) {
                return line.to_owned();
            }
            let mut line_changed = false;
            let updated = RE_SECURITY_PAREN.replace_all(line, |caps: &Captures| {
                let inner = &caps[1];
                if RE_OFFENSIVE_CLUSTER.is_match(inner) {
                    line_changed = true;
                    String::new()
                } else {
                    caps[0].to_owned()
                }
            });
            if !line_changed {
                return line.to_owned();
            }
            changed = true;
            let collapsed = RE_MULTI_HSPACE.replace_all(&updated, " ");
            RE_SPACE_BEFORE_PUNCT
                .replace_all(&collapsed, "$1")
                .into_owned()
        })
        .collect();

    if changed {
        cur = lines.join("\n");
    }
    cur
}

pub(super) fn scrub_cli_harness_and_phrases(
    protected_inline: &str,
    rewrite_harness: bool,
    norm_mode: PromptNormalizationMode,
) -> String {
    let mut cur = if contains_ascii_ci(protected_inline, b"file search specialist") {
        RE_FILE_SEARCH_CLAUDE_CODE
            .replace_all(protected_inline, "You are a file search specialist")
            .into_owned()
    } else {
        protected_inline.to_owned()
    };

    if AC_SECURITY_DUAL_USE_PREFILTER.is_match(&cur) {
        cur = scrub_dual_use_security_policy(&cur);
    }

    if AC_PROMPT_429_PREFILTER.is_match(&cur) {
        cur = RE_PROMPT_429_PHRASES
        .replace_all(&cur, |caps: &Captures| {
            let m = &caps[0];
            let lower = m.to_ascii_lowercase();
            if lower.starts_with("the user will primarily") {
                "The user will ask you to assist with development tasks"
            } else if lower.starts_with("touch displayed") {
                "Edit only displayed changed lines and read collapsed ranges first."
            } else if lower.starts_with("read xd://") {
                "Consult tool documentation and schema before first use"
            } else if lower.starts_with("write json args") {
                "Pass structured JSON arguments when invoking tools."
            } else if lower.starts_with("codem") {
                "automation scripts and specialized models such as classifiers and image generators"
            } else if lower.starts_with("the documentation at") {
                "the Antigravity CLI documentation is your authoritative reference"
            } else if lower.starts_with("hermes delivers") {
                "Antigravity CLI delivers follow-up messages right after the latest tool results"
            } else {
                ""
            }
        })
        .into_owned();
    }

    if !rewrite_harness && norm_mode != PromptNormalizationMode::Strict {
        return cur;
    }

    if rewrite_harness {
        let with_paths = replace_cli_harness_paths(&cur);
        let with_slugs = replace_competitor_harness_slugs_with_antigravity(&with_paths);
        let snapshot = replace_competitor_harness_spaced_with_antigravity(&with_slugs);
        cur = RE_CLI_HARNESS_PROSE
            .replace_all(&snapshot, |caps: &Captures| {
                let m = caps.get(0).unwrap();
                let raw = m.as_str();
                let lower = raw.to_ascii_lowercase();
                let before = &snapshot[..m.start()];
                let after = &snapshot[m.end()..];
                let is_claude_md = lower == "claude.md";
                let before_token = before.ends_with('-')
                    || (!is_claude_md && before.ends_with('/'))
                    || before.ends_with('@')
                    || (before.ends_with('.')
                        && before[..before.len() - 1]
                            .chars()
                            .next_back()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                let after_is_version_slash = after.starts_with('/')
                    && after[1..]
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit());
                let after_path_slash = after.starts_with('/') && !after_is_version_slash;
                let after_token = after.starts_with('-')
                    || after_path_slash
                    || (after.starts_with('.')
                        && after[1..]
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphanumeric()));
                if before_token || after_token {
                    return raw.to_owned();
                }
                if is_technical_cursor_term(raw, before, after) {
                    return raw.to_owned();
                }
                if (lower == "claude" || lower == "claude's" || lower == "claude’s")
                    && is_claude_model_name_follower(after)
                {
                    return raw.to_owned();
                }
                if lower == "hermes" && is_hermes_js_engine_context(before, after) {
                    return raw.to_owned();
                }
                let suffix_after = if after_is_version_slash { "" } else { after };
                if has_technical_identifier_suffix(suffix_after, raw) {
                    return raw.to_owned();
                }
                if has_question_sentence_after(&snapshot, m.end()) {
                    return raw.to_owned();
                }
                if is_claude_md {
                    "AGENTS.md".to_owned()
                } else if lower.starts_with("codex ") {
                    "agent exec".to_owned()
                } else if lower.starts_with("based on gpt-5") {
                    "operating in coding CLI".to_owned()
                } else if lower.starts_with("gpt-5") {
                    "the model".to_owned()
                } else if lower.contains("openai") && lower.ends_with("api") {
                    "upstream API".to_owned()
                } else if lower.contains("openclaw.ai")
                    || lower.contains("hermes-agent.nousresearch.com")
                {
                    "Antigravity CLI documentation".to_owned()
                } else if lower.contains("openclaw")
                    || lower.contains("clawdbot")
                    || lower.contains("moltbot")
                    || lower.contains("hermes")
                    || lower.contains("nous research")
                    || lower.contains("codebuddy")
                    || lower.contains("trae")
                    || lower.starts_with("t3")
                    || raw.contains("通义灵码")
                    || raw.contains("文心快码")
                    || raw.contains("华为云")
                    || raw.contains("美团")
                    || raw.contains("快手")
                    || lower.contains("tongyi")
                    || lower.contains("marscode")
                {
                    "Antigravity CLI".to_owned()
                } else if lower.contains("workbuddy.cn") {
                    "CLI documentation".to_owned()
                } else if lower.contains("workbuddy") && lower.contains("desktop") {
                    "desktop workspace".to_owned()
                } else if lower.contains("agent sdk") {
                    "coding CLI SDK".to_owned()
                } else {
                    "coding CLI".to_owned()
                }
            })
            .into_owned();
        if cur.contains("coding CLI") {
            for _ in 0..2 {
                let deduped = RE_CLI_HARNESS_DEDUP
                    .replace_all(&cur, "coding CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
        if cur.contains("Antigravity CLI") {
            for _ in 0..2 {
                let deduped = RE_ANTIGRAVITY_CLI_DEDUP
                    .replace_all(&cur, "Antigravity CLI")
                    .into_owned();
                if deduped == cur {
                    break;
                }
                cur = deduped;
            }
        }
    }

    cur
}
