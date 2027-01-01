//! Use `(?i-u:...)` on ASCII literals so Unicode folding never maps U+017F->s or U+212A->k.

use regex::Regex;
use std::sync::LazyLock;

const WS: &str = r"\t\n\x0B\x0C\r \u{A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";
const WS_NO_LT: &str =
    r"\t\x0B\x0C \u{A0}\u{1680}\u{2000}-\u{200A}\u{202F}\u{205F}\u{3000}\u{FEFF}";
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

pattern!(
    UUID_ANY_CASE,
    r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$"
);
pattern!(
    UA_VERSION,
    r"^(?i-u:claude-cli)/([0-9]+\.[0-9]+\.[0-9]+)(?:[{WS}]|$)"
);
pattern!(CLAUDE_CLI_UA, r"^(?i-u:claude-cli)/[0-9]+\.[0-9]+\.[0-9]+");
pattern!(
    BILLING_VERSION,
    r"(?i-u:x-anthropic-billing-header):[^\n]*(?-u:\b)(?i-u:cc_version)=([0-9]+\.[0-9]+\.[0-9]+)"
);
pattern!(
    BILLING_LINE,
    r"^x-anthropic-billing-header: cc_version=([0-9]+\.[0-9]+\.[0-9]+)\.[0-9a-f]+; cc_entrypoint=[a-z0-9-]+;(?: (?:cch|cc_(?:workload|is_subagent|prev_req|prompt_id|turn_origin|prompt_index|turn_index|gateway|project|project_src|prev_msg|prev_prompt_index|prev_turn_index|dispatch_entrypoint))=[^;{WS}]+;){0,16}$"
);

pattern!(
    WEB_FETCH_CHUNK_PREFIX,
    r"^The content below is one part of a longer page: it starts [0-9]+ characters into the page's [0-9]+\.\n\nWeb page content:\n---\n"
);

pattern!(
    SDK_TITLE_WITH_TOOL_SUMMARY,
    r"^<tools-used-before-summary>[^<{LT}]{0,4000}</tools-used-before-summary>\n<session>"
);

pattern!(MOZILLA_PREFIX, r"^Mozilla/5\.0 ");
pattern!(
    CLAUDE_APP_VERSION,
    r"(?-u:\b)Claude/[0-9]+\.[0-9]+\.[0-9]+(?-u:\b)"
);
pattern!(
    ELECTRON_VERSION,
    r"(?-u:\b)Electron/[0-9]+\.[0-9]+\.[0-9]+(?-u:\b)"
);
pattern!(PROBE_MODEL, r"^claude-(?:haiku|sonnet|opus)-[a-z0-9.-]+$");
pattern!(TITLE_MODEL, r"^claude-[a-z]+-[a-z0-9.-]+$");

pattern!(
    OMP_ROLE_LINE,
    r"(?:^|[{LT}])(?i-u:you are omp)['’](?i-u:s trusted coding assistant)\.?[{WSNL}]*(?:[{LT}]|$)"
);
pattern!(SYSTEM_CONVENTIONS, r"(?i-u:<system-conventions>)");
pattern!(WORKSTATION, r"(?i-u:<workstation>)");
pattern!(OH_MY_PI, r"(?i-u:oh my pi)");
pattern!(ROLE_HEADING, r"(?:^|[{LT}])ROLE[{WS}]*\n[{WS}]*=");
pattern!(PROJECT_HEADING, r"(?:^|[{LT}])PROJECT[{WS}]*\n[{WS}]*=");
pattern!(
    HARNESS_NAME,
    r"(?-u:\b)(?i-u:oh my pi|pi coding harness|omp coding harness)(?-u:\b)"
);
pattern!(
    ENTRYPOINT_LOCAL_AGENT,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:local-agent)"
);
pattern!(UA_LOCAL_AGENT, r"[ (,]local-agent[,)]");
pattern!(UA_AGENT_SDK, r"[ (,]agent-sdk/[0-9]+\.[0-9]+\.[0-9]+[,)]");
pattern!(
    UA_SDK_PY,
    r"^(?i-u:claude-cli)/[0-9]+\.[0-9]+\.[0-9]+ \((?i-u:external), (?i-u:sdk-py)(?:,[{WSNL}]*(?i-u:agent-sdk(?:-python)?|client-app|workload)/[^{WS},)]+)*\)$"
);
pattern!(SEMVER, r"^[0-9]+\.[0-9]+\.[0-9]+$");
pattern!(
    BILLING_SUBAGENT,
    r"(?:^|[{WS}:;])(?i-u:cc_is_subagent=true)[{WSNL}]*(?:;|$)"
);
pattern!(BILLING_CCH_ZERO, r"(?-u:\b)(?i-u:cch)=00000(?:;|[{WS}]|$)");
pattern!(
    OFFICIAL_MCP_TOOL,
    r"^mcp__[A-Za-z0-9_-]+__[A-Za-z0-9_.:-]+$"
);
pattern!(
    VERSIONED_SERVER_TOOL_TYPE,
    r"^(?:(?:web_search|web_fetch|code_execution|text_editor|computer|bash|memory|advisor)_[0-9]+|tool_search_tool_[a-z0-9_]+|str_replace_based_edit_tool)$"
);

pattern!(
    OFFICIAL_ENTRYPOINT,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:cli|sdk-cli|sdk-ts|sdk-py|vscode|cowork|desktop|claude-vscode|claude-desktop(?:-3p)?)(?-u:\b)"
);
pattern!(
    ENTRYPOINT_LOCAL_AGENT_WORD,
    r"(?i-u:cc_entrypoint)[{WS}]*=[{WS}]*(?i-u:local-agent)(?-u:\b)"
);
pattern!(
    IDENTITY_VARIANT,
    r"(?i-u:you are claude code)(?-u:\b)|(?i-u:claude agent sdk)"
);
pattern!(
    BILLING_HEADER_START,
    r"^[{WS}]*(?i-u:x-anthropic-billing-header):"
);
pattern!(
    BILLING_HEADER_ANYWHERE,
    r"(?i-u:x-anthropic-billing-header)"
);
pattern!(ENTRYPOINT_FIELD, r"(?i-u:cc_entrypoint)=");
pattern!(
    INTERACTIVE_AGENT,
    r"(?i-u:you are an interactive agent that helps users with software engineering tasks)"
);

pattern!(
    LENIENT_LEGACY_USER_ID,
    r"^user_([^{LT}]*?)_account_([^{LT}]*?)_session_([^{LT}]*)$"
);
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

pattern!(
    RELAY_HEADER,
    r"^v1\.([0-9]{10})\.([a-f0-9]{32})\.(claude_code|claude_desktop|omp|desktop_probe)\.([a-f0-9]{64})$"
);

pattern!(POOL_ID, r"^pool_[a-f0-9]{8}$");
