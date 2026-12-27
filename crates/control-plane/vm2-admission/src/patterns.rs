//! The Node admission regexes, translated to the `regex` crate with ECMAScript semantics spelled out.
//!
//! Translation rules (all Node patterns here are non-`u`):
//! * `\d` -> `[0-9]`; `\s` -> the ECMAScript whitespace class [`WS`]; `\b` -> `(?-u:\b)` (ASCII word chars).
//! * `i` -> `(?i-u:...)` around ASCII literals only: non-`u` JS case folding never maps a non-ASCII char to an
//!   ASCII letter, while Unicode folding would let U+017F match `s` and U+212A match `k`.
//! * `m` flag `^` -> `(?:^|[LT])`, `\s*$` -> `[WS minus LT]*(?:[LT]|$)` (every use is a boolean `test`, so a
//!   consumed terminator is equivalent to the assertion); `.` -> `[^LT]`.
//! * Lookaheads (`(?=[,)])`) are consumed instead; only `test()` is ever asked of them.

use regex::Regex;
use std::sync::LazyLock;

/// ECMAScript `\s` (WhiteSpace + LineTerminator), as the body of a character class.
const WS: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";
/// ECMAScript `\s` without the line terminators.
const WS_NO_LT: &str =
    r"\t\x0B\x0C \u{A0}\u{1680}\u{2000}-\u{200A}\u{202F}\u{205F}\u{3000}\u{FEFF}";
/// ECMAScript `LineTerminator`.
const LT: &str = r"\n\r\u{2028}\u{2029}";

fn re(pattern: &str) -> Regex {
    let pattern = pattern
        .replace("{WS}", WS)
        .replace("{WSNL}", WS_NO_LT)
        .replace("{LT}", LT);
    Regex::new(&pattern).unwrap_or_else(|e| panic!("bad admission pattern {pattern}: {e}"))
}

macro_rules! pattern {
    ($name:ident, $src:expr) => {
        pub static $name: LazyLock<Regex> = LazyLock::new(|| re($src));
    };
}

// claude-code-only.mjs:22 UUID_RE /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i
pattern!(
    UUID_ANY_CASE,
    r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"
);
// claude-code-only.mjs:23 UA_VERSION_RE /^claude-cli\/(\d+\.\d+\.\d+)(?:\s|$)/i
pattern!(
    UA_VERSION,
    r"^(?i-u:claude-cli)/([0-9]+\.[0-9]+\.[0-9]+)(?:[{WS}]|$)"
);
// official-claude-ua.mjs:15 CLAUDE_CLI_UA_RE /^claude-cli\/\d+\.\d+\.\d+/i
pattern!(CLAUDE_CLI_UA, r"^(?i-u:claude-cli)/[0-9]+\.[0-9]+\.[0-9]+");
// claude-code-only.mjs:24 BILLING_VERSION_RE /x-anthropic-billing-header:[^\n]*\bcc_version=(\d+\.\d+\.\d+)/gi
pattern!(
    BILLING_VERSION,
    r"(?i-u:x-anthropic-billing-header):[^\n]*(?-u:\b)(?i-u:cc_version)=([0-9]+\.[0-9]+\.[0-9]+)"
);
// claude-code-only.mjs:30 BILLING_LINE_RE (no flags; [^;\s] uses the JS \s)
pattern!(
    BILLING_LINE,
    r"^x-anthropic-billing-header: cc_version=([0-9]+\.[0-9]+\.[0-9]+)\.[0-9a-f]+; cc_entrypoint=[a-z0-9-]+;(?: (?:cch|cc_(?:workload|is_subagent|prev_req|prompt_id|turn_origin|prompt_index|turn_index|gateway|project|project_src|prev_msg|prev_prompt_index|prev_turn_index|dispatch_entrypoint))=[^;{WS}]+;){0,16}$"
);

// Later WebFetch chunks prepend their position to the page marker (#5270).
pattern!(
    WEB_FETCH_CHUNK_PREFIX,
    r"^The content below is one part of a longer page: it starts [0-9]+ characters into the page's [0-9]+\.\n\nWeb page content:\n---\n"
);

// Agent SDK title calls may prepend one tool summary to the session (#4929).
pattern!(
    SDK_TITLE_WITH_TOOL_SUMMARY,
    r"^<tools-used-before-summary>[^<{LT}]{0,4000}</tools-used-before-summary>\n<session>"
);

// claude-code-only.mjs:62-64,268 Desktop Electron UA
pattern!(MOZILLA_PREFIX, r"^Mozilla/5\.0 ");
pattern!(
    CLAUDE_APP_VERSION,
    r"(?-u:\b)Claude/[0-9]+\.[0-9]+\.[0-9]+(?-u:\b)"
);
pattern!(
    ELECTRON_VERSION,
    r"(?-u:\b)Electron/[0-9]+\.[0-9]+\.[0-9]+(?-u:\b)"
);
// claude-code-only.mjs:71 probe model
pattern!(PROBE_MODEL, r"^claude-(?:haiku|sonnet|opus)-[a-z0-9.-]+$");
// claude-code-only.mjs:273 title model
pattern!(TITLE_MODEL, r"^claude-[a-z]+-[a-z0-9.-]+$");

// crs-persona.mjs:1664-1690 oh-my-pi / omp markers
// /^You are omp['’]s trusted coding assistant\.?\s*$/mi
pattern!(
    OMP_ROLE_LINE,
    r"(?:^|[{LT}])(?i-u:you are omp)['’](?i-u:s trusted coding assistant)\.?[{WSNL}]*(?:[{LT}]|$)"
);
// /<system-conventions>/i
pattern!(SYSTEM_CONVENTIONS, r"(?i-u:<system-conventions>)");
// /<workstation>/i
pattern!(WORKSTATION, r"(?i-u:<workstation>)");
// /Oh My Pi/i
pattern!(OH_MY_PI, r"(?i-u:oh my pi)");
// /^ROLE\s*\n\s*=+/m and /^PROJECT\s*\n\s*=+/m
pattern!(ROLE_HEADING, r"(?:^|[{LT}])ROLE[{WS}]*\n[{WS}]*=");
pattern!(PROJECT_HEADING, r"(?:^|[{LT}])PROJECT[{WS}]*\n[{WS}]*=");
// /\b(?:oh my pi|pi coding harness|omp coding harness)\b/i
pattern!(
    HARNESS_NAME,
    r"(?-u:\b)(?i-u:oh my pi|pi coding harness|omp coding harness)(?-u:\b)"
);
// /cc_entrypoint\s*=\s*local-agent/i
pattern!(
    ENTRYPOINT_LOCAL_AGENT,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:local-agent)"
);
// /[ (,]local-agent(?=[,)])/
pattern!(UA_LOCAL_AGENT, r"[ (,]local-agent[,)]");
// /[ (,]agent-sdk\/\d+\.\d+\.\d+(?=[,)])/
pattern!(UA_AGENT_SDK, r"[ (,]agent-sdk/[0-9]+\.[0-9]+\.[0-9]+[,)]");
// Python Agent SDK UA (`ua_entrypoint == "sdk-py"`, aligned with gateway-proto `STRICT_CLAUDE_CLI_UA_RE`)
pattern!(
    UA_SDK_PY,
    r"^(?i-u:claude-cli)/[0-9]+\.[0-9]+\.[0-9]+ \((?i-u:external), (?i-u:sdk-py)(?:,[{WSNL}]*(?i-u:agent-sdk(?:-python)?|client-app|workload)/[^{WS},)]+)*\)$"
);
// /^\d+\.\d+\.\d+$/
pattern!(SEMVER, r"^[0-9]+\.[0-9]+\.[0-9]+$");
// Billing header subagent flag & unsealed cch placeholder
pattern!(
    BILLING_SUBAGENT,
    r"(?:^|[{WS}:;])(?i-u:cc_is_subagent=true)[{WSNL}]*(?:;|$)"
);
pattern!(BILLING_CCH_ZERO, r"(?-u:\b)(?i-u:cch)=00000(?:;|[{WS}]|$)");
// Official MCP and versioned server tool identifiers (aligned with gateway-proto inbound.rs)
pattern!(
    OFFICIAL_MCP_TOOL,
    r"^mcp__[A-Za-z0-9_-]+__[A-Za-z0-9_.:-]+$"
);
pattern!(
    VERSIONED_SERVER_TOOL_TYPE,
    r"^(?:(?:web_search|web_fetch|code_execution|text_editor|computer|bash|memory|advisor)_[0-9]+|tool_search_tool_[a-z0-9_]+|str_replace_based_edit_tool)$"
);

// crs-persona.mjs:147 OFFICIAL_CC_ENTRYPOINT_RE and :294 local-agent exclusion
pattern!(
    OFFICIAL_ENTRYPOINT,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:cli|sdk-cli|sdk-ts|sdk-py|vscode|cowork|desktop|claude-vscode|claude-desktop(?:-3p)?)(?-u:\b)"
);
pattern!(
    ENTRYPOINT_LOCAL_AGENT_WORD,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:local-agent)(?-u:\b)"
);
// crs-persona.mjs:149 OFFICIAL_CC_IDENTITY_VARIANT_RE /You are Claude Code\b|Claude Agent SDK/i
pattern!(
    IDENTITY_VARIANT,
    r"(?i-u:you are claude code)(?-u:\b)|(?i-u:claude agent sdk)"
);
// crs-persona.mjs:1709 /^\s*x-anthropic-billing-header:/i
pattern!(
    BILLING_HEADER_START,
    r"^[{WS}]*(?i-u:x-anthropic-billing-header):"
);
// crs-persona.mjs:1747 systemHasOfficialBillingBlock: /x-anthropic-billing-header/i and /cc_entrypoint=/i
pattern!(
    BILLING_HEADER_ANYWHERE,
    r"(?i-u:x-anthropic-billing-header)"
);
pattern!(ENTRYPOINT_FIELD, r"(?i-u:cc_entrypoint)=");
// crs-persona.mjs:1112 /You are an interactive agent that helps users with software engineering tasks/i
pattern!(
    INTERACTIVE_AGENT,
    r"(?i-u:you are an interactive agent that helps users with software engineering tasks)"
);

// identity-rewrite.mjs:783 /^user_(.*?)_account_(.*?)_session_(.*)$/
pattern!(
    LENIENT_LEGACY_USER_ID,
    r"^user_([^{LT}]*?)_account_([^{LT}]*?)_session_([^{LT}]*)$"
);
// official-cc-verifier.mjs:44-50
pattern!(
    STRICT_LEGACY_USER_ID,
    r"^user_([0-9a-f]{64})_account_([0-9a-f-]{0,36})_session_([0-9a-f-]{36})$"
);
pattern!(HEX64_LOWER, r"^[0-9a-f]{64}$");
pattern!(
    UUIDV4_LOWER,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$"
);
pattern!(
    UUID_ANY_LOWER,
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
);

// blocked-clients.mjs:26-39
pattern!(
    OPENCLAW_RUNNING_INSIDE,
    r"(?-u:\b)(?i-u:running inside openclaw)(?-u:\b)"
);
pattern!(
    OPENCLAW_CONTROL_HEADING,
    r"(?:^|[{LT}])## OpenClaw Control(?-u:\b)"
);
pattern!(
    OPENCLAW_SCHEMA,
    r#""schema"[{WS}]*:[{WS}]*"openclaw\.inbound_meta\."#
);
pattern!(OPENCLAW_DOCS, r"(?-u:\b)(?i-u:docs\.openclaw\.ai)(?-u:\b)");
pattern!(
    T3_RUNTIME_INFO,
    r"(?i-u:<runtime_info>)[{WS}]*(?i-u:in case you're asked:)[{WS}]*(?i-u:you are running in t3 code through the claude code harness\.)"
);
pattern!(
    T3_ORCHESTRATION_HEADING,
    r"(?:^|[{LT}])## T3 Code orchestration[{WSNL}]*(?:[{LT}]|$)"
);

// client-admission-relay.mjs:30
pattern!(
    RELAY_HEADER,
    r"^v1\.([0-9]{10})\.([a-f0-9]{32})\.(claude_code|claude_desktop|omp|desktop_probe)\.([a-f0-9]{64})$"
);

// key-scope.mjs:96 poolIdOf
pattern!(POOL_ID, r"^pool_[a-f0-9]{8}$");
