//! VM / KVM environment home-directory path unification (`home_path_unify`).
//!
//! Performs deterministic, bidirectional 2-layer home-directory normalization in the gateway
//! pre-dispatch rectification layer for managed VM / KVM execution slots (`CcNativeCrag`,
//! `CcNativeShm`, `CodexOAuth`, `GeminiCrag`), leaving direct API endpoints (`ApiDirect`,
//! `GoogleAiPlan`) 100% exempt:
//!
//! - **Inbound**: detects caller user home roots across macOS (`/Users/<user>`), Linux
//!   (`/home/<user>`), Windows (`C:\Users\<user>`, `C:/Users/<user>`, `C:\\Users\\<user>`,
//!   `file:///C:/Users/<user>`, Git Bash `/c/Users/<user>`, Cygwin `/cygdrive/c/Users/<user>`),
//!   and Windows WSL (`/mnt/<drive>/Users/<user>`, `\\wsl$\<distro>\home\<user>`,
//!   `\\wsl.localhost\<distro>\home\<user>`, plus non-Users Windows drives `D:\...` and WSL
//!   single-letter mounts `/mnt/x/...`) in a single non-cascading pass across `system` / `<env>` /
//!   `# Environment`, conversation items, tool call args, tool results, and tool descriptions,
//!   replacing ONLY the 2-layer home root with the target VM/KVM slot's OS account directory
//!   (`/home/<slot_user>` on Linux, `/Users/<slot_user>` on macOS, `C:\Users\<slot_user>` on
//!   Windows) and aligning cross-OS path separators and `# Environment` `Platform:`.
//! - **Outbound**: records all bidirectional mappings (plus JSON-escaped & forward-slash variants
//!   and `.claude/projects/<slug>` memory directories) into `draft.id_map`, so streaming SSE
//!   (`SseStreamProcessor` / `SseRedactionRestorer`) and non-streaming JSON responses restore
//!   `<slot_home>` back to the caller's exact path across text, thinking, and tool calls.
//! - **Incremental / Continuous Requests**: carries bounded per-session+slot bindings
//!   (`HomePathSessionState`) so subsequent full-history or delta-only (`previous_response_id`)
//!   turns reuse identical slot allocations and still restore responses even when a follow-up
//!   delta contains no paths.

use gateway_ir::{
    AttemptDraft, CwdOsFamily, FenceProtectionMode, FlatBlock, FlatTextVisitor,
    HomePathBindingKind, HomePathBindingRecord, HomePathSessionState, SealedBlob, SlotContext,
    TargetChannel, TextSlotKind, TextVisitorScope, VendorProto, detect_cwd_os_family,
    extract_caller_cwd_from_draft, is_anthropic_opaque_tool_block,
    is_anthropic_opaque_tool_result_block, is_anthropic_opaque_tool_use_block,
    is_responses_local_tool_item, validate_caller_cwd,
};
use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::LazyLock;

static RE_ENV_PLATFORM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)^([ \t]*(?:[-*]\s*)?Platform:[ \t]*)(linux|darwin|win32|windows|macos)([ \t]*(?:$|</|\r|\n))",
    )
    .expect("valid platform regex")
});

/// `\\wsl.localhost\<distro>\mnt\<drive>\Users\<user>` (and `\\wsl$`, `\\?\UNC\...`, `//`, `\\\\`, `file://`).
static RE_WSL_UNC_MNT_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\\\\\\\\[?]\\\\UNC\\\\|\\\\[?]\\UNC\\|\\\\\\\\|\\\\|//)(wsl(?:\.localhost|\$))(\\\\|\\|/)([^\\/\s"'`<>),;\r\n]+)(\\\\|\\|/)mnt(\\\\|\\|/)([a-z])(\\\\|\\|/)Users(\\\\|\\|/)([\p{L}\p{M}\p{N}._-]+)|(wsl(?:\.localhost|\$))/([^\\/\s"'`<>),;\r\n]+)/mnt/([a-z])/Users/([\p{L}\p{M}\p{N}._-]+))"#,
    )
    .expect("valid wsl unc mnt home regex")
});

/// `\\wsl.localhost\<distro>\home\<user>`, `\\wsl$\<distro>\home\<user>`,
/// `\\?\UNC\wsl.localhost\<distro>\home\<user>`, `//wsl.localhost/<distro>/home/<user>`,
/// JSON-escaped `\\\\wsl...`, and `\\wsl...\<distro>\root`.
static RE_WSL_UNC_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\\\\\\\\[?]\\\\UNC\\\\|\\\\[?]\\UNC\\|\\\\\\\\|\\\\|//)(wsl(?:\.localhost|\$))(\\\\|\\|/)([^\\/\s"'`<>),;\r\n]+)(\\\\|\\|/)(?:home(\\\\|\\|/)([\p{L}\p{M}\p{N}._-]+)|root)|(wsl(?:\.localhost|\$))/([^\\/\s"'`<>),;\r\n]+)/(?:home/([\p{L}\p{M}\p{N}._-]+)|root))"#,
    )
    .expect("valid wsl unc home regex")
});

/// Non-home WSL UNC root: `\\wsl.localhost\<distro>\<path>` or `\\wsl$\<distro>\<path>` (and `\\?\UNC\...`, `//`, `\\\\`).
static RE_WSL_UNC_OTHER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(?:(\\\\\\\\[?]\\\\UNC\\\\|\\\\[?]\\UNC\\|\\\\\\\\|\\\\|//)(wsl(?:\.localhost|\$))(\\\\|\\|/)([^\\/\s"'`<>),;\r\n]+)|(wsl(?:\.localhost|\$))/([^\\/\s"'`<>),;\r\n]+))"#,
    )
    .expect("valid wsl unc other regex")
});

/// WSL mount of Windows user home: `/mnt/<drive>/Users/<user>`.
static RE_WSL_MNT_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)/mnt/([a-z])/Users/([\p{L}\p{M}\p{N}._-]+)"#)
        .expect("valid wsl mnt home regex")
});

/// WSL single-letter Windows drive mount: `/mnt/<drive>` followed by `/<segment>`.
static RE_WSL_MNT_DRIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)/mnt/([a-z])(?:/[^\s"'`<>),;\r\n/]|$)"#).expect("valid wsl mnt drive regex")
});

/// Windows Git Bash / MSYS2 / Cygwin home: `/cygdrive/<drive>/Users/<user>` (case-insensitive)
/// or `/<drive>/Users/<user>` (case-sensitive `/Users/` so single-letter lowercase REST routes
/// like `/v/users/profile` or `/a/users/me` are never rewritten).
static RE_MSYS_CYGWIN_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:/(?i:cygdrive)/([A-Za-z])/(?i:Users)/([\p{L}\p{M}\p{N}._-]+)|/([A-Za-z])/Users/([\p{L}\p{M}\p{N}._-]+))"#,
    )
    .expect("valid msys/cygwin home regex")
});

/// Cygwin single-letter non-Users Windows drive path: `/cygdrive/<drive>` followed by `/<segment>`.
static RE_CYGDRIVE_DRIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)/cygdrive/([a-z])(?:/[^\s"'`<>),;\r\n/]|$)"#)
        .expect("valid cygdrive drive regex")
});

/// Windows native user home: `C:\Users\<user>`, `C:/Users/<user>`, `C:\\Users\\<user>`,
/// and extended-length `\\?\C:\Users\<user>` / JSON `\\\\?\\C:\\Users\\<user>`.
static RE_WIN_USER_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)(\\\\\\\\[?]\\\\|\\\\[?]\\)?([a-z]):(\\{1,64}|/)Users(\\{1,64}|/)([\p{L}\p{M}\p{N}._-]+)"#,
    )
    .expect("valid win user home regex")
});

/// Windows non-Users drive path: `D:\work\...`, `X:/vm2api/...`, `D:\\work\\...`,
/// and extended-length `\\?\D:\work\...` / JSON `\\\\?\\D:\\work\\...`.
static RE_WIN_NON_USER_DRIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)(\\\\\\\\[?]\\\\|\\\\[?]\\)?([a-z]):(\\\\|\\|/)([^\\/\s"'`<>),;\r\n]+)"#)
        .expect("valid win drive regex")
});

/// macOS user home: `/Users/<user>` (case-sensitive `/Users/` so lowercase REST routes like
/// `/users/profile`, `/users/me`, or `/users/123/sessions` are never rewritten).
static RE_MAC_USER_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/Users/([\p{L}\p{M}\p{N}._-]+)"#).expect("valid mac home regex")
});

/// Linux user home: `/home/<user>`.
static RE_LINUX_USER_HOME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/home/([\p{L}\p{M}\p{N}._-]+)"#).expect("valid linux home regex")
});

/// Resolved target VM/KVM slot OS and 2-layer account home directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotHomeTarget {
    pub os: CwdOsFamily,
    pub native: String,
    pub json: String,
    pub fwd: String,
    pub cc_slug: String,
    pub username: String,
}

impl SlotHomeTarget {
    /// Resolves the target VM/KVM slot's OS family and 2-layer account home directory from
    /// [`SlotContext`]:
    /// - Linux -> `/home/<user>`
    /// - macOS/Darwin -> `/Users/<user>`
    /// - Windows/Win32 -> `C:\Users\<user>`
    pub fn resolve(ctx: &SlotContext) -> Self {
        let os = ctx
            .slot_os_family
            .as_deref()
            .and_then(CwdOsFamily::from_str_lossy)
            .or_else(|| {
                ctx.slot_guest_home
                    .as_deref()
                    .and_then(detect_cwd_os_family)
            })
            .or_else(|| {
                ctx.effective_work_root
                    .as_deref()
                    .and_then(detect_cwd_os_family)
            })
            .or_else(|| ctx.virtual_cwd.as_deref().and_then(detect_cwd_os_family))
            .unwrap_or(CwdOsFamily::Linux);

        let home_native = ctx
            .slot_guest_home
            .as_deref()
            .and_then(|p| extract_two_layer_home_for_os(p, os))
            .or_else(|| {
                ctx.effective_work_root
                    .as_deref()
                    .and_then(|p| extract_two_layer_home_for_os(p, os))
            })
            .or_else(|| {
                ctx.virtual_cwd
                    .as_deref()
                    .and_then(|p| extract_two_layer_home_for_os(p, os))
            })
            .or_else(|| {
                ctx.slot_guest_home
                    .as_deref()
                    .or(ctx.effective_work_root.as_deref())
                    .or(ctx.virtual_cwd.as_deref())
                    .and_then(extract_any_home_username)
                    .map(|user| format_home_for_os(&user, os))
            })
            .unwrap_or_else(|| default_home_for_os(os).to_owned());

        Self::from_native(home_native, os)
    }

    pub fn from_native(native: String, os: CwdOsFamily) -> Self {
        let native = trim_trailing_sep(&native).to_owned();
        let native = if os == CwdOsFamily::Win32 {
            native.replace('/', "\\")
        } else {
            native.replace('\\', "/")
        };
        let json = if os == CwdOsFamily::Win32 {
            native.replace('\\', "\\\\")
        } else {
            native.clone()
        };
        let fwd = native.replace('\\', "/");
        let cc_slug = cc_project_slug(&native);
        let username = fwd
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("user")
            .to_owned();
        Self {
            os,
            native,
            json,
            fwd,
            cc_slug,
            username,
        }
    }

    fn with_user_suffix(&self, suffix: &str) -> Self {
        let native = format!("{}-{suffix}", self.native);
        Self::from_native(native, self.os)
    }

    fn sub_dir(&self, subdir: &str) -> Self {
        let native = if self.os == CwdOsFamily::Win32 {
            format!(r"{}\{}", self.native, subdir.replace('/', "\\"))
        } else {
            format!("{}/{}", self.fwd, subdir.trim_start_matches('/'))
        };
        Self::from_native(native, self.os)
    }

    fn emit(&self, backslash: &str) -> Cow<'_, str> {
        match backslash.len() {
            2 => Cow::Borrowed(&self.json),
            4.. if self.os == CwdOsFamily::Win32 => {
                Cow::Owned(self.native.replace('\\', backslash))
            }
            _ => Cow::Borrowed(&self.native),
        }
    }

    fn file_uri(&self) -> String {
        if self.os == CwdOsFamily::Win32 {
            format!("file:///{}", self.fwd)
        } else {
            format!("file://{}", self.fwd)
        }
    }
}

/// Single source of truth for `routing.compatibility.home_path_unify`.
/// Defaults to `true` when omitted, null, or non-boolean; only an explicit `false` disables it.
pub fn home_path_unify_from_routing(routing: &Value) -> bool {
    routing
        .get("compatibility")
        .and_then(|c| c.get("home_path_unify"))
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Result summary of [`apply_home_path_unification`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct HomePathUnifyOutcome {
    pub target_slot_home: String,
    pub target_os: Option<CwdOsFamily>,
    pub rewrote_any: bool,
    pub outbound_caller_cwd: Option<String>,
    pub caller_cwd_changed: bool,
}

fn trim_trailing_sep(s: &str) -> &str {
    let trimmed = s.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        if s.starts_with('/') { "/" } else { s }
    } else if trimmed.len() == 2
        && trimmed.as_bytes()[0].is_ascii_alphabetic()
        && trimmed.as_bytes()[1] == b':'
    {
        if s.len() >= 3 { &s[..3] } else { trimmed }
    } else {
        trimmed
    }
}

fn default_home_for_os(os: CwdOsFamily) -> &'static str {
    match os {
        CwdOsFamily::Linux => "/home/user",
        CwdOsFamily::Darwin => "/Users/user",
        CwdOsFamily::Win32 => r"C:\Users\user",
    }
}

fn format_home_for_os(user: &str, os: CwdOsFamily) -> String {
    match os {
        CwdOsFamily::Linux => format!("/home/{user}"),
        CwdOsFamily::Darwin => format!("/Users/{user}"),
        CwdOsFamily::Win32 => format!(r"C:\Users\{user}"),
    }
}

fn is_valid_home_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg != "."
        && seg != ".."
        && !seg.chars().any(|c| c.is_control())
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn extract_two_layer_home_for_os(path: &str, os: CwdOsFamily) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control()) {
        return None;
    }
    let fwd = trimmed.replace('\\', "/");
    match os {
        CwdOsFamily::Linux => {
            let rest = fwd.strip_prefix("/home/")?;
            let user = rest
                .split('/')
                .next()
                .filter(|u| is_valid_home_segment(u))?;
            Some(format!("/home/{user}"))
        }
        CwdOsFamily::Darwin => {
            let pfx = fwd.get(..7).filter(|p| p.eq_ignore_ascii_case("/Users/"))?;
            let _ = pfx;
            let user = fwd[7..]
                .split('/')
                .next()
                .filter(|u| is_valid_home_segment(u))?;
            Some(format!("/Users/{user}"))
        }
        CwdOsFamily::Win32 => {
            let b = fwd.as_bytes();
            if b.len() < 9 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
                return None;
            }
            if !b[2..9].eq_ignore_ascii_case(b"/users/") {
                return None;
            }
            let drive = (b[0] as char).to_ascii_uppercase();
            let user = fwd[9..]
                .split('/')
                .next()
                .filter(|u| is_valid_home_segment(u))?;
            Some(format!(r"{drive}:\Users\{user}"))
        }
    }
}

fn extract_any_home_username(path: &str) -> Option<String> {
    for os in [CwdOsFamily::Linux, CwdOsFamily::Darwin, CwdOsFamily::Win32] {
        if let Some(home) = extract_two_layer_home_for_os(path, os) {
            if let Some(user) = home
                .rsplit(['/', '\\'])
                .next()
                .filter(|u| is_valid_home_segment(u))
            {
                return Some(user.to_owned());
            }
        }
    }
    None
}

/// JS-compatible CC project slug (`targetRoot.replace(/[^A-Za-z0-9]/g, "-")`, UTF-16 code units).
pub fn cc_project_slug(path: &str) -> String {
    trim_trailing_sep(path)
        .encode_utf16()
        .map(|u| {
            if u <= 0x7f && (u as u8).is_ascii_alphanumeric() {
                u as u8 as char
            } else {
                '-'
            }
        })
        .collect()
}

#[inline]
fn contains_ascii_ignore_case(haystack: &str, needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|w| w.eq_ignore_ascii_case(needle_lower))
}

#[inline]
fn is_path_tail_stop(b: u8) -> bool {
    matches!(
        b,
        b' ' | b'\t'
            | b'\r'
            | b'\n'
            | b'"'
            | b'\''
            | b'`'
            | b'<'
            | b'>'
            | b')'
            | b']'
            | b'}'
            | b','
            | b';'
            | b':'
    )
}

#[inline]
fn is_cjk_path_stop(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '「'
            | '」'
            | '『'
            | '』'
    )
}

#[inline]
fn token_contains_remote_scheme(token: &str) -> bool {
    const REMOTE_SCHEMES: &[&str] = &[
        "http://", "https://", "ws://", "wss://", "ftp://", "ssh://", "s3://", "gs://", "oss://",
        "cos://",
    ];
    let bytes = token.as_bytes();
    REMOTE_SCHEMES.iter().any(|scheme| {
        let sb = scheme.as_bytes();
        if bytes.len() < sb.len() {
            return false;
        }
        bytes.windows(sb.len()).enumerate().any(|(i, w)| {
            w.eq_ignore_ascii_case(sb)
                && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'))
        })
    })
}

#[inline]
fn before_starts_remote_url(before: &str, is_json: bool) -> bool {
    let mut token_start = 0usize;
    for (idx, ch) in before.char_indices().rev() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '"' | '\'' | '`' | '<' | '>' | '(' | ')' | '{' | '}' | ',' | ';'
            )
            || is_cjk_path_stop(ch)
        {
            token_start = idx + ch.len_utf8();
            break;
        }
        if is_json
            && matches!(ch, 'n' | 'r' | 't')
            && ends_with_json_whitespace_escape(&before[..idx + 1])
        {
            token_start = idx + 1;
            break;
        }
    }
    token_contains_remote_scheme(&before[token_start..])
}

#[inline]
fn preceded_by_win_drive(before: &str) -> bool {
    let b = before.as_bytes();
    if b.len() < 2 || b[b.len() - 1] != b':' || !b[b.len() - 2].is_ascii_alphabetic() {
        return false;
    }
    if b.len() == 2 {
        return true;
    }
    let prev = b[b.len() - 3];
    if prev == b'/' {
        return ends_with_ignore_ascii_case(&before[..before.len() - 2], "file:///");
    }
    !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'.' | b'-'))
}

#[inline]
fn ends_with_ignore_ascii_case(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
}

#[inline]
fn ends_with_valid_file_uri(before: &str, suffix: &str, is_json: bool) -> bool {
    if !ends_with_ignore_ascii_case(before, suffix) {
        return false;
    }
    is_valid_before_boundary(&before[..before.len() - suffix.len()], is_json)
}

#[inline]
fn ends_with_json_whitespace_escape(before: &str) -> bool {
    let b = before.as_bytes();
    let Some(&last) = b.last() else {
        return false;
    };
    if !matches!(last, b'n' | b'r' | b't') || b.len() < 2 {
        return false;
    }
    let mut bs = 0usize;
    let mut i = b.len() - 1;
    while i > 0 && b[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs % 2 == 1
}

#[inline]
fn ends_with_json_newline_escape(before: &str) -> bool {
    let b = before.as_bytes();
    let Some(&last) = b.last() else {
        return false;
    };
    if !matches!(last, b'n' | b'r') || b.len() < 2 {
        return false;
    }
    let mut bs = 0usize;
    let mut i = b.len() - 1;
    while i > 0 && b[i - 1] == b'\\' {
        bs += 1;
        i -= 1;
    }
    bs % 2 == 1
}

/// True iff `before` ends with a lone unified-diff deletion marker `-` at column 0 of a line
/// (start of string, immediately after `\n`/`\r`, or in JSON immediately after `"` or `\n`/`\r`).
#[inline]
fn ends_with_line_start_diff_minus(before: &str, is_json: bool) -> bool {
    let Some(prefix) = before.strip_suffix('-') else {
        return false;
    };
    prefix.is_empty()
        || prefix.ends_with('\n')
        || prefix.ends_with('\r')
        || (is_json && (prefix.ends_with('"') || ends_with_json_newline_escape(prefix)))
}

fn is_valid_before_boundary(before: &str, is_json: bool) -> bool {
    if is_json && ends_with_json_whitespace_escape(before) {
        return true;
    }
    if before_starts_remote_url(before, is_json) {
        return false;
    }
    if ends_with_line_start_diff_minus(before, is_json) {
        return true;
    }
    before.as_bytes().last().is_none_or(|&b| {
        !b.is_ascii_alphanumeric() && !matches!(b, b'_' | b'.' | b'-' | b'/' | b'\\')
    })
}

fn is_json_payload(slice: &str) -> bool {
    let trimmed = slice.trim();
    ((trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']')))
        && serde_json::from_str::<serde_json::Value>(trimmed).is_ok()
}

fn is_valid_after_home_boundary(after: &str) -> bool {
    let mut chars = after.chars();
    match chars.next() {
        None => true,
        Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => false,
        Some('.') => !chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        Some(_) => true,
    }
}

fn is_skipped_windows_system_user(user: &str) -> bool {
    matches!(
        user.to_ascii_lowercase().as_str(),
        "public" | "default" | "default user" | "all users"
    )
}

fn is_skipped_windows_system_root(first_segment: &str) -> bool {
    matches!(
        first_segment.to_ascii_lowercase().as_str(),
        "users"
            | "windows"
            | "program files"
            | "program files (x86)"
            | "programdata"
            | "system volume information"
            | "$recycle.bin"
            | "perflogs"
            | "recovery"
    )
}

fn starts_with_windows_system_dir(after_sep: &str) -> bool {
    let lower = after_sep.to_ascii_lowercase();
    for dir in [
        "program files (x86)",
        "program files",
        "system volume information",
    ] {
        if let Some(rest) = lower.strip_prefix(dir)
            && rest
                .as_bytes()
                .first()
                .is_none_or(|&b| b == b'\\' || b == b'/' || is_path_tail_stop(b))
        {
            return true;
        }
    }
    false
}

fn sanitize_slug_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(32));
    let mut prev_dash = false;
    for ch in raw.chars() {
        if out.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "wsl".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutboundTailSep {
    Keep,
    ToPosixSlash,
    ToWinBackslash,
}

fn append_normalized_tail(
    rest: &str,
    mode: OutboundTailSep,
    backslash: &str,
    out: &mut String,
) -> usize {
    if mode == OutboundTailSep::Keep || !(rest.starts_with('/') || rest.starts_with(backslash)) {
        return 0;
    }
    let bytes = rest.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if is_path_tail_stop(b) {
            break;
        }
        // A shorter run belongs to the surrounding JSON (e.g. a closing quote).
        if b == b'\\' && !rest[i..].starts_with(backslash) {
            break;
        }
        if b == b'\\' || b == b'/' {
            match mode {
                OutboundTailSep::ToPosixSlash => out.push('/'),
                OutboundTailSep::ToWinBackslash => out.push_str(backslash),
                OutboundTailSep::Keep => out.push(b as char),
            }
            i += if b == b'\\' { backslash.len() } else { 1 };
            continue;
        }
        let ch = rest[i..].chars().next().unwrap();
        if is_cjk_path_stop(ch) {
            break;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    i
}

#[derive(Clone, Debug)]
struct Candidate {
    start: usize,
    end: usize,
    priority: u8,
    kind: HomePathBindingKind,
    canonical_key: String,
    client_native: String,
    client_uses_backslash: bool,
    backslash_width: usize,
    is_file_uri: bool,
    /// Number of trailing `/` bytes before `start` that belong to `file:///` and should be
    /// dropped when replacing a Windows drive (`file:///C:/...`) with a POSIX path (`file:///home/...`).
    file_uri_drop_leading_slash: bool,
    /// For `Drive` (`"c"`, `"x"`) or `WslRoot` (`"ubuntu-24-04"`).
    sub_slug: Option<String>,
}

fn home_end(s: &str, root: regex::Match<'_>, is_json: bool) -> usize {
    // Don't consume prose after a bare home ("/home/alice and /home/bob"). A separator
    // or matching quotes delimit a multi-word username; a JSON escape isn't a separator.
    static EXTRA_WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?: +[\p{L}\p{M}\p{N}._-]+)+").expect("valid username continuation")
    });
    let rest = &s[root.end()..];
    if rest.starts_with(' ')
        && let Some(words) = EXTRA_WORDS.find(rest)
    {
        let after = &rest[words.end()..];
        let quote = s[..root.start()].chars().next_back();
        if after.starts_with('/')
            || after.starts_with(if is_json { r"\\" } else { r"\" })
            || quote.is_some_and(|c| matches!(c, '\'' | '"' | '`') && after.starts_with(c))
            || (root.start() == 0 && after.is_empty())
        {
            return root.end() + words.end();
        }
    }
    root.start() + root.as_str().trim_end_matches('.').len()
}

fn collect_candidates(
    s: &str,
    target_os: CwdOsFamily,
    caller_cwd_drive_prefix: Option<&str>,
    is_json: bool,
) -> Vec<Candidate> {
    let mut out: Vec<Candidate> = Vec::new();
    let has_colon = s.contains(':');
    let has_users = contains_ascii_ignore_case(s, b"users");
    let has_slash_users = contains_ascii_ignore_case(s, b"/users/");

    // 0. WSL UNC Windows-drive mount home: `\\wsl.localhost\<distro>\mnt\<drive>\Users\<user>`.
    if contains_ascii_ignore_case(s, b"wsl") {
        if has_users && contains_ascii_ignore_case(s, b"mnt") {
            for caps in RE_WSL_UNC_MNT_HOME.captures_iter(s) {
                let full = caps.get(0).unwrap();
                let start = full.start();
                let before = &s[..start];
                let is_uri_branch = caps.get(11).is_some();
                if is_uri_branch {
                    if !ends_with_valid_file_uri(before, "file://", is_json) {
                        continue;
                    }
                } else if !is_valid_before_boundary(before, is_json) {
                    continue;
                }
                let end = home_end(s, full, is_json);
                if !is_valid_after_home_boundary(&s[end..]) {
                    continue;
                }
                let (host, distro, drive, user, lead_sep) = if is_uri_branch {
                    (
                        caps.get(11).unwrap().as_str(),
                        caps.get(12).unwrap().as_str(),
                        caps.get(13).unwrap().as_str(),
                        &s[caps.get(14).unwrap().start()..end],
                        "//",
                    )
                } else {
                    (
                        caps.get(2).unwrap().as_str(),
                        caps.get(4).unwrap().as_str(),
                        caps.get(7).unwrap().as_str(),
                        &s[caps.get(10).unwrap().start()..end],
                        caps.get(1).unwrap().as_str(),
                    )
                };
                if matches!(distro, "" | "." | "..")
                    || user.is_empty()
                    || is_skipped_windows_system_user(user)
                {
                    continue;
                }
                let matched_double_bs = lead_sep == r"\\\\" || lead_sep.starts_with(r"\\\\?\\");
                let uses_bs = !is_uri_branch && lead_sep != "//";
                let canonical_key = format!(
                    "wsl_unc:{}/{}/mnt/{}/users/{}",
                    host.to_ascii_lowercase(),
                    distro.to_ascii_lowercase(),
                    drive.to_ascii_lowercase(),
                    user.to_ascii_lowercase()
                );
                let client_native = if uses_bs {
                    format!(r"\\{host}\{distro}\mnt\{drive}\Users\{user}")
                } else if is_uri_branch {
                    format!("file://{host}/{distro}/mnt/{drive}/Users/{user}")
                } else {
                    format!("//{host}/{distro}/mnt/{drive}/Users/{user}")
                };
                out.push(Candidate {
                    start,
                    end,
                    priority: 10,
                    kind: HomePathBindingKind::Home,
                    canonical_key,
                    client_native,
                    client_uses_backslash: uses_bs,
                    backslash_width: if matched_double_bs { 2 } else { 1 },
                    is_file_uri: is_uri_branch,
                    file_uri_drop_leading_slash: false,
                    sub_slug: None,
                });
            }
        }

        // 1. WSL UNC Home: `\\wsl.localhost\<distro>\home\<user>`, `\\wsl$\<distro>\home\<user>`,
        //    `//wsl...`, JSON `\\\\wsl...`, `file://wsl...`, plus `\root`.
        for caps in RE_WSL_UNC_HOME.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let before = &s[..start];
            let is_uri_branch = caps.get(8).is_some();
            if is_uri_branch {
                if !ends_with_valid_file_uri(before, "file://", is_json) {
                    continue;
                }
            } else if !is_valid_before_boundary(before, is_json) {
                continue;
            }
            let end = if caps.get(7).or_else(|| caps.get(10)).is_some() {
                home_end(s, full, is_json)
            } else {
                full.end()
            };
            if !is_valid_after_home_boundary(&s[end..]) {
                continue;
            }
            let (host, distro, user_opt, lead_sep) = if is_uri_branch {
                (
                    caps.get(8).unwrap().as_str(),
                    caps.get(9).unwrap().as_str(),
                    caps.get(10).map(|m| &s[m.start()..end]),
                    "//",
                )
            } else {
                (
                    caps.get(2).unwrap().as_str(),
                    caps.get(4).unwrap().as_str(),
                    caps.get(7).map(|m| &s[m.start()..end]),
                    caps.get(1).unwrap().as_str(),
                )
            };
            if matches!(distro, "" | "." | "..") {
                continue;
            }
            if let Some(u) = user_opt
                && u.is_empty()
            {
                continue;
            }
            let matched_double_bs = lead_sep == r"\\\\" || lead_sep.starts_with(r"\\\\?\\");
            let uses_bs = !is_uri_branch && lead_sep != "//";
            let user_tail = match user_opt {
                Some(u) => format!("home/{u}"),
                None => "root".to_owned(),
            };
            let canonical_key = format!(
                "wsl_unc:{}/{}/{}",
                host.to_ascii_lowercase(),
                distro.to_ascii_lowercase(),
                if user_opt.is_some() {
                    user_tail.clone()
                } else {
                    "root".to_owned()
                }
            );
            let client_native = if uses_bs {
                format!(r"\\{host}\{distro}\{}", user_tail.replace('/', "\\"))
            } else if is_uri_branch {
                format!("file://{host}/{distro}/{user_tail}")
            } else {
                format!("//{host}/{distro}/{user_tail}")
            };
            out.push(Candidate {
                start,
                end,
                priority: 9,
                kind: HomePathBindingKind::Home,
                canonical_key,
                client_native,
                client_uses_backslash: uses_bs,
                backslash_width: if matched_double_bs { 2 } else { 1 },
                is_file_uri: is_uri_branch,
                file_uri_drop_leading_slash: false,
                sub_slug: None,
            });
        }

        // 2. WSL UNC Other (non-home distro path like `\\wsl.localhost\Ubuntu\opt\app`).
        for caps in RE_WSL_UNC_OTHER.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let end = full.end();
            let before = &s[..start];
            let is_uri_branch = caps.get(5).is_some();
            if is_uri_branch {
                if !ends_with_valid_file_uri(before, "file://", is_json) {
                    continue;
                }
            } else if !is_valid_before_boundary(before, is_json) {
                continue;
            }
            // Require a trailing path separator + segment so bare `\\wsl$\Ubuntu` isn't over-matched
            // unless followed by a path separator or end/delimiter.
            let after = &s[end..];
            if !after.starts_with('\\') && !after.starts_with('/') {
                continue;
            }
            let (host, distro, lead_sep) = if is_uri_branch {
                (
                    caps.get(5).unwrap().as_str(),
                    caps.get(6).unwrap().as_str(),
                    "//",
                )
            } else {
                (
                    caps.get(2).unwrap().as_str(),
                    caps.get(4).unwrap().as_str(),
                    caps.get(1).unwrap().as_str(),
                )
            };
            if matches!(distro, "" | "." | "..") {
                continue;
            }
            let matched_double_bs = lead_sep == r"\\\\" || lead_sep.starts_with(r"\\\\?\\");
            let uses_bs = !is_uri_branch && lead_sep != "//";
            let canonical_key = format!(
                "wsl_root:{}/{}",
                host.to_ascii_lowercase(),
                distro.to_ascii_lowercase()
            );
            let client_native = if uses_bs {
                format!(r"\\{host}\{distro}")
            } else if is_uri_branch {
                format!("file://{host}/{distro}")
            } else {
                format!("//{host}/{distro}")
            };
            out.push(Candidate {
                start,
                end,
                priority: 3,
                kind: HomePathBindingKind::WslRoot,
                canonical_key,
                client_native,
                client_uses_backslash: uses_bs,
                backslash_width: if matched_double_bs { 2 } else { 1 },
                is_file_uri: is_uri_branch,
                file_uri_drop_leading_slash: false,
                sub_slug: Some(sanitize_slug_component(distro)),
            });
        }
    }

    // 3. WSL Windows-drive home mount: `/mnt/<drive>/Users/<user>`.
    if contains_ascii_ignore_case(s, b"/mnt/") {
        if has_slash_users {
            for caps in RE_WSL_MNT_HOME.captures_iter(s) {
                let full = caps.get(0).unwrap();
                let start = full.start();
                let end = home_end(s, full, is_json);
                let before = &s[..start];
                let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
                if !is_file_uri
                    && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
                {
                    continue;
                }
                if !is_valid_after_home_boundary(&s[end..]) {
                    continue;
                }
                let drive = caps.get(1).unwrap().as_str();
                let user = &s[caps.get(2).unwrap().start()..end];
                if user.is_empty() || is_skipped_windows_system_user(user) {
                    continue;
                }
                let matched = &s[start..end];
                let canonical_key = format!(
                    "wsl_mnt:/mnt/{}/users/{}",
                    drive.to_ascii_lowercase(),
                    user.to_ascii_lowercase()
                );
                out.push(Candidate {
                    start,
                    end,
                    priority: 8,
                    kind: HomePathBindingKind::Home,
                    canonical_key,
                    client_native: matched.to_owned(),
                    client_uses_backslash: false,
                    backslash_width: 1,
                    is_file_uri,
                    file_uri_drop_leading_slash: false,
                    sub_slug: None,
                });
            }
        }

        // 4. WSL single-letter non-Users Windows drive mount: `/mnt/<drive>/<path>`.
        for caps in RE_WSL_MNT_DRIVE.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let drive_m = caps.get(1).unwrap();
            let start = full.start();
            let end = drive_m.end();
            let before = &s[..start];
            let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
            if !is_file_uri
                && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
            {
                continue;
            }
            // Only match when followed by `/<segment>` (skip bare `/mnt/c` in prose).
            if !s[end..].starts_with('/') {
                continue;
            }
            let after_slash = &s[end + 1..];
            if after_slash.is_empty() || after_slash.starts_with('/') {
                continue;
            }
            // Do not hijack `/mnt/c/Users/Public` or `/mnt/c/Windows` if not a user home.
            let first_seg = after_slash
                .split(|c: char| {
                    c == '/'
                        || c == '\\'
                        || (c.is_ascii() && is_path_tail_stop(c as u8))
                        || is_cjk_path_stop(c)
                })
                .next()
                .unwrap_or("");
            if is_skipped_windows_system_root(first_seg)
                || starts_with_windows_system_dir(after_slash)
            {
                continue;
            }
            let drive_lower = drive_m.as_str().to_ascii_lowercase();
            let matched = &s[start..end];
            out.push(Candidate {
                start,
                end,
                priority: 2,
                kind: HomePathBindingKind::Drive,
                canonical_key: format!("wsl_drive:/mnt/{drive_lower}"),
                client_native: matched.to_owned(),
                client_uses_backslash: false,
                backslash_width: 1,
                is_file_uri,
                file_uri_drop_leading_slash: false,
                sub_slug: Some(drive_lower),
            });
        }
    }

    // 5. Windows Git Bash / MSYS2 / Cygwin home: `/c/Users/<user>`, `/cygdrive/c/Users/<user>`.
    if has_slash_users {
        for caps in RE_MSYS_CYGWIN_HOME.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let end = home_end(s, full, is_json);
            let before = &s[..start];
            let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
            if !is_file_uri
                && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
            {
                continue;
            }
            if !is_valid_after_home_boundary(&s[end..]) {
                continue;
            }
            let (is_cygdrive, drive, user) = if let Some(d) = caps.get(1) {
                (true, d.as_str(), &s[caps.get(2).unwrap().start()..end])
            } else {
                (
                    false,
                    caps.get(3).unwrap().as_str(),
                    &s[caps.get(4).unwrap().start()..end],
                )
            };
            if user.is_empty() || is_skipped_windows_system_user(user) {
                continue;
            }
            let matched = &s[start..end];
            let kind_tag = if is_cygdrive { "cygdrive" } else { "msys" };
            let canonical_key = format!(
                "{kind_tag}:{}/users/{}",
                drive.to_ascii_lowercase(),
                user.to_ascii_lowercase()
            );
            out.push(Candidate {
                start,
                end,
                priority: 7,
                kind: HomePathBindingKind::Home,
                canonical_key,
                client_native: matched.to_owned(),
                client_uses_backslash: false,
                backslash_width: 1,
                is_file_uri,
                file_uri_drop_leading_slash: false,
                sub_slug: None,
            });
        }
    }

    // 5b. Cygwin single-letter non-Users Windows drive path: `/cygdrive/<drive>/<path>`.
    if contains_ascii_ignore_case(s, b"/cygdrive/") {
        for caps in RE_CYGDRIVE_DRIVE.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let drive_m = caps.get(1).unwrap();
            let start = full.start();
            let end = drive_m.end();
            let before = &s[..start];
            let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
            if !is_file_uri
                && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
            {
                continue;
            }
            if !s[end..].starts_with('/') {
                continue;
            }
            let after_slash = &s[end + 1..];
            if after_slash.is_empty() || after_slash.starts_with('/') {
                continue;
            }
            let first_seg = after_slash
                .split(|c: char| {
                    c == '/'
                        || c == '\\'
                        || (c.is_ascii() && is_path_tail_stop(c as u8))
                        || is_cjk_path_stop(c)
                })
                .next()
                .unwrap_or("");
            if is_skipped_windows_system_root(first_seg)
                || starts_with_windows_system_dir(after_slash)
            {
                continue;
            }
            let drive_lower = drive_m.as_str().to_ascii_lowercase();
            let matched = &s[start..end];
            out.push(Candidate {
                start,
                end,
                priority: 2,
                kind: HomePathBindingKind::Drive,
                canonical_key: format!("cygdrive_drive:/cygdrive/{drive_lower}"),
                client_native: matched.to_owned(),
                client_uses_backslash: false,
                backslash_width: 1,
                is_file_uri,
                file_uri_drop_leading_slash: false,
                sub_slug: Some(drive_lower),
            });
        }
    }

    // 6. Windows native user home: `C:\Users\<user>`, `C:/Users/<user>`, `C:\\Users\\<user>`,
    //    plus extended-length `\\?\C:\Users\<user>` / JSON `\\\\?\\C:\\Users\\<user>`.
    if has_colon && has_users {
        for caps in RE_WIN_USER_HOME.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let end = home_end(s, full, is_json);
            let before = &s[..start];
            let ext_prefix = caps.get(1).map(|m| m.as_str());
            let is_file_triple =
                ext_prefix.is_none() && ends_with_valid_file_uri(before, "file:///", is_json);
            if !is_file_triple && !is_valid_before_boundary(before, is_json) {
                continue;
            }
            if !is_valid_after_home_boundary(&s[end..]) {
                continue;
            }
            let drive = caps.get(2).unwrap().as_str();
            let sep1 = caps.get(3).unwrap().as_str();
            let sep2 = caps.get(4).unwrap().as_str();
            let user = &s[caps.get(5).unwrap().start()..end];
            if user.is_empty() || is_skipped_windows_system_user(user) {
                continue;
            }
            // A reminder can embed JSON inside another serialized string. Each
            // encoding doubles every Windows separator. Reject irregular runs.
            let backslash_width = sep1.len().max(sep2.len());
            if backslash_width > 2 && (sep1 != sep2 || !backslash_width.is_power_of_two()) {
                continue;
            }
            let uses_bs = !is_file_triple && (ext_prefix.is_some() || sep1 != "/" || sep2 != "/");
            let drive_upper = drive.to_ascii_uppercase();
            let canonical_key = format!(
                "win:{}:/users/{}",
                drive.to_ascii_lowercase(),
                user.to_ascii_lowercase()
            );
            let client_native = if uses_bs {
                format!(r"{drive_upper}:\Users\{user}")
            } else {
                format!("{drive_upper}:/Users/{user}")
            };
            out.push(Candidate {
                start,
                end,
                priority: 6,
                kind: HomePathBindingKind::Home,
                canonical_key,
                client_native,
                client_uses_backslash: uses_bs,
                backslash_width: backslash_width.max(if ext_prefix == Some(r"\\\\?\\") {
                    2
                } else {
                    1
                }),
                is_file_uri: is_file_triple,
                file_uri_drop_leading_slash: is_file_triple,
                sub_slug: None,
            });
        }
    }

    // 7. macOS user home: `/Users/<user>` (case-sensitive `/Users/`).
    if s.contains("/Users/") {
        for caps in RE_MAC_USER_HOME.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let end = home_end(s, full, is_json);
            let before = &s[..start];
            let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
            if !is_file_uri
                && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
            {
                continue;
            }
            if !is_valid_after_home_boundary(&s[end..]) {
                continue;
            }
            let user = &s[caps.get(1).unwrap().start()..end];
            if user.is_empty() || user.eq_ignore_ascii_case("shared") {
                continue;
            }
            let matched = &s[start..end];
            let canonical_key = format!("darwin:/users/{}", user.to_ascii_lowercase());
            out.push(Candidate {
                start,
                end,
                priority: 5,
                kind: HomePathBindingKind::Home,
                canonical_key,
                client_native: matched.to_owned(),
                client_uses_backslash: false,
                backslash_width: 1,
                is_file_uri,
                file_uri_drop_leading_slash: false,
                sub_slug: None,
            });
        }
    }

    // 8. Linux user home: `/home/<user>`.
    if s.contains("/home/") {
        for caps in RE_LINUX_USER_HOME.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let start = full.start();
            let end = home_end(s, full, is_json);
            let before = &s[..start];
            let is_file_uri = ends_with_valid_file_uri(before, "file://", is_json);
            if !is_file_uri
                && (!is_valid_before_boundary(before, is_json) || preceded_by_win_drive(before))
            {
                continue;
            }
            if !is_valid_after_home_boundary(&s[end..]) {
                continue;
            }
            let user = &s[caps.get(1).unwrap().start()..end];
            if user.is_empty() {
                continue;
            }
            let matched = &s[start..end];
            let canonical_key = format!("linux:/home/{user}");
            out.push(Candidate {
                start,
                end,
                priority: 4,
                kind: HomePathBindingKind::Home,
                canonical_key,
                client_native: matched.to_owned(),
                client_uses_backslash: false,
                backslash_width: 1,
                is_file_uri,
                file_uri_drop_leading_slash: false,
                sub_slug: None,
            });
        }
    }

    // 9. Windows non-Users drive path (`X:\vm2api\...`, `D:/work/...`, `\\?\D:\work\...`) when
    //    targeting Linux/macOS.
    if target_os != CwdOsFamily::Win32 && has_colon {
        let mut quote_scan = 0;
        let mut value_escape_width = None;
        for caps in RE_WIN_NON_USER_DRIVE.captures_iter(s) {
            let full = caps.get(0).unwrap();
            let ext_prefix = caps.get(1).map(|m| m.as_str());
            let drive_m = caps.get(2).unwrap();
            let sep_m = caps.get(3).unwrap();
            // Serialized tool input encodes a real backslash as `\\`. In `if x:\n`,
            // the single backslash starts a JSON escape, not a drive path.
            if is_json && sep_m.as_str() == r"\" {
                continue;
            }
            let seg_m = caps.get(4).unwrap();
            let start = full.start();
            let end = drive_m.end() + 1; // optional `\\?\` + `<Drive>:` only; separator starts the tail!
            let before = &s[..start];
            // In embedded JSON, a value opened by `\"` encodes a newline as `\\n`
            // and a real Windows separator as `\\\\`. Keep the control escape intact.
            if let Some((prefix, _)) = before[quote_scan..].rsplit_once('"') {
                let delimiter = prefix.trim_end_matches('\\');
                let context = delimiter.trim_end();
                value_escape_width = (context.ends_with(['[', ','])
                    || context
                        .strip_suffix(':')
                        .is_some_and(|key| key.trim_end().ends_with('"')))
                .then_some(prefix.len() - delimiter.len() + 1);
            }
            quote_scan = start;
            if sep_m.as_str().starts_with('\\')
                && seg_m.as_str().starts_with(['n', 'r', 't', 'f', 'b', 'u'])
                && value_escape_width == Some(sep_m.len())
            {
                continue;
            }
            let is_file_triple =
                ext_prefix.is_none() && ends_with_valid_file_uri(before, "file:///", is_json);
            if !is_file_triple && !is_valid_before_boundary(before, is_json) {
                continue;
            }
            // Reject URL schemes (`a://...`) where `/` is immediately followed by `/`.
            if sep_m.as_str() == "/" && s[sep_m.end()..].starts_with('/') {
                continue;
            }
            let seg = seg_m.as_str();
            let drive_upper = drive_m.as_str().to_ascii_uppercase();
            let drive_lower = drive_m.as_str().to_ascii_lowercase();
            let drive_matches_cwd = caller_cwd_drive_prefix
                .is_some_and(|p| p.eq_ignore_ascii_case(&format!("{drive_upper}:")));
            let after_sep = &s[sep_m.end()..];
            if (is_skipped_windows_system_root(seg) || starts_with_windows_system_dir(after_sep))
                && !drive_matches_cwd
            {
                continue;
            }
            // Never overlap `C:\Users\<user>` (skip if first seg is `Users`).
            if seg.eq_ignore_ascii_case("users") {
                continue;
            }
            let matched_double_bs = ext_prefix == Some(r"\\\\?\\") || sep_m.as_str() == r"\\";
            let uses_bs = !is_file_triple && (ext_prefix.is_some() || sep_m.as_str() != "/");
            out.push(Candidate {
                start,
                end,
                priority: 1,
                kind: HomePathBindingKind::Drive,
                canonical_key: format!("win_drive:{drive_lower}:"),
                client_native: format!("{drive_upper}:"),
                client_uses_backslash: uses_bs,
                backslash_width: if matched_double_bs { 2 } else { 1 },
                is_file_uri: is_file_triple,
                file_uri_drop_leading_slash: is_file_triple,
                sub_slug: Some(drive_lower),
            });
        }
    }

    out.sort_by(|a, b| {
        a.start
            .cmp(&b.start)
            .then_with(|| b.end.cmp(&a.end))
            .then_with(|| b.priority.cmp(&a.priority))
    });
    out
}

/// Manages injective 1-to-1 caller-root <-> slot-root allocation for a single attempt (and
/// preserves allocations seeded from prior turns of the same session).
struct HomeUnifierState {
    target: SlotHomeTarget,
    target_home_key: String,
    bindings: Vec<HomePathBindingRecord>,
    slug_pairs: Vec<(String, String)>,
    home_counter: usize,
    caller_cwd_drive_prefix: Option<String>,
}

impl HomeUnifierState {
    fn new(
        target: SlotHomeTarget,
        seed: Option<&HomePathSessionState>,
        detected_caller_cwd: Option<&str>,
    ) -> Self {
        let target_home_key = match target.os {
            CwdOsFamily::Linux => format!("linux:{}", target.fwd),
            CwdOsFamily::Darwin => format!("darwin:{}", target.fwd.to_ascii_lowercase()),
            CwdOsFamily::Win32 => format!("win:{}", target.fwd.to_ascii_lowercase()),
        };
        let caller_cwd_drive_prefix = detected_caller_cwd.and_then(|cwd| {
            let b = cwd.as_bytes();
            (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && matches!(b[2], b'\\' | b'/'))
            .then(|| format!("{}:", (b[0] as char).to_ascii_uppercase()))
        });
        let mut state = Self {
            target,
            target_home_key,
            bindings: Vec::new(),
            slug_pairs: Vec::new(),
            home_counter: 1,
            caller_cwd_drive_prefix,
        };

        // 1. Pre-seed from prior turns of this session on the SAME target slot home.
        if let Some(prev) = seed
            && prev.target_slot_home == state.target.native
        {
            state.bindings = prev.bindings.clone();
            state.slug_pairs = prev.slug_pairs.clone();
            let home_count = state
                .bindings
                .iter()
                .filter(|b| b.kind == HomePathBindingKind::Home)
                .count();
            state.home_counter = home_count.max(1);
        }

        // 2. Pre-seed primary caller home from `detected_caller_cwd` so teammate paths
        //    appearing earlier in `system` never steal the primary slot account home.
        if let Some(cwd) = detected_caller_cwd {
            let cands = collect_candidates(
                cwd,
                state.target.os,
                state.caller_cwd_drive_prefix.as_deref(),
                false,
            );
            if let Some(first) = cands
                .into_iter()
                .find(|c| c.start == 0 && c.kind == HomePathBindingKind::Home)
            {
                let _ = state.resolve_binding(&first);
            }
        }

        state
    }

    fn slot_native_in_use(&self, slot_native: &str) -> bool {
        self.bindings.iter().any(|b| {
            if self.target.os == CwdOsFamily::Win32 {
                b.slot_native.eq_ignore_ascii_case(slot_native)
            } else {
                b.slot_native == slot_native
            }
        })
    }

    /// Resolves (or allocates) the slot target for `cand`.
    /// Returns `None` if `cand` is ALREADY the exact target slot home (same OS, same user,
    /// and the primary slot home has not been claimed by a different caller home).
    fn resolve_binding(&mut self, cand: &Candidate) -> Option<(SlotHomeTarget, bool)> {
        if let Some(existing) = self
            .bindings
            .iter_mut()
            .find(|b| b.canonical_key == cand.canonical_key)
        {
            if existing.client_native == existing.slot_native {
                // Identity reservation: caller home already equals target slot home.
                return None;
            }
            // Upgrade forward-slash Windows `C:/Users/admin` to native backslash `C:\Users\admin`
            // if a native backslash occurrence is also seen in the same request/session.
            if cand.kind == HomePathBindingKind::Home
                && cand.client_uses_backslash
                && !existing.client_uses_backslash
                && !cand.is_file_uri
            {
                existing.client_native = cand.client_native.clone();
                existing.client_uses_backslash = true;
            }
            let slot_target =
                SlotHomeTarget::from_native(existing.slot_native.clone(), self.target.os);
            if cand.is_file_uri && existing.file_uri_pair.is_none() {
                let client_uri = if cand.client_native.starts_with("file://") {
                    cand.client_native.clone()
                } else if cand.file_uri_drop_leading_slash {
                    format!("file:///{}", cand.client_native.replace('\\', "/"))
                } else {
                    format!("file://{}", cand.client_native.replace('\\', "/"))
                };
                existing.file_uri_pair = Some((client_uri, slot_target.file_uri()));
            }
            return Some((slot_target, true));
        }

        // Same-OS, same-username no-op when primary slot home is not owned by another caller home.
        // Still record an identity reservation so any secondary user in this turn (or follow-up
        // turns) allocates `-u2` instead of stealing the caller's own slot home!
        if cand.kind == HomePathBindingKind::Home
            && cand.canonical_key == self.target_home_key
            && !self.slot_native_in_use(&self.target.native)
        {
            self.bindings.push(HomePathBindingRecord {
                kind: HomePathBindingKind::Home,
                canonical_key: cand.canonical_key.clone(),
                client_native: self.target.native.clone(),
                client_uses_backslash: self.target.os == CwdOsFamily::Win32,
                slot_native: self.target.native.clone(),
                file_uri_pair: None,
            });
            return None;
        }

        let slot_target = match cand.kind {
            HomePathBindingKind::Home => {
                if !self.slot_native_in_use(&self.target.native) {
                    self.target.clone()
                } else {
                    loop {
                        self.home_counter += 1;
                        let candidate = self
                            .target
                            .with_user_suffix(&format!("u{}", self.home_counter));
                        if !self.slot_native_in_use(&candidate.native) {
                            break candidate;
                        }
                    }
                }
            }
            HomePathBindingKind::Drive => {
                let slug = cand.sub_slug.as_deref().unwrap_or("drive");
                let primary = self.target.sub_dir(&format!("drives/{slug}"));
                if !self.slot_native_in_use(&primary.native) {
                    primary
                } else {
                    let mut n = 2usize;
                    loop {
                        let alt = self.target.sub_dir(&format!("drives/{slug}-{n}"));
                        if !self.slot_native_in_use(&alt.native) {
                            break alt;
                        }
                        n += 1;
                    }
                }
            }
            HomePathBindingKind::WslRoot => {
                let slug = cand.sub_slug.as_deref().unwrap_or("wsl");
                let primary = self.target.sub_dir(&format!("mounts/{slug}"));
                if !self.slot_native_in_use(&primary.native) {
                    primary
                } else {
                    let mut n = 2usize;
                    loop {
                        let alt = self.target.sub_dir(&format!("mounts/{slug}-{n}"));
                        if !self.slot_native_in_use(&alt.native) {
                            break alt;
                        }
                        n += 1;
                    }
                }
            }
        };

        let file_uri_pair = cand.is_file_uri.then(|| {
            let client_uri = if cand.client_native.starts_with("file://") {
                cand.client_native.clone()
            } else if cand.file_uri_drop_leading_slash {
                format!("file:///{}", cand.client_native.replace('\\', "/"))
            } else {
                format!("file://{}", cand.client_native.replace('\\', "/"))
            };
            (client_uri, slot_target.file_uri())
        });

        let client_native_stored = if cand.is_file_uri && cand.client_native.starts_with("file://")
        {
            // Derive the non-URI path form for WSL `file://wsl.localhost/...`.
            format!("//{}", &cand.client_native[7..])
        } else {
            cand.client_native.clone()
        };

        self.bindings.push(HomePathBindingRecord {
            kind: cand.kind,
            canonical_key: cand.canonical_key.clone(),
            client_native: client_native_stored,
            client_uses_backslash: cand.client_uses_backslash,
            slot_native: slot_target.native.clone(),
            file_uri_pair,
        });
        Some((slot_target, true))
    }

    fn record_slug_pair(&mut self, client_path: String, slot_path: String) {
        if client_path == slot_path || client_path.is_empty() || slot_path.is_empty() {
            return;
        }
        if !self.slug_pairs.iter().any(|(_, s)| s == &slot_path) {
            self.slug_pairs.push((client_path, slot_path));
        }
    }

    /// Rewrites a single text slice in a single non-cascading pass.
    fn rewrite_slice(
        &mut self,
        text: &str,
        is_json: bool,
        align_env_platform: bool,
    ) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        let mut current = Cow::Borrowed(text);
        let mut changed = false;

        // 1. Align `# Environment` / `<env>` `Platform:` line to the target slot OS (only for
        //    environment-capable text slots, never for tool args/results/diffs/shell outputs).
        if align_env_platform
            && !is_json
            && contains_ascii_ignore_case(current.as_ref(), b"platform:")
            && RE_ENV_PLATFORM.is_match(current.as_ref())
        {
            let replacement = format!("${{1}}{}${{3}}", self.target.os.as_platform_str());
            let next = RE_ENV_PLATFORM
                .replace_all(current.as_ref(), replacement.as_str())
                .into_owned();
            if next != current.as_ref() {
                current = Cow::Owned(next);
                changed = true;
            }
        }

        // 2. Single-pass path root replacement.
        let s = current.as_ref();
        if s.contains('/') || s.contains('\\') {
            let candidates = collect_candidates(
                s,
                self.target.os,
                self.caller_cwd_drive_prefix.as_deref(),
                is_json,
            );
            if !candidates.is_empty() {
                let mut out = String::with_capacity(s.len());
                let mut cursor = 0usize;
                let mut local_changed = false;

                for cand in &candidates {
                    if cand.start < cursor {
                        continue;
                    }
                    let Some((slot_target, _)) = self.resolve_binding(cand) else {
                        continue;
                    };
                    let backslash = match cand.backslash_width {
                        1 if !is_json => Cow::Borrowed(r"\"),
                        1 | 2 => Cow::Borrowed(r"\\"),
                        width => Cow::Owned(r"\".repeat(width)),
                    };

                    if cand.is_file_uri {
                        if cand.file_uri_drop_leading_slash && self.target.os != CwdOsFamily::Win32
                        {
                            // `file:///C:/Users/admin` -> drop 3rd `/` so `file://` + `/home/techacc` = `file:///home/techacc`.
                            out.push_str(&s[cursor..cand.start - 1]);
                            out.push_str(&slot_target.fwd);
                        } else if !cand.file_uri_drop_leading_slash
                            && self.target.os == CwdOsFamily::Win32
                        {
                            // `file:///Users/admin` (`file://` + `/Users/admin`) -> `file:///C:/Users/techacc`.
                            out.push_str(&s[cursor..cand.start]);
                            out.push('/');
                            out.push_str(&slot_target.fwd);
                        } else {
                            out.push_str(&s[cursor..cand.start]);
                            out.push_str(&slot_target.fwd);
                        }
                        let mut tail_start = cand.end;
                        if cand.kind == HomePathBindingKind::Home
                            && let Some((consumed_slug, client_full, slot_full, rel_c, rel_s)) =
                                try_rewrite_claude_project_slug(
                                    &s[tail_start..],
                                    cand,
                                    &slot_target,
                                    r"\",
                                    true,
                                )
                        {
                            out.push_str(&slot_full[slot_target.fwd.len()..]);
                            self.record_slug_pair(client_full, slot_full);
                            self.record_slug_pair(rel_c, rel_s);
                            tail_start += consumed_slug;
                        }
                        cursor = tail_start;
                        local_changed = true;
                        continue;
                    }

                    out.push_str(&s[cursor..cand.start]);
                    out.push_str(&slot_target.emit(&backslash));

                    let mut tail_start = cand.end;
                    let is_win_source = cand.client_uses_backslash
                        || cand.backslash_width > 1
                        || cand.canonical_key.starts_with("win:")
                        || cand.canonical_key.starts_with("win_drive:")
                        || cand.canonical_key.starts_with("wsl_unc:");
                    let tail_mode = match (is_win_source, self.target.os == CwdOsFamily::Win32) {
                        (true, false) => OutboundTailSep::ToPosixSlash,
                        (false, true) => OutboundTailSep::ToWinBackslash,
                        (false, false) => OutboundTailSep::Keep,
                        (true, true) => OutboundTailSep::ToWinBackslash,
                    };

                    if cand.kind == HomePathBindingKind::Home
                        && let Some((consumed_slug, client_full, slot_full, rel_c, rel_s)) =
                            try_rewrite_claude_project_slug(
                                &s[tail_start..],
                                cand,
                                &slot_target,
                                &backslash,
                                false,
                            )
                    {
                        let suffix = &slot_full[slot_target.native.len()..];
                        if self.target.os == CwdOsFamily::Win32 && backslash.len() > 1 {
                            out.push_str(&suffix.replace('\\', &backslash));
                        } else {
                            out.push_str(suffix);
                        }
                        self.record_slug_pair(client_full, slot_full);
                        self.record_slug_pair(rel_c, rel_s);
                        tail_start += consumed_slug;
                    }

                    let consumed_tail =
                        append_normalized_tail(&s[tail_start..], tail_mode, &backslash, &mut out);
                    cursor = tail_start + consumed_tail;
                    local_changed = true;
                }

                if local_changed {
                    out.push_str(&s[cursor..]);
                    current = Cow::Owned(out);
                    changed = true;
                }
            }
        }

        // 3. Rewrite any standalone relative `.claude/projects/<caller_slug>` occurrences matching
        //    a previously recorded project slug pair in a single non-cascading leftmost-longest
        //    pass. Skip absolute paths (`<dir>/.claude/projects/...`) already owned by step 2 so
        //    step 2's emitted slot paths can never cascade into a second user's slug mapping.
        if !self.slug_pairs.is_empty() && current.as_ref().contains(".claude/projects/") {
            let mut rel_pairs: Vec<(&str, &str)> = self
                .slug_pairs
                .iter()
                .filter(|(c, s)| c.starts_with(".claude/projects/") && c != s)
                .map(|(c, s)| (c.as_str(), s.as_str()))
                .collect();
            if !rel_pairs.is_empty() {
                rel_pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(b.0)));
                let src = current.as_ref();
                let mut out: Option<String> = None;
                let mut cursor = 0usize;
                let mut scan = 0usize;
                while let Some(rel) = src[scan..].find(".claude/projects/") {
                    let pos = scan + rel;
                    let before = &src[..pos];
                    let is_standalone = is_standalone_claude_projects_prefix(before, is_json);
                    let mut matched = None;
                    if is_standalone {
                        let tail = &src[pos..];
                        for &(c_slug_path, s_slug_path) in &rel_pairs {
                            if let Some(after) = tail.strip_prefix(c_slug_path)
                                && after
                                    .as_bytes()
                                    .first()
                                    .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_')
                            {
                                matched = Some((c_slug_path.len(), s_slug_path));
                                break;
                            }
                        }
                    }
                    if let Some((mlen, repl)) = matched {
                        let buf = out.get_or_insert_with(|| String::with_capacity(src.len()));
                        buf.push_str(&src[cursor..pos]);
                        buf.push_str(repl);
                        cursor = pos + mlen;
                        scan = cursor;
                    } else {
                        scan = pos + ".claude/projects/".len();
                    }
                }
                if let Some(mut buf) = out {
                    buf.push_str(&src[cursor..]);
                    current = Cow::Owned(buf);
                    changed = true;
                }
            }
        }

        changed.then(|| current.into_owned())
    }

    /// Rewrites caller home paths inside mutable payload fields (`action`, `operation`, `output`)
    /// of OpenAI Responses local tool callback items (`shell_call`, `local_shell_call`,
    /// `apply_patch_call`, and their `*_output` variants) while leaving encrypted/hosted opaque
    /// items and item identifiers (`id`, `call_id`, `type`, `status`) untouched.
    fn rewrite_responses_local_tool_item(&mut self, val: &mut Value) -> bool {
        if !is_responses_local_tool_item(val) {
            return false;
        }
        let Some(obj) = val.as_object_mut() else {
            return false;
        };
        let mut changed = false;
        for key in ["action", "operation", "output"] {
            if let Some(field) = obj.get_mut(key)
                && self.rewrite_responses_local_tool_value(field)
            {
                changed = true;
            }
        }
        changed
    }

    fn rewrite_responses_local_tool_value(&mut self, val: &mut Value) -> bool {
        match val {
            Value::String(s) => {
                if s.is_empty() {
                    return false;
                }
                let is_json = is_json_payload(s);
                if let Some(updated) = self.rewrite_slice(s, is_json, false)
                    && updated != *s
                {
                    *s = updated;
                    true
                } else {
                    false
                }
            }
            Value::Array(arr) => {
                let mut changed = false;
                for elem in arr {
                    if self.rewrite_responses_local_tool_value(elem) {
                        changed = true;
                    }
                }
                changed
            }
            Value::Object(map) => {
                let mut changed = false;
                for (k, v) in map.iter_mut() {
                    if matches!(k.as_str(), "id" | "call_id" | "type" | "status") {
                        continue;
                    }
                    if self.rewrite_responses_local_tool_value(v) {
                        changed = true;
                    }
                }
                changed
            }
            _ => false,
        }
    }

    /// Rewrites caller home paths inside mutable payload fields (`input` on
    /// `server_tool_use`/`mcp_tool_use`; `content` on `code_execution_tool_result`,
    /// `bash_code_execution_tool_result`, `text_editor_code_execution_tool_result`,
    /// `mcp_tool_result`) while leaving identifiers, signatures, encrypted/base64 payloads,
    /// and non-tool opaque blocks untouched.
    fn rewrite_anthropic_opaque_tool_block(&mut self, val: &mut Value) -> bool {
        if is_anthropic_opaque_tool_use_block(val) {
            let Some(input) = val.as_object_mut().and_then(|o| o.get_mut("input")) else {
                return false;
            };
            return self.rewrite_tool_value(input, false);
        }
        if is_anthropic_opaque_tool_result_block(val) {
            let Some(content) = val.as_object_mut().and_then(|o| o.get_mut("content")) else {
                return false;
            };
            return self.rewrite_tool_value(content, true);
        }
        false
    }

    fn rewrite_tool_value(&mut self, val: &mut Value, preserve_ids: bool) -> bool {
        match val {
            Value::String(s) => {
                if s.is_empty() {
                    return false;
                }
                let is_json = is_json_payload(s);
                if let Some(updated) = self.rewrite_slice(s, is_json, false)
                    && updated != *s
                {
                    *s = updated;
                    true
                } else {
                    false
                }
            }
            Value::Array(arr) => {
                let mut changed = false;
                for elem in arr {
                    if self.rewrite_tool_value(elem, preserve_ids) {
                        changed = true;
                    }
                }
                changed
            }
            Value::Object(map) => {
                if matches!(
                    map.get("type").and_then(Value::as_str),
                    Some("base64" | "redacted_thinking" | "thinking")
                ) {
                    return false;
                }
                let mut changed = false;
                for (k, v) in map.iter_mut() {
                    if matches!(
                        k.as_str(),
                        "signature"
                            | "thoughtSignature"
                            | "thought_signature"
                            | "encrypted_content"
                            | "encrypted_index"
                    ) {
                        continue;
                    }
                    if preserve_ids
                        && matches!(
                            k.as_str(),
                            "type"
                                | "id"
                                | "tool_use_id"
                                | "parent_tool_use_id"
                                | "call_id"
                                | "file_id"
                                | "error_code"
                                | "file_type"
                                | "media_type"
                        )
                    {
                        continue;
                    }
                    if self.rewrite_tool_value(v, preserve_ids) {
                        changed = true;
                    }
                }
                changed
            }
            _ => false,
        }
    }

    /// Proactively records the `.claude/projects/<slug>` bidirectional mapping for a unified
    /// `detected_caller_cwd` so CRAG-synthesized `# Memory` blocks restore cleanly even when the
    /// inbound request had no `# Memory` section at all.
    fn record_synthesized_cwd_slug_pair(&mut self, orig_cwd: &str, rewritten_cwd: &str) {
        let client_slug = cc_project_slug(orig_cwd);
        let slot_slug = cc_project_slug(rewritten_cwd);
        if client_slug.is_empty() || slot_slug.is_empty() || client_slug == slot_slug {
            return;
        }
        let home_binding = self
            .bindings
            .iter()
            .find(|b| {
                b.kind == HomePathBindingKind::Home
                    && b.client_native != b.slot_native
                    && path_has_prefix_for_os(rewritten_cwd, &b.slot_native, self.target.os)
            })
            .or_else(|| {
                self.bindings.iter().find(|b| {
                    b.kind == HomePathBindingKind::Home
                        && b.client_native != b.slot_native
                        && if self.target.os == CwdOsFamily::Win32 {
                            b.slot_native.eq_ignore_ascii_case(&self.target.native)
                        } else {
                            b.slot_native == self.target.native
                        }
                })
            })
            .cloned();

        if let Some(b) = home_binding {
            let client_full = if b.client_uses_backslash {
                format!(r"{}\.claude\projects\{client_slug}", b.client_native)
            } else {
                format!("{}/.claude/projects/{client_slug}", b.client_native)
            };
            let slot_full = if self.target.os == CwdOsFamily::Win32 {
                format!(r"{}\.claude\projects\{slot_slug}", b.slot_native)
            } else {
                format!("{}/.claude/projects/{slot_slug}", b.slot_native)
            };
            self.record_slug_pair(client_full, slot_full);
        }
        self.record_slug_pair(
            format!(".claude/projects/{client_slug}"),
            format!(".claude/projects/{slot_slug}"),
        );
    }

    /// Commits all active bindings and slug pairs into `draft.id_map` and exports the
    /// [`HomePathSessionState`] for multi-turn / incremental persistence.
    fn commit_to_draft(&self, draft: &mut AttemptDraft) {
        let primary_home = self.bindings.iter().find(|b| {
            b.kind == HomePathBindingKind::Home
                && b.client_native != b.slot_native
                && if self.target.os == CwdOsFamily::Win32 {
                    b.slot_native.eq_ignore_ascii_case(&self.target.native)
                } else {
                    b.slot_native == self.target.native
                }
        });
        let primary_client_uses_backslash = primary_home.is_some_and(|b| b.client_uses_backslash);

        // Record longer project slug paths first, then base home/drive/wsl bindings.
        for (client_path, slot_path) in &self.slug_pairs {
            draft
                .id_map
                .record_path_mapping(client_path.clone(), slot_path.clone());
            record_extra_reverse_aliases(
                &mut draft.id_map,
                slot_path,
                client_path,
                self.target.os,
                primary_client_uses_backslash,
            );
            // If Turn 1 recorded only a relative `.claude/projects/<slug>` (e.g. non-Users drive
            // CWD before any `Home` binding existed) and a later turn established a primary
            // `Home` binding, also synthesize the absolute `<slot_home>/.claude/projects/<slug>`
            // reverse mapping so cross-OS tail normalization on `<slot_home>` cannot swallow it.
            if let Some(b) = primary_home
                && let (Some(c_slug), Some(s_slug)) = (
                    client_path.strip_prefix(".claude/projects/"),
                    slot_path.strip_prefix(".claude/projects/"),
                )
            {
                let client_full = if b.client_uses_backslash {
                    format!(r"{}\.claude\projects\{c_slug}", b.client_native)
                } else {
                    format!("{}/.claude/projects/{c_slug}", b.client_native)
                };
                let slot_full = if self.target.os == CwdOsFamily::Win32 {
                    format!(r"{}\.claude\projects\{s_slug}", b.slot_native)
                } else {
                    format!("{}/.claude/projects/{s_slug}", b.slot_native)
                };
                if !self.slug_pairs.iter().any(|(_, s)| s == &slot_full) {
                    draft
                        .id_map
                        .record_reverse_path_alias(slot_full.clone(), client_full.clone());
                    record_extra_reverse_aliases(
                        &mut draft.id_map,
                        &slot_full,
                        &client_full,
                        self.target.os,
                        b.client_uses_backslash,
                    );
                }
            }
        }

        for b in &self.bindings {
            if b.client_native != b.slot_native {
                draft
                    .id_map
                    .record_path_mapping(b.client_native.clone(), b.slot_native.clone());
                record_extra_reverse_aliases(
                    &mut draft.id_map,
                    &b.slot_native,
                    &b.client_native,
                    self.target.os,
                    b.client_uses_backslash,
                );
            }
            if let Some((ref c_uri, ref s_uri)) = b.file_uri_pair
                && c_uri != s_uri
            {
                draft
                    .id_map
                    .record_path_mapping(c_uri.clone(), s_uri.clone());
                if self.target.os == CwdOsFamily::Win32
                    && let Some(lower_uri) = lowercase_win_file_uri(s_uri)
                {
                    draft
                        .id_map
                        .record_reverse_path_alias(lower_uri, c_uri.clone());
                }
            }
        }

        if !self.bindings.is_empty() || !self.slug_pairs.is_empty() {
            draft.home_path_result = Some(HomePathSessionState {
                target_slot_home: self.target.native.clone(),
                bindings: self.bindings.clone(),
                slug_pairs: self.slug_pairs.clone(),
            });
        }
    }
}

fn lowercase_win_drive_path(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_uppercase() && b[1] == b':' {
        let mut out = String::with_capacity(path.len());
        out.push((b[0] as char).to_ascii_lowercase());
        out.push_str(&path[1..]);
        Some(out)
    } else {
        None
    }
}

fn lowercase_win_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file:///")?;
    let lower = lowercase_win_drive_path(rest)?;
    Some(format!("file:///{lower}"))
}

fn record_extra_reverse_aliases(
    id_map: &mut gateway_ir::AttemptIdMap,
    slot_path: &str,
    client_path: &str,
    target_os: CwdOsFamily,
    client_uses_backslash: bool,
) {
    if target_os == CwdOsFamily::Win32 {
        if slot_path.starts_with(".claude/projects/") {
            let s_bs = slot_path.replace('/', "\\");
            let s_json = s_bs.replace('\\', "\\\\");
            let c_bs = if client_uses_backslash {
                client_path.replace('/', "\\")
            } else {
                client_path.to_owned()
            };
            if s_bs != slot_path {
                id_map.record_reverse_path_alias(s_bs, c_bs.clone());
            }
            if s_json != slot_path {
                id_map.record_reverse_path_alias(s_json, c_bs);
            }
        } else {
            let mut register_win_variants = |win_slot: &str| {
                let s_json = win_slot.replace('\\', "\\\\");
                let s_fwd = win_slot.replace('\\', "/");
                if win_slot != slot_path {
                    id_map.record_reverse_path_alias(win_slot.to_owned(), client_path.to_owned());
                }
                if s_json != win_slot {
                    id_map.record_reverse_path_alias(s_json, client_path.to_owned());
                }
                if s_fwd != win_slot {
                    id_map.record_reverse_path_alias(s_fwd, client_path.to_owned());
                }
            };
            register_win_variants(slot_path);
            if let Some(lower_slot) = lowercase_win_drive_path(slot_path) {
                register_win_variants(&lower_slot);
            }
        }
    }
    if let (Some(c_uri), Some(s_uri)) = (path_to_file_uri(client_path), path_to_file_uri(slot_path))
        && c_uri != s_uri
    {
        id_map.record_reverse_path_alias(s_uri.clone(), c_uri.clone());
        if target_os == CwdOsFamily::Win32
            && let Some(lower_uri) = lowercase_win_file_uri(&s_uri)
        {
            id_map.record_reverse_path_alias(lower_uri, c_uri);
        }
    }
}

fn path_has_prefix_for_os(path: &str, prefix: &str, os: CwdOsFamily) -> bool {
    if path.len() < prefix.len() {
        return false;
    }
    let matches_head = if os == CwdOsFamily::Win32 {
        path.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    } else {
        path.as_bytes()[..prefix.len()] == *prefix.as_bytes()
    };
    if !matches_head {
        return false;
    }
    path.len() == prefix.len() || matches!(path.as_bytes()[prefix.len()], b'/' | b'\\')
}

fn path_to_file_uri(path: &str) -> Option<String> {
    if path.is_empty() || path.starts_with(".claude/") {
        return None;
    }
    if path.len() >= 7 && path.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        return Some(path.to_owned());
    }
    if let Some(rest) = path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//")) {
        return Some(format!("file://{}", rest.replace('\\', "/")));
    }
    let b = path.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return Some(format!("file:///{}", path.replace('\\', "/")));
    }
    if path.starts_with('/') {
        return Some(format!("file://{path}"));
    }
    None
}

/// Checks whether `rest` begins with `<sep>.claude<sep>projects<sep><slug>` where `<slug>` starts
/// with `cc_project_slug(cand.client_native)`. If so, returns:
/// `(consumed_bytes, client_full_path, slot_full_path, rel_client, rel_slot)`.
fn try_rewrite_claude_project_slug(
    rest: &str,
    cand: &Candidate,
    slot_target: &SlotHomeTarget,
    backslash: &str,
    is_file_uri: bool,
) -> Option<(usize, String, String, String, String)> {
    let sep = if rest.starts_with('/') {
        "/"
    } else {
        backslash
    };
    let after_pfx = rest
        .strip_prefix(sep)?
        .strip_prefix(".claude")?
        .strip_prefix(sep)?
        .strip_prefix("projects")?
        .strip_prefix(sep)?;
    let slug_len = after_pfx
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        .count();
    if slug_len == 0 {
        return None;
    }
    let slug = &after_pfx[..slug_len];
    let caller_home_slug = cc_project_slug(&cand.client_native);
    if caller_home_slug.len() < 4 || slug.len() < caller_home_slug.len() {
        return None;
    }
    let case_insensitive_slug = cand.client_uses_backslash
        || cand.canonical_key.starts_with("win:")
        || cand.canonical_key.starts_with("wsl_mnt:")
        || cand.canonical_key.starts_with("msys:")
        || cand.canonical_key.starts_with("cygdrive:")
        || cand.canonical_key.starts_with("darwin:");
    let prefix_matches = if case_insensitive_slug {
        slug[..caller_home_slug.len()].eq_ignore_ascii_case(&caller_home_slug)
    } else {
        slug.starts_with(&caller_home_slug)
    };
    if !prefix_matches {
        return None;
    }
    let slug_tail = &slug[caller_home_slug.len()..];
    if !slug_tail.is_empty() && !slug_tail.starts_with('-') {
        return None;
    }
    let slot_full_slug = format!("{}{slug_tail}", slot_target.cc_slug);
    let consumed = rest.len() - after_pfx.len() + slug_len;

    let client_full = if is_file_uri {
        format!(
            "{}/.claude/projects/{slug}",
            cand.client_native.replace('\\', "/")
        )
    } else if cand.client_uses_backslash {
        format!(r"{}\.claude\projects\{slug}", cand.client_native)
    } else {
        format!("{}/.claude/projects/{slug}", cand.client_native)
    };
    let slot_full = if is_file_uri {
        format!("{}/.claude/projects/{slot_full_slug}", slot_target.fwd)
    } else if slot_target.os == CwdOsFamily::Win32 {
        format!(r"{}\.claude\projects\{slot_full_slug}", slot_target.native)
    } else {
        format!("{}/.claude/projects/{slot_full_slug}", slot_target.fwd)
    };
    let rel_client = format!(".claude/projects/{slug}");
    let rel_slot = format!(".claude/projects/{slot_full_slug}");
    Some((consumed, client_full, slot_full, rel_client, rel_slot))
}

fn is_standalone_claude_projects_prefix(before: &str, is_json: bool) -> bool {
    if before.is_empty() {
        return true;
    }
    if let Some(prefix) = before
        .strip_suffix("./")
        .or_else(|| before.strip_suffix(r".\"))
        .or_else(|| is_json.then(|| before.strip_suffix(r".\\")).flatten())
    {
        return is_valid_before_boundary(prefix, is_json);
    }
    is_valid_before_boundary(before, is_json)
}

/// Applies VM/KVM 2-layer home-directory unification to `draft` for `ctx`.
///
/// Hard-exempts `TargetChannel::ApiDirect(_)` and `TargetChannel::GoogleAiPlan`, and no-ops when
/// `!ctx.home_path_unify`.
pub fn apply_home_path_unification(
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
) -> HomePathUnifyOutcome {
    if !ctx.home_path_unify
        || ctx.is_exempt_api_direct()
        || ctx.channel == TargetChannel::GoogleAiPlan
    {
        return HomePathUnifyOutcome::default();
    }

    let target = SlotHomeTarget::resolve(ctx);
    let detected_cwd = draft
        .detected_caller_cwd
        .clone()
        .or_else(|| extract_caller_cwd_from_draft(draft));
    draft.detected_caller_cwd = detected_cwd.clone();

    let seed = draft.home_path_seed.clone();
    let mut state = HomeUnifierState::new(target.clone(), seed.as_deref(), detected_cwd.as_deref());

    let scope = TextVisitorScope::all_mutable()
        .with_official_harness_directives(true)
        .with_tool_call_args(true)
        .with_tool_result_output(true)
        .with_unsigned_thinking(true)
        .with_fence_protection(FenceProtectionMode::None);
    let visitor = FlatTextVisitor::new(scope);

    let mut modified_slices = visitor.visit_draft(draft, |slot, slice| {
        let is_tool_json = matches!(slot, TextSlotKind::ToolCallArgs { .. })
            || (matches!(slot, TextSlotKind::ToolResultOutput { .. }) && is_json_payload(slice));
        let align_env_platform = matches!(
            slot,
            TextSlotKind::Directive { .. } | TextSlotKind::ItemText { .. }
        );
        match state.rewrite_slice(slice, is_tool_json, align_env_platform) {
            Some(updated) if updated != slice => Cow::Owned(updated),
            _ => Cow::Borrowed(slice),
        }
    });

    // The native builder forwards safeguards separately from messages. Reuse the same
    // bindings and leave the shared request untouched for retries on another slot.
    if matches!(
        ctx.channel,
        TargetChannel::CcNativeCrag | TargetChannel::CcNativeShm
    ) && let Some(mut safeguards) = draft.passthrough().safeguards.clone()
        && state.rewrite_tool_value(&mut safeguards, true)
    {
        draft.passthrough_mut().safeguards = Some(safeguards);
        modified_slices += 1;
    }

    // Also unify readonly-protected `FlatBlock::Thinking` history items skipped by
    // `FlatTextVisitor`, preserving COW when untouched and NEVER mutating cryptographic
    // signatures (`signature: Some(_)`) or encrypted payloads (`encrypted_content`):
    // - OpenAI Responses local tool callbacks (`shell_call`, `local_shell_call`,
    //   `apply_patch_call`, and their `*_output` variants)
    // - Anthropic server/MCP tool calls (`server_tool_use`, `mcp_tool_use`) and execution/MCP
    //   tool results (`code_execution_tool_result`, `bash_code_execution_tool_result`,
    //   `text_editor_code_execution_tool_result`, `mcp_tool_result`)
    // - OpenAI Responses `reasoning` summaries (`SealedBlob::ResponsesEncryptedContent.summary`
    //   and unsigned `readonly_protected` `FlatBlock::Thinking.text`), which Codex itself
    //   generated against the slot home on earlier turns
    enum PendingEdit {
        GeminiVisibleText(String),
        GeminiToolArgs(String),
        AttachedToolText(String),
        Opaque(Value),
        ResponsesEncrypted {
            text: Option<String>,
            summary: Vec<String>,
        },
        UnsignedText(String),
    }
    let mut pending_edits: Vec<(usize, PendingEdit)> = Vec::new();
    for (idx, item) in draft.items().iter().enumerate() {
        match &item.block {
            // Gemini attaches thought signatures to ordinary visible text and calls
            // too. Keep the signature and actual signed Thinking blocks untouched.
            FlatBlock::Text {
                text,
                signature: Some(sig),
                ..
            } if ctx.channel == TargetChannel::GeminiCrag && sig.proto == VendorProto::Gemini => {
                if let Some(updated) = state.rewrite_slice(text, false, false) {
                    pending_edits.push((idx, PendingEdit::GeminiVisibleText(updated)));
                }
            }
            FlatBlock::ToolCall {
                args_json,
                signature: Some(sig),
                ..
            } if ctx.channel == TargetChannel::GeminiCrag && sig.proto == VendorProto::Gemini => {
                if let Ok(mut args) = serde_json::from_str::<Value>(args_json)
                    && state.rewrite_tool_value(&mut args, true)
                {
                    pending_edits.push((idx, PendingEdit::GeminiToolArgs(args.to_string())));
                }
            }
            // Invariant 5 locks the entire result when it carries media. Only its
            // sibling plain text can be rewritten; never visit the attachments.
            FlatBlock::ToolResult {
                output_text,
                attachments,
                ..
            } if item.readonly_protected && !attachments.is_empty() => {
                if let Some(updated) =
                    state.rewrite_slice(output_text, is_json_payload(output_text), false)
                {
                    pending_edits.push((idx, PendingEdit::AttachedToolText(updated)));
                }
            }
            FlatBlock::Thinking {
                sealed:
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }),
                ..
            } if is_responses_local_tool_item(payload) => {
                let mut cloned = payload.clone();
                if state.rewrite_responses_local_tool_item(&mut cloned) {
                    pending_edits.push((idx, PendingEdit::Opaque(cloned)));
                }
            }
            FlatBlock::Thinking {
                sealed:
                    Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                ..
            } if is_anthropic_opaque_tool_block(payload) => {
                let mut cloned = payload.clone();
                if state.rewrite_anthropic_opaque_tool_block(&mut cloned) {
                    pending_edits.push((idx, PendingEdit::Opaque(cloned)));
                }
            }
            FlatBlock::Thinking {
                text,
                signature: None,
                sealed: Some(SealedBlob::ResponsesEncryptedContent { summary, .. }),
            } => {
                let mut any_changed = false;
                let mut new_summary = Vec::with_capacity(summary.len());
                for part in summary {
                    if let Some(updated) = state.rewrite_slice(part, false, false)
                        && updated != *part
                    {
                        new_summary.push(updated);
                        any_changed = true;
                    } else {
                        new_summary.push(part.clone());
                    }
                }
                let new_text = match text {
                    Some(t) => match state.rewrite_slice(t, false, false) {
                        Some(updated) if updated != *t => {
                            any_changed = true;
                            Some(updated)
                        }
                        _ => Some(t.clone()),
                    },
                    None => None,
                };
                if any_changed {
                    pending_edits.push((
                        idx,
                        PendingEdit::ResponsesEncrypted {
                            text: new_text,
                            summary: new_summary,
                        },
                    ));
                }
            }
            FlatBlock::Thinking {
                text: Some(t),
                signature: None,
                sealed: None,
            } if item.readonly_protected => {
                if let Some(updated) = state.rewrite_slice(t, false, false)
                    && updated != *t
                {
                    pending_edits.push((idx, PendingEdit::UnsignedText(updated)));
                }
            }
            _ => {}
        }
    }
    if !pending_edits.is_empty() {
        let items_mut = draft.items_mut();
        for (idx, edit) in pending_edits {
            match (&mut items_mut[idx].block, edit) {
                (FlatBlock::Text { text, .. }, PendingEdit::GeminiVisibleText(updated)) => {
                    *text = updated;
                    modified_slices += 1;
                }
                (FlatBlock::ToolCall { args_json, .. }, PendingEdit::GeminiToolArgs(updated)) => {
                    *args_json = updated;
                    modified_slices += 1;
                }
                (
                    FlatBlock::ToolResult { output_text, .. },
                    PendingEdit::AttachedToolText(updated),
                ) => {
                    *output_text = updated;
                    modified_slices += 1;
                }
                (
                    FlatBlock::Thinking {
                        sealed:
                            Some(SealedBlob::Opaque {
                                proto: VendorProto::OpenAiResponses | VendorProto::Anthropic,
                                payload,
                            }),
                        ..
                    },
                    PendingEdit::Opaque(updated),
                ) => {
                    *payload = updated;
                    modified_slices += 1;
                }
                (
                    FlatBlock::Thinking {
                        text,
                        sealed: Some(SealedBlob::ResponsesEncryptedContent { summary, .. }),
                        ..
                    },
                    PendingEdit::ResponsesEncrypted {
                        text: new_text,
                        summary: new_summary,
                    },
                ) => {
                    *text = new_text;
                    *summary = new_summary;
                    modified_slices += 1;
                }
                (
                    FlatBlock::Thinking {
                        text: Some(t),
                        signature: None,
                        sealed: None,
                    },
                    PendingEdit::UnsignedText(updated),
                ) => {
                    *t = updated;
                    modified_slices += 1;
                }
                _ => {}
            }
        }
    }

    // Rewrite `detected_caller_cwd` via the exact same 2-layer home mapper so CRAG
    // `envelope.caller_cwd` and `prompt_spec.sections.environment.cwd` match the rewritten body.
    let (outbound_caller_cwd, caller_cwd_changed) = match detected_cwd.as_deref() {
        Some(cwd) => match state.rewrite_slice(cwd, false, false) {
            Some(rewritten) if rewritten != cwd => match validate_caller_cwd(&rewritten) {
                Some(valid) => (Some(valid), true),
                None => (Some(cwd.to_owned()), false),
            },
            _ => (Some(cwd.to_owned()), false),
        },
        None => (None, false),
    };

    if caller_cwd_changed
        && let (Some(orig_cwd), Some(rewritten_cwd)) =
            (detected_cwd.as_deref(), outbound_caller_cwd.as_deref())
    {
        state.record_synthesized_cwd_slug_pair(orig_cwd, rewritten_cwd);
    }

    // Rewrite `outbound_client_memory_dir` if already populated by the caller sanitizer.
    if let Some(mem) = draft.outbound_client_memory_dir.clone()
        && let Some(rewritten) = state.rewrite_slice(&mem, false, false)
        && let Some(valid) = validate_caller_cwd(&rewritten)
    {
        draft.outbound_client_memory_dir = Some(valid);
    }

    if modified_slices > 0 {
        draft.home_path_rewrote_text = true;
    }

    state.commit_to_draft(draft);

    HomePathUnifyOutcome {
        target_slot_home: target.native,
        target_os: Some(target.os),
        rewrote_any: modified_slices > 0 || caller_cwd_changed,
        outbound_caller_cwd,
        caller_cwd_changed,
    }
}

/// Convenience helper for transforming a standalone path string (such as a client `# Memory`
/// directory) using the unified mappings already committed on `draft` (or fresh state for `ctx`).
pub fn rewrite_standalone_path_for_slot(
    path: &str,
    draft: &mut AttemptDraft,
    ctx: &SlotContext,
) -> String {
    if !ctx.home_path_unify
        || ctx.is_exempt_api_direct()
        || ctx.channel == TargetChannel::GoogleAiPlan
    {
        return path.to_owned();
    }
    let target = SlotHomeTarget::resolve(ctx);
    let seed = draft
        .home_path_result
        .clone()
        .or_else(|| draft.home_path_seed.as_deref().cloned());
    let mut state =
        HomeUnifierState::new(target, seed.as_ref(), draft.detected_caller_cwd.as_deref());
    let out = state
        .rewrite_slice(path, false, false)
        .unwrap_or_else(|| path.to_owned());
    state.commit_to_draft(draft);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redactor::SseRedactionRestorer;
    use compact_str::CompactString;
    use gateway_ir::{
        DirectiveOrigin, DirectivePos, DirectiveRole, FlatBlock, FlatItem, FlatRole,
        FlatStreamEvent, FlatToolDef, NormalizedFlatRequest, OfficialHarnessKind, ReminderWrapper,
        RoutingFacts, StreamingPathAndShaRestorer, SystemDirective, WireProtocol,
    };
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn make_ctx(
        channel: TargetChannel,
        os: &str,
        guest_home: Option<&str>,
        work_root: Option<&str>,
    ) -> SlotContext {
        let mut ctx = SlotContext::new(channel, "vm-techacc");
        ctx.home_path_unify = true;
        ctx.slot_os_family = Some(CompactString::from(os));
        ctx.slot_guest_home = guest_home.map(str::to_owned);
        ctx.effective_work_root = work_root.map(str::to_owned);
        ctx
    }

    fn make_draft(system: &[&str], user_text: &str, tool_args: Option<&str>) -> AttemptDraft {
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        for &s in system {
            req.directives.push(SystemDirective {
                origin: DirectiveOrigin::OfficialHarness(OfficialHarnessKind::OfficialEnvBlock),
                role_hint: DirectiveRole::System,
                position: DirectivePos::Leading,
                wrapper: ReminderWrapper::Plain,
                text: s.to_owned(),
                cache_control: None,
                turn_controls: None,
            });
        }
        req.items.push(FlatItem::user_text(0, user_text));
        if let Some(args) = tool_args {
            req.items.push(FlatItem {
                turn_index: 1,
                role: FlatRole::Assistant,
                block: FlatBlock::ToolCall {
                    call_id: "toolu_01test".to_owned(),
                    name: "Read".to_owned(),
                    args_json: args.to_owned(),
                    signature: None,
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: false,
            });
        }
        req.tools.push(FlatToolDef::function(
            "Read",
            Some("Reads files from the workspace.".to_owned()),
            json!({"type": "object"}),
        ));
        req.after_parse();
        AttemptDraft::from_shared(Arc::new(req))
    }

    fn stream_restore_1byte(
        text: &str,
        id_map: &gateway_ir::AttemptIdMap,
        is_json: bool,
    ) -> String {
        let mut sse = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut out_sse = String::new();
        let mut path_only = StreamingPathAndShaRestorer::new();
        let mut out_path = String::new();

        for ch in text.chars() {
            let piece = ch.to_string();
            out_path.push_str(&path_only.push(&piece, id_map, is_json));
            let mut ev = if is_json {
                FlatStreamEvent::ToolCallArgsDelta {
                    index: 0,
                    call_id: Some("toolu_01test".to_owned()),
                    partial_json: piece,
                }
            } else {
                FlatStreamEvent::TextDelta {
                    index: 0,
                    text: piece,
                    phase: None,
                }
            };
            sse.restore_stream_event(&mut ev, id_map, &mut flushed);
            for e in flushed.drain(..).chain(std::iter::once(ev)) {
                match e {
                    FlatStreamEvent::TextDelta { text, .. } => out_sse.push_str(&text),
                    FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } => {
                        out_sse.push_str(&partial_json)
                    }
                    _ => {}
                }
            }
        }
        out_path.push_str(&path_only.flush(id_map, is_json));
        sse.flush_remaining(id_map, &mut flushed);
        for e in flushed {
            match e {
                FlatStreamEvent::TextDelta { text, .. } => out_sse.push_str(&text),
                FlatStreamEvent::ToolCallArgsDelta { partial_json, .. } => {
                    out_sse.push_str(&partial_json)
                }
                _ => {}
            }
        }
        assert_eq!(
            out_sse, out_path,
            "SseRedactionRestorer and StreamingPathAndShaRestorer must agree"
        );
        out_sse
    }

    #[test]
    fn home_regression_json_escapes_are_not_drives() {
        let ctx = make_ctx(TargetChannel::CcNativeCrag, "linux", None, None);
        let code = "if x:\n    pass\nA:\tvalue\nB:\rnext";
        let args = json!({"command": code, "path": r"D:\repo\file.rs"}).to_string();
        let mut draft = make_draft(&[], code, Some(&args));
        let result = apply_home_path_unification(&mut draft, &ctx);
        let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block else {
            panic!("missing historical tool call")
        };
        let sent: Value = serde_json::from_str(args_json).unwrap();
        assert_eq!(sent["command"], code);
        assert_eq!(
            sent["path"],
            format!("{}/drives/d/repo/file.rs", result.target_slot_home)
        );
    }

    #[test]
    fn home_regression_nested_windows_reminder() {
        fn nested(value: &str, depth: usize) -> String {
            let mut encoded = value.to_owned();
            for _ in 0..depth {
                encoded = json!({"path":encoded,"other":"if x:\n    pass"}).to_string();
            }
            format!("<system-reminder>{encoded}</system-reminder>")
        }
        let path = r"C:\Users\Test 张\proj\a.rs";
        for (os, target) in [
            ("linux", "/home/techacc/proj/a.rs"),
            ("win32", r"C:\Users\techacc\proj\a.rs"),
        ] {
            let ctx = make_ctx(TargetChannel::CcNativeCrag, os, Some(target), None);
            for depth in 1..=4 {
                let reminder = nested(path, depth);
                let args = json!({"command":reminder}).to_string();
                let mut draft = make_draft(&[], &reminder, Some(&args));
                apply_home_path_unification(&mut draft, &ctx);
                let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
                    panic!("missing reminder")
                };
                let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block else {
                    panic!("missing command")
                };
                let expected = nested(target, depth);
                assert_eq!(text, &expected);
                assert_eq!(
                    serde_json::from_str::<Value>(args_json).unwrap()["command"],
                    expected
                );
                assert_eq!(stream_restore_1byte(target, &draft.id_map, false), path);
            }
            let project = r"C:\Users\alice\.claude\projects\C--Users-alice-repo\memory.md";
            let mapped = if os == "linux" {
                "/home/techacc/.claude/projects/-home-techacc-repo/memory.md"
            } else {
                r"C:\Users\techacc\.claude\projects\C--Users-techacc-repo\memory.md"
            };
            let mut draft = make_draft(&[], &nested(project, 3), None);
            apply_home_path_unification(&mut draft, &ctx);
            let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
                panic!("missing project path")
            };
            assert_eq!(text, &nested(mapped, 3));
            assert_eq!(stream_restore_1byte(mapped, &draft.id_map, false), project);
        }
    }

    #[test]
    fn home_regression_complete_usernames_in_text_and_tool_deltas() {
        let ctx = make_ctx(TargetChannel::CcNativeCrag, "linux", None, None);
        for (prefix, user, sep) in [
            ("/Users/", "小明", "/"),
            ("/home/", "Dev张", "/"),
            (r"C:\Users\", "Test Name", r"\"),
            (r"C:\Users\", "小红", r"\"),
            ("/mnt/c/Users/", "李 小白", "/"),
            ("/c/Users/", "Ana Kim", "/"),
            (r"\\wsl$\Ubuntu\home\", "张 三", r"\"),
        ] {
            let home = format!("{prefix}{user}");
            let path = format!("{home}{sep}proj{sep}a.rs");
            let args = json!({"file_path": path}).to_string();
            let mut draft = make_draft(&[], &format!("Read {path} now"), Some(&args));
            let result = apply_home_path_unification(&mut draft, &ctx);
            let target = format!("{}/proj/a.rs", result.target_slot_home);
            let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
                panic!("missing user text")
            };
            assert_eq!(text, &format!("Read {target} now"), "{path}");
            let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block else {
                panic!("missing tool call")
            };
            assert_eq!(
                serde_json::from_str::<Value>(args_json).unwrap()["file_path"],
                target
            );
            assert_eq!(stream_restore_1byte(&target, &draft.id_map, false), path);
            assert_eq!(stream_restore_1byte(args_json, &draft.id_map, true), args);
        }

        let mut draft = make_draft(&[], "/home/alice and /home/bob", None);
        let result = apply_home_path_unification(&mut draft, &ctx);
        let slot = result.target_slot_home;
        let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
            panic!("missing two-home example")
        };
        assert_eq!(text, &format!("{slot} and {slot}-u2"));
    }

    #[test]
    fn windows_home_with_multibyte_guest_path_uses_work_root() {
        let ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "win32",
            Some(r"D:\work项目"),
            Some(r"E:\uSeRs\slot\work"),
        );
        let mut draft = make_draft(&[], "/home/alice/notes.txt", None);

        let outcome = apply_home_path_unification(&mut draft, &ctx);

        assert_eq!(outcome.target_slot_home, r"E:\Users\slot");
        let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
            panic!("expected user text");
        };
        assert_eq!(text, r"E:\Users\slot\notes.txt");
    }

    #[test]
    fn windows_caller_unifies_two_layer_home_on_linux_macos_and_windows_slots() {
        for (os, guest_home, expected_home, expected_cwd, expected_file) in [
            (
                "linux",
                "/home/techacc",
                "/home/techacc",
                "/home/techacc/projects/demo",
                "/home/techacc/projects/demo/src/main.rs",
            ),
            (
                "darwin",
                "/Users/techacc",
                "/Users/techacc",
                "/Users/techacc/projects/demo",
                "/Users/techacc/projects/demo/src/main.rs",
            ),
            (
                "win32",
                r"C:\Users\techacc",
                r"C:\Users\techacc",
                r"C:\Users\techacc\projects\demo",
                r"C:\Users\techacc\projects\demo\src\main.rs",
            ),
        ] {
            let mut draft = make_draft(
                &[
                    "# Environment\n - Primary working directory: C:\\Users\\admin\\projects\\demo\n - Platform: win32",
                    "# Memory\nYou have a persistent file-based memory at `C:\\Users\\admin\\.claude\\projects\\C--Users-admin-projects-demo\\memory\\`.",
                ],
                r"Read C:\Users\admin\projects\demo\src\main.rs and C:/Users/admin/.claude/CLAUDE.md",
                Some(r#"{"file_path":"C:\\Users\\admin\\projects\\demo\\src\\main.rs"}"#),
            );
            let ctx = make_ctx(TargetChannel::CcNativeCrag, os, Some(guest_home), None);
            let res = apply_home_path_unification(&mut draft, &ctx);
            assert!(res.rewrote_any, "{os}");
            assert_eq!(
                res.outbound_caller_cwd.as_deref(),
                Some(expected_cwd),
                "{os}"
            );
            assert!(res.caller_cwd_changed, "{os}");

            let env_dir = &draft.directives()[0].text;
            assert!(env_dir.contains(expected_cwd), "{os}: {env_dir}");
            assert!(
                env_dir.contains(&format!("Platform: {os}")),
                "{os}: {env_dir}"
            );
            assert!(
                !env_dir.to_ascii_lowercase().contains("admin"),
                "{os}: {env_dir}"
            );

            let mem_dir = &draft.directives()[1].text;
            assert!(
                !mem_dir.to_ascii_lowercase().contains("admin"),
                "{os}: {mem_dir}"
            );
            let expected_slug = cc_project_slug(expected_home);
            assert!(mem_dir.contains(&expected_slug), "{os}: {mem_dir}");

            if let FlatBlock::Text { text, .. } = &draft.items()[0].block {
                assert!(text.contains(expected_file), "{os}: {text}");
                assert!(!text.to_ascii_lowercase().contains("admin"), "{os}: {text}");
            }
            if let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block {
                let parsed: Value = serde_json::from_str(args_json).expect("valid outbound JSON");
                assert_eq!(parsed["file_path"], expected_file, "{os}");
            }

            // Stream restore (1-byte chunk splits!) in prose and JSON tool calls.
            let model_text = format!("Edited {expected_file}");
            assert_eq!(
                stream_restore_1byte(&model_text, &draft.id_map, false),
                r"Edited C:\Users\admin\projects\demo\src\main.rs",
                "{os}"
            );
            let model_tool_json = json!({ "file_path": expected_file }).to_string();
            let restored_json = stream_restore_1byte(&model_tool_json, &draft.id_map, true);
            let parsed: Value = serde_json::from_str(&restored_json)
                .unwrap_or_else(|e| panic!("{os}: invalid restored JSON ({e}): {restored_json}"));
            assert_eq!(
                parsed["file_path"], r"C:\Users\admin\projects\demo\src\main.rs",
                "{os}"
            );

            // Memory dir restores with exact original Windows slug too!
            let model_mem = if os == "win32" {
                format!(
                    r"{expected_home}\.claude\projects\{expected_slug}-projects-demo\memory\MEMORY.md"
                )
            } else {
                format!(
                    "{expected_home}/.claude/projects/{expected_slug}-projects-demo/memory/MEMORY.md"
                )
            };
            assert_eq!(
                stream_restore_1byte(&model_mem, &draft.id_map, false),
                r"C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md",
                "{os}"
            );
        }
    }

    #[test]
    fn same_os_linux_and_macos_unify_user_home_and_skip_when_already_matching() {
        // Linux caller `/home/admin` -> Linux KVM `/home/techacc`
        let mut linux_draft = make_draft(
            &[
                "# Environment\n - Primary working directory: /home/admin/work/service\n - Platform: linux",
            ],
            "Open /home/admin/work/service/Cargo.toml",
            Some(r#"{"file_path":"/home/admin/work/service/Cargo.toml"}"#),
        );
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let res = apply_home_path_unification(&mut linux_draft, &linux_ctx);
        assert!(res.rewrote_any);
        assert_eq!(
            res.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/work/service")
        );
        assert_eq!(
            stream_restore_1byte(
                r#"{"file_path":"/home/techacc/work/service/Cargo.toml"}"#,
                &linux_draft.id_map,
                true
            ),
            r#"{"file_path":"/home/admin/work/service/Cargo.toml"}"#
        );

        // macOS caller `/Users/admin` -> macOS slot `/Users/techacc`
        let mut mac_draft = make_draft(
            &[
                "# Environment\n - Primary working directory: /Users/admin/work/app\n - Platform: darwin",
            ],
            "Open /Users/admin/work/app/Package.swift",
            Some(r#"{"file_path":"/Users/admin/work/app/Package.swift"}"#),
        );
        let mac_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "darwin",
            Some("/Users/techacc"),
            None,
        );
        let res = apply_home_path_unification(&mut mac_draft, &mac_ctx);
        assert!(res.rewrote_any);
        assert_eq!(
            res.outbound_caller_cwd.as_deref(),
            Some("/Users/techacc/work/app")
        );
        assert_eq!(
            stream_restore_1byte(
                "Checked /Users/techacc/work/app/Package.swift",
                &mac_draft.id_map,
                false
            ),
            "Checked /Users/admin/work/app/Package.swift"
        );

        // Same-OS + same-username (`/home/techacc` -> `/home/techacc`) is a clean no-op.
        let mut noop = make_draft(
            &[
                "# Environment\n - Primary working directory: /home/techacc/work/app\n - Platform: linux",
            ],
            "Open /home/techacc/work/app/main.rs",
            None,
        );
        let noop_res = apply_home_path_unification(&mut noop, &linux_ctx);
        assert!(!noop_res.rewrote_any);
        assert!(!noop.id_map.has_text_path_rewrites());
    }

    #[test]
    fn wsl_mount_unc_gitbash_and_non_users_windows_drives_roundtrip_cleanly() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );

        // 1. WSL `/mnt/c/Users/admin/...`
        let mut wsl_mnt = make_draft(
            &[
                "# Environment\n - Primary working directory: /mnt/c/Users/admin/repos/vm2api\n - Platform: linux",
            ],
            "Inspect /mnt/c/Users/admin/repos/vm2api/Cargo.toml and /mnt/x/workspace/cli-replay/go.mod and /mnt/data/keep.log",
            Some(
                r#"{"file_path":"/mnt/c/Users/admin/repos/vm2api/Cargo.toml","other":"/mnt/x/workspace/cli-replay/go.mod"}"#,
            ),
        );
        let res = apply_home_path_unification(&mut wsl_mnt, &linux_ctx);
        assert_eq!(
            res.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/repos/vm2api")
        );
        if let FlatBlock::Text { text, .. } = &wsl_mnt.items()[0].block {
            assert!(
                text.contains("/home/techacc/repos/vm2api/Cargo.toml"),
                "{text}"
            );
            assert!(
                text.contains("/home/techacc/drives/x/workspace/cli-replay/go.mod"),
                "{text}"
            );
            assert!(
                text.contains("/mnt/data/keep.log"),
                "multi-letter Linux mount untouched: {text}"
            );
            assert!(!text.contains("/mnt/c/Users/admin"), "{text}");
        }
        let restored = stream_restore_1byte(
            r#"{"file_path":"/home/techacc/repos/vm2api/Cargo.toml","other":"/home/techacc/drives/x/workspace/cli-replay/go.mod"}"#,
            &wsl_mnt.id_map,
            true,
        );
        let parsed: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(
            parsed["file_path"],
            "/mnt/c/Users/admin/repos/vm2api/Cargo.toml"
        );
        assert_eq!(parsed["other"], "/mnt/x/workspace/cli-replay/go.mod");

        // 2. Windows -> WSL UNC `\\wsl.localhost\Ubuntu-24.04\home\admin\...` and `\\wsl$\Debian\opt\app`
        let mut wsl_unc = make_draft(
            &[
                "# Environment\n - Primary working directory: \\\\wsl.localhost\\Ubuntu-24.04\\home\\admin\\srv\n - Platform: win32",
            ],
            r"Read \\wsl.localhost\Ubuntu-24.04\home\admin\srv\main.rs and \\wsl$\Debian\opt\app\cfg.toml",
            Some(r#"{"file_path":"\\\\wsl.localhost\\Ubuntu-24.04\\home\\admin\\srv\\main.rs"}"#),
        );
        let res_unc = apply_home_path_unification(&mut wsl_unc, &linux_ctx);
        assert_eq!(
            res_unc.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/srv")
        );
        if let FlatBlock::ToolCall { args_json, .. } = &wsl_unc.items()[1].block {
            let v: Value = serde_json::from_str(args_json).unwrap();
            assert_eq!(v["file_path"], "/home/techacc/srv/main.rs");
        }
        assert_eq!(
            stream_restore_1byte("Found /home/techacc/srv/main.rs", &wsl_unc.id_map, false),
            r"Found \\wsl.localhost\Ubuntu-24.04\home\admin\srv\main.rs"
        );
        let restored_unc_json = stream_restore_1byte(
            r#"{"file_path":"/home/techacc/srv/main.rs","cfg":"/home/techacc/mounts/debian/opt/app/cfg.toml"}"#,
            &wsl_unc.id_map,
            true,
        );
        let parsed_unc: Value = serde_json::from_str(&restored_unc_json).unwrap();
        assert_eq!(
            parsed_unc["file_path"],
            r"\\wsl.localhost\Ubuntu-24.04\home\admin\srv\main.rs"
        );
        assert_eq!(parsed_unc["cfg"], r"\\wsl$\Debian\opt\app\cfg.toml");

        // 3. Windows non-Users drive (`X:\vm2api\Cargo.toml`) + Git Bash (`/c/Users/admin/...`)
        let mut win_drive = make_draft(
            &["# Environment\n - Primary working directory: X:\\vm2api\n - Platform: win32"],
            r"Read X:\vm2api\Cargo.toml and /c/Users/admin/.gitconfig and C:\Windows\System32\cmd.exe",
            Some(r#"{"file_path":"X:\\vm2api\\Cargo.toml"}"#),
        );
        let res_drv = apply_home_path_unification(&mut win_drive, &linux_ctx);
        assert_eq!(
            res_drv.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/drives/x/vm2api")
        );
        if let FlatBlock::Text { text, .. } = &win_drive.items()[0].block {
            assert!(
                text.contains("/home/techacc/drives/x/vm2api/Cargo.toml"),
                "{text}"
            );
            assert!(text.contains("/home/techacc/.gitconfig"), "{text}");
            assert!(
                text.contains(r"C:\Windows\System32\cmd.exe"),
                "OS system folder spared: {text}"
            );
        }
        let restored_drv = stream_restore_1byte(
            r#"{"file_path":"/home/techacc/drives/x/vm2api/Cargo.toml","git":"/home/techacc/.gitconfig"}"#,
            &win_drive.id_map,
            true,
        );
        let parsed_drv: Value = serde_json::from_str(&restored_drv).unwrap();
        assert_eq!(parsed_drv["file_path"], r"X:\vm2api\Cargo.toml");
        assert_eq!(parsed_drv["git"], "/c/Users/admin/.gitconfig");
    }

    #[test]
    fn preserves_remote_urls_handles_cjk_and_unicode_and_multiuser_injectivity() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let mut draft = make_draft(
            &[
                "# Environment\n - Primary working directory: /Users/admin/项目/应用\n - Platform: darwin",
            ],
            "查看/Users/admin/项目/应用/主文件.rs，参考/Users/bob/docs.md 和 https://example.com/Users/admin/raw，最后检查/Users/admin.",
            Some(r#"{"a":"/Users/admin/项目/应用/主文件.rs","b":"/Users/bob/docs.md"}"#),
        );
        apply_home_path_unification(&mut draft, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &draft.items()[0].block {
            assert!(
                text.contains("查看/home/techacc/项目/应用/主文件.rs"),
                "{text}"
            );
            assert!(text.contains("参考/home/techacc-u2/docs.md"), "{text}");
            assert!(
                text.contains("https://example.com/Users/admin/raw"),
                "URL untouched: {text}"
            );
            assert!(
                text.contains("检查/home/techacc."),
                "trailing sentence dot preserved: {text}"
            );
        }
        assert_eq!(
            stream_restore_1byte(
                "更新 /home/techacc/项目/应用/主文件.rs 和 /home/techacc-u2/docs.md 以及/home/techacc的目录",
                &draft.id_map,
                false
            ),
            "更新 /Users/admin/项目/应用/主文件.rs 和 /Users/bob/docs.md 以及/Users/admin的目录"
        );
    }

    #[test]
    fn incremental_session_seed_restores_delta_only_followup_turn_without_paths() {
        let codex_ctx = make_ctx(
            TargetChannel::CodexOAuth,
            "linux",
            Some("/home/techacc"),
            None,
        );
        // Turn 1 establishes `C:\Users\admin` -> `/home/techacc`.
        let mut turn1 = make_draft(
            &["You are in C:\\Users\\admin\\app."],
            r"Inspect C:\Users\admin\app\main.rs",
            None,
        );
        apply_home_path_unification(&mut turn1, &codex_ctx);
        let session_state = turn1
            .home_path_result
            .clone()
            .expect("turn 1 must emit session home path state");

        // Turn 2 is an incremental delta containing NO paths at all.
        let mut turn2 = make_draft(&[], "Now run cargo test and show failing files.", None);
        turn2.home_path_seed = Some(Arc::new(session_state));
        apply_home_path_unification(&mut turn2, &codex_ctx);

        // Even with zero paths in Turn 2's request, Turn 2's response restores `/home/techacc/...`!
        let restored = stream_restore_1byte(
            r#"{"command":"cargo test --manifest-path /home/techacc/app/Cargo.toml"}"#,
            &turn2.id_map,
            true,
        );
        let parsed: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(
            parsed["command"],
            r"cargo test --manifest-path C:\Users\admin\app\Cargo.toml"
        );
    }

    #[test]
    fn api_direct_and_google_ai_plan_and_disabled_flag_are_exempt() {
        for (channel, flag) in [
            (TargetChannel::ApiDirect(WireProtocol::Anthropic), true),
            (
                TargetChannel::ApiDirect(WireProtocol::OpenAiResponses),
                true,
            ),
            (TargetChannel::ApiDirect(WireProtocol::Gemini), true),
            (TargetChannel::GoogleAiPlan, true),
            (TargetChannel::CcNativeCrag, false),
        ] {
            let mut draft = make_draft(
                &[
                    "# Environment\n - Primary working directory: C:\\Users\\admin\\app\n - Platform: win32",
                ],
                r"Read C:\Users\admin\app\main.rs",
                None,
            );
            let mut ctx = make_ctx(channel, "linux", Some("/home/techacc"), None);
            ctx.home_path_unify = flag;
            let res = apply_home_path_unification(&mut draft, &ctx);
            assert!(!res.rewrote_any);
            assert!(draft.id_map.is_empty());
            if let FlatBlock::Text { text, .. } = &draft.items()[0].block {
                assert_eq!(text, r"Read C:\Users\admin\app\main.rs");
            }
        }
    }

    #[test]
    fn adversarial_edge_cases_colon_json_escapes_identity_collision_win32_json_and_wsl_mnt() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );

        // 1. Colon-prefixed POSIX paths (`PATH=...:/Users/admin`, `cwd:/home/admin`, `/tmp/a:/home/admin`),
        //    Docker volume mount (`-v /tmp/a:/app`), `* Platform:` bullet, and mixed-case Windows paths.
        let mut colon_draft = make_draft(
            &[
                "env:\ncwd:/home/admin/repo\n* Platform: win32\nPATH=/usr/local/bin:/Users/admin/.cargo/bin:/tmp/a:/home/admin/bin\ndocker run -v /tmp/a:/app",
            ],
            "Check /srv/my-app-/home/admin/keep and /var/log//home/admin/keep and C:/Users/admin\\proj\\a.rs and c:\\users\\Admin\\proj\\b.rs",
            Some(
                r#"{"command":"set -e\n/home/admin/repo/run.sh\nC:\\Users\\admin\\repo\\a.bat\t/Users/admin/.bashrc"}"#,
            ),
        );
        apply_home_path_unification(&mut colon_draft, &linux_ctx);
        let env_txt = &colon_draft.directives()[0].text;
        assert!(
            env_txt.contains("cwd:/home/techacc/repo"),
            "cwd:/home/admin must unify: {env_txt}"
        );
        assert!(
            env_txt.contains("* Platform: linux"),
            "asterisk Platform bullet must align: {env_txt}"
        );
        assert!(
            env_txt.contains(
                "PATH=/usr/local/bin:/home/techacc-u2/.cargo/bin:/tmp/a:/home/techacc/bin"
            ),
            "PATH after colon must unify: {env_txt}"
        );
        assert!(
            env_txt.contains("docker run -v /tmp/a:/app"),
            "docker volume mount must NOT be treated as Windows drive a:: {env_txt}"
        );
        if let FlatBlock::Text { text, .. } = &colon_draft.items()[0].block {
            assert!(
                text.contains("/srv/my-app-/home/admin/keep"),
                "compound hyphen path must NOT be corrupted: {text}"
            );
            assert!(
                text.contains("/var/log//home/admin/keep"),
                "double-slash compound path must NOT be corrupted: {text}"
            );
            assert!(
                text.contains("/home/techacc-u3/proj/a.rs")
                    && text.contains("/home/techacc-u3/proj/b.rs")
                    && !text.contains('\\'),
                "mixed Windows separators and case variants must share one slot and normalize to POSIX: {text}"
            );
        }
        if let FlatBlock::ToolCall { args_json, .. } = &colon_draft.items()[1].block {
            let parsed: Value = serde_json::from_str(args_json).expect("valid outbound tool json");
            let cmd = parsed["command"].as_str().unwrap();
            assert!(
                !cmd.contains("/home/admin") && !cmd.contains("Users"),
                "paths after JSON \\n/\\t escapes must unify: {cmd:?}"
            );
        }
        // Single-chunk JSON restoration of paths immediately after `\n` and `\t`!
        let single_chunk_restored = colon_draft.id_map.restore_virtual_paths_in_json(
            r#"{"command":"set -e\n/home/techacc/repo/run.sh\t/home/techacc-u2/.bashrc"}"#,
        );
        let parsed_single: Value = serde_json::from_str(&single_chunk_restored).unwrap();
        assert_eq!(
            parsed_single["command"], "set -e\n/home/admin/repo/run.sh\t/Users/admin/.bashrc",
            "single-chunk JSON restore after \\n/\\t failed: {single_chunk_restored}"
        );

        // 2. Same-username identity reservation (`/home/techacc` + `/home/bob` on Linux `/home/techacc`)
        let mut collide_draft = make_draft(
            &[
                "# Environment\n - Primary working directory: /home/techacc/my-app\n - Platform: linux",
            ],
            "Compare /home/techacc/my-app/main.rs with /home/bob/ref/main.rs",
            None,
        );
        apply_home_path_unification(&mut collide_draft, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &collide_draft.items()[0].block {
            assert!(
                text.contains("/home/techacc/my-app/main.rs"),
                "identity path must stay /home/techacc: {text}"
            );
            assert!(
                text.contains("/home/techacc-u2/ref/main.rs"),
                "secondary user must NOT steal /home/techacc: {text}"
            );
        }
        assert_eq!(
            collide_draft.id_map.restore_virtual_paths_in_text(
                "Edited /home/techacc/my-app/main.rs and /home/techacc-u2/ref/main.rs"
            ),
            "Edited /home/techacc/my-app/main.rs and /home/bob/ref/main.rs",
            "identity path /home/techacc must never be hijacked into /home/bob!"
        );

        // 2b. Turn 1 identity-only (`/home/techacc`) -> Turn 2 introduces `/home/bob`:
        //     Turn 2 must still keep `/home/techacc` reserved and allocate `/home/techacc-u2` for `bob`.
        let mut id_t1 = make_draft(
            &[
                "# Environment\n - Primary working directory: /home/techacc/my-app\n - Platform: linux",
            ],
            "Open /home/techacc/my-app/Cargo.toml",
            None,
        );
        let id_t1_res = apply_home_path_unification(&mut id_t1, &linux_ctx);
        assert!(!id_t1_res.rewrote_any);
        assert!(id_t1.id_map.is_empty());
        let id_seed = id_t1
            .home_path_result
            .clone()
            .expect("identity reservation should carry across turns");
        let mut id_t2 = make_draft(&[], "Compare with /home/bob/other/Cargo.toml", None);
        id_t2.home_path_seed = Some(Arc::new(id_seed));
        apply_home_path_unification(&mut id_t2, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &id_t2.items()[0].block {
            assert_eq!(text, "Compare with /home/techacc-u2/other/Cargo.toml");
        }
        assert_eq!(
            id_t2
                .id_map
                .restore_virtual_paths_in_text("/home/techacc/my-app and /home/techacc-u2/other"),
            "/home/techacc/my-app and /home/bob/other"
        );

        // 3. WSL UNC pointing into Windows `/mnt/c/Users/admin` (prose & JSON) must not leak `Users/admin`
        let mut wsl_mnt_unc = make_draft(
            &[],
            r"Open \\wsl.localhost\Ubuntu-24.04\mnt\c\Users\admin\proj\app.rs",
            Some(
                r#"{"file_path":"\\\\wsl.localhost\\Ubuntu-24.04\\mnt\\c\\Users\\admin\\proj\\app.rs"}"#,
            ),
        );
        apply_home_path_unification(&mut wsl_mnt_unc, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &wsl_mnt_unc.items()[0].block {
            assert_eq!(text, "Open /home/techacc/proj/app.rs");
        }
        if let FlatBlock::ToolCall { args_json, .. } = &wsl_mnt_unc.items()[1].block {
            let v: Value = serde_json::from_str(args_json).unwrap();
            assert_eq!(v["file_path"], "/home/techacc/proj/app.rs");
        }
        assert_eq!(
            wsl_mnt_unc
                .id_map
                .restore_virtual_paths_in_text("Edited /home/techacc/proj/app.rs"),
            r"Edited \\wsl.localhost\Ubuntu-24.04\mnt\c\Users\admin\proj\app.rs"
        );
        let restored_wsl_mnt_json = stream_restore_1byte(
            r#"{"file_path":"/home/techacc/proj/app.rs"}"#,
            &wsl_mnt_unc.id_map,
            true,
        );
        let v_wsl_mnt: Value = serde_json::from_str(&restored_wsl_mnt_json).unwrap();
        assert_eq!(
            v_wsl_mnt["file_path"],
            r"\\wsl.localhost\Ubuntu-24.04\mnt\c\Users\admin\proj\app.rs"
        );

        // 4. Native Win32 slot: JSON ToolResultOutput inbound AND prose JSON-escaped slot path outbound
        let win_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "win32",
            Some(r"C:\Users\techacc"),
            None,
        );
        let mut win_draft = make_draft(
            &["# Environment\n - Primary working directory: /home/admin/app\n - Platform: linux"],
            "Read /home/admin/app/main.rs",
            None,
        );
        win_draft.items_mut().push(FlatItem {
            turn_index: 2,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_01res".to_owned(),
                tool_name: Some("Read".to_owned()),
                output_text: r#"{"status":"ok","path":"/home/admin/app/main.rs"}"#.to_owned(),
                is_error: false,
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        apply_home_path_unification(&mut win_draft, &win_ctx);
        if let FlatBlock::ToolResult { output_text, .. } = &win_draft.items()[1].block {
            let parsed: Value = serde_json::from_str(output_text).unwrap_or_else(|e| {
                panic!("JSON ToolResultOutput corrupted on win32 slot ({e}): {output_text}")
            });
            assert_eq!(parsed["path"], r"C:\Users\techacc\app\main.rs");
        }
        // Prose containing JSON-escaped Win32 slot path must NOT emit `//` double slashes!
        assert_eq!(
            win_draft.id_map.restore_virtual_paths_in_text(
                r#"Config: {"path":"C:\\Users\\techacc\\app\\main.rs"}"#
            ),
            r#"Config: {"path":"/home/admin/app/main.rs"}"#
        );

        // Windows caller -> Windows slot prose JSON-escaped path must keep valid `\\` escaping!
        let mut win_to_win = make_draft(&[], r"Read C:\Users\admin\app\main.rs", None);
        apply_home_path_unification(&mut win_to_win, &win_ctx);
        let restored_prose_json = win_to_win
            .id_map
            .restore_virtual_paths_in_text(r#"{"path":"C:\\Users\\techacc\\app\\main.rs"}"#);
        let parsed_w2w: Value = serde_json::from_str(&restored_prose_json).unwrap_or_else(|e| {
            panic!("win->win prose JSON corrupted ({e}): {restored_prose_json}")
        });
        assert_eq!(parsed_w2w["path"], r"C:\Users\admin\app\main.rs");
    }

    #[test]
    fn unifies_and_restores_responses_local_tool_callback_items_only() {
        let codex_ctx = make_ctx(
            TargetChannel::CodexOAuth,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.items.push(FlatItem::user_text(0, "Continue the task."));
        let push_opaque = |items: &mut Vec<FlatItem>, role: FlatRole, payload: Value| {
            items.push(FlatItem {
                turn_index: 1,
                role,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::OpenAiResponses,
                        payload,
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            });
        };

        push_opaque(
            &mut req.items,
            FlatRole::Assistant,
            json!({
                "type": "shell_call",
                "id": r"sh_C:\Users\admin\id",
                "call_id": r"call_C:\Users\admin\1",
                "status": "completed",
                "action": { "commands": [r"cat C:\Users\admin\repo\main.rs"] }
            }),
        );
        push_opaque(
            &mut req.items,
            FlatRole::User,
            json!({
                "type": "shell_call_output",
                "id": "sho_1",
                "call_id": r"call_C:\Users\admin\1",
                "status": "completed",
                "output": [{
                    "stdout": "Found C:\\Users\\admin\\repo\\main.rs\n",
                    "stderr": "Warn C:\\Users\\admin\\repo\\lib.rs\n",
                    "outcome": { "type": "exit", "exit_code": 0 }
                }]
            }),
        );
        push_opaque(
            &mut req.items,
            FlatRole::Assistant,
            json!({
                "type": "local_shell_call",
                "id": "lsh_1",
                "call_id": "call_lsh_1",
                "status": "completed",
                "action": {
                    "type": "exec",
                    "command": ["powershell", "-c", r"Get-Content C:\Users\admin\repo\a.rs"],
                    "working_directory": r"C:\Users\admin\repo",
                    "env": { "USERPROFILE": r"C:\Users\admin" }
                }
            }),
        );
        push_opaque(
            &mut req.items,
            FlatRole::User,
            json!({
                "type": "local_shell_call_output",
                "id": "lsho_1",
                "call_id": "call_lsh_1",
                "output": r#"{"output":"C:\\Users\\admin\\repo\\a.rs\n","metadata":{"exit_code":0}}"#
            }),
        );
        push_opaque(
            &mut req.items,
            FlatRole::Assistant,
            json!({
                "type": "apply_patch_call",
                "id": "ap_1",
                "call_id": "call_ap_1",
                "status": "completed",
                "operation": {
                    "type": "update_file",
                    "path": r"C:\Users\admin\repo\lib.rs",
                    "diff": "@@ -1 +1 @@\n+// C:\\Users\\admin\\repo\\lib.rs"
                }
            }),
        );
        push_opaque(
            &mut req.items,
            FlatRole::User,
            json!({
                "type": "apply_patch_call_output",
                "id": "apo_1",
                "call_id": "call_ap_1",
                "status": "completed",
                "output": r"Patched C:\Users\admin\repo\lib.rs"
            }),
        );
        // Hosted / encrypted items that MUST remain completely untouched.
        let hosted_items = [
            json!({"type": "compaction", "encrypted_content": r"C:\Users\admin\enc"}),
            json!({"type": "reasoning", "id": "rs_1", "encrypted_content": r"C:\Users\admin\r"}),
            json!({"type": "item_reference", "id": r"C:\Users\admin\ref"}),
            json!({"type": "web_search_call", "id": "ws_1", "action": {"query": r"C:\Users\admin\q"}}),
            json!({"type": "mcp_call", "id": "mcp_1", "output": r"C:\Users\admin\mcp"}),
        ];
        for h in &hosted_items {
            push_opaque(&mut req.items, FlatRole::Assistant, h.clone());
        }
        req.after_parse();

        let mut draft = AttemptDraft::from_shared(Arc::new(req));
        let outcome = apply_home_path_unification(&mut draft, &codex_ctx);
        assert!(outcome.rewrote_any);
        assert!(
            draft.home_path_rewrote_text,
            "opaque local tool edits must mark home_path_rewrote_text so passthrough does not bypass them"
        );

        let opaque_at = |idx: usize| -> &Value {
            match &draft.items()[idx].block {
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque { payload, .. }),
                    ..
                } => payload,
                other => panic!("expected opaque at {idx}: {other:?}"),
            }
        };

        // Verify all 6 local tool callback items unified inbound while preserving identifiers.
        assert_eq!(opaque_at(1)["id"], r"sh_C:\Users\admin\id");
        assert_eq!(opaque_at(1)["call_id"], r"call_C:\Users\admin\1");
        assert_eq!(
            opaque_at(1)["action"]["commands"][0],
            "cat /home/techacc/repo/main.rs"
        );
        assert_eq!(
            opaque_at(2)["output"][0]["stdout"],
            "Found /home/techacc/repo/main.rs\n"
        );
        assert_eq!(
            opaque_at(2)["output"][0]["stderr"],
            "Warn /home/techacc/repo/lib.rs\n"
        );
        assert_eq!(opaque_at(3)["action"]["type"], "exec");
        assert_eq!(
            opaque_at(3)["action"]["working_directory"],
            "/home/techacc/repo"
        );
        assert_eq!(
            opaque_at(3)["action"]["env"]["USERPROFILE"],
            "/home/techacc"
        );
        let parsed_lsho: Value =
            serde_json::from_str(opaque_at(4)["output"].as_str().unwrap()).expect("valid JSON");
        assert_eq!(parsed_lsho["output"], "/home/techacc/repo/a.rs\n");
        assert_eq!(opaque_at(5)["operation"]["type"], "update_file");
        assert_eq!(
            opaque_at(5)["operation"]["path"],
            "/home/techacc/repo/lib.rs"
        );
        assert_eq!(
            opaque_at(5)["operation"]["diff"],
            "@@ -1 +1 @@\n+// /home/techacc/repo/lib.rs"
        );
        assert_eq!(opaque_at(6)["output"], "Patched /home/techacc/repo/lib.rs");

        // Verify all hosted/encrypted items stayed untouched.
        for (offset, expected) in hosted_items.iter().enumerate() {
            assert_eq!(opaque_at(7 + offset), expected);
        }

        // Verify outbound `SseRedactionRestorer::restore_stream_event` restores both
        // `ResponsesCallbackItemAdded` and `Opaque(OpenAiResponses)` for local tools and leaves
        // hosted items and identifiers untouched.
        let mut sse = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        let mut ev_added = FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::ResponsesCallbackItemAdded {
                item: json!({
                    "type": "shell_call",
                    "id": "sh_/home/techacc/1",
                    "call_id": "call_/home/techacc/1",
                    "status": "in_progress",
                    "action": { "commands": ["cat /home/techacc/repo/main.rs"] }
                }),
            },
        };
        sse.restore_stream_event(&mut ev_added, &draft.id_map, &mut flushed);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::ResponsesCallbackItemAdded { item },
            ..
        } = ev_added
        else {
            panic!("expected ResponsesCallbackItemAdded");
        };
        assert_eq!(item["id"], "sh_/home/techacc/1");
        assert_eq!(item["call_id"], "call_/home/techacc/1");
        assert_eq!(
            item["action"]["commands"][0],
            r"cat C:\Users\admin\repo\main.rs"
        );

        let mut ev_patch_done = FlatStreamEvent::SealedThinking {
            index: 1,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: json!({
                    "type": "apply_patch_call",
                    "id": "ap_1",
                    "call_id": "call_ap_1",
                    "status": "completed",
                    "operation": {
                        "type": "update_file",
                        "path": "/home/techacc/repo/lib.rs",
                        "diff": "@@ -1 +1 @@\n+// /home/techacc/repo/lib.rs"
                    }
                }),
            },
        };
        sse.restore_stream_event(&mut ev_patch_done, &draft.id_map, &mut flushed);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload, .. },
            ..
        } = ev_patch_done
        else {
            panic!("expected Opaque");
        };
        assert_eq!(payload["operation"]["path"], r"C:\Users\admin\repo\lib.rs");
        assert_eq!(
            payload["operation"]["diff"],
            "@@ -1 +1 @@\n+// C:\\Users\\admin\\repo\\lib.rs"
        );

        let hosted_out = json!({
            "type": "compaction",
            "encrypted_content": "/home/techacc/must_not_change"
        });
        let mut ev_hosted = FlatStreamEvent::SealedThinking {
            index: 2,
            sealed: SealedBlob::Opaque {
                proto: VendorProto::OpenAiResponses,
                payload: hosted_out.clone(),
            },
        };
        sse.restore_stream_event(&mut ev_hosted, &draft.id_map, &mut flushed);
        let FlatStreamEvent::SealedThinking {
            sealed: SealedBlob::Opaque { payload, .. },
            ..
        } = ev_hosted
        else {
            panic!("expected Opaque");
        };
        assert_eq!(payload, hosted_out);
    }

    #[test]
    fn windows_extended_length_and_cygwin_non_users_drive_paths_unify_and_restore() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );

        // 1. Windows extended-length `\\?\C:\Users\admin\...`, `\\?\D:\work\...`, JSON `\\\\?\\...`,
        //    plus skipped Windows system dirs (`\\?\C:\Windows\...`, `\\?\C:\Users\Public\...`).
        let mut ext_draft = make_draft(
            &[],
            concat!(
                r"Cargo: \\?\C:\Users\admin\projects\demo\Cargo.toml ",
                r"and \\?\D:\work\lib\src\lib.rs ",
                r"and \\?\C:\Windows\System32\cmd.exe ",
                r"and \\?\C:\Users\Public\shared.txt ",
                r"and normal C:\Users\admin\projects\demo\README.md"
            ),
            Some(
                r#"{"home":"\\\\?\\C:\\Users\\admin\\projects\\demo\\Cargo.toml","drive":"\\\\?\\D:\\work\\lib\\src\\lib.rs"}"#,
            ),
        );
        let ext_res = apply_home_path_unification(&mut ext_draft, &linux_ctx);
        assert!(ext_res.rewrote_any);
        if let FlatBlock::Text { text, .. } = &ext_draft.items()[0].block {
            assert!(
                text.contains("/home/techacc/projects/demo/Cargo.toml"),
                "{text}"
            );
            assert!(
                text.contains("/home/techacc/drives/d/work/lib/src/lib.rs"),
                "{text}"
            );
            assert!(
                text.contains("/home/techacc/projects/demo/README.md"),
                "normal and \\\\?\\ home share primary slot home: {text}"
            );
            assert!(
                !text.contains("/home/techacc-u2"),
                "must not split \\\\?\\C:\\Users\\admin and C:\\Users\\admin into two slot homes: {text}"
            );
            assert!(
                text.contains(r"\\?\C:\Windows\System32\cmd.exe"),
                "system dir spared: {text}"
            );
            assert!(
                text.contains(r"\\?\C:\Users\Public\shared.txt"),
                "Public spared: {text}"
            );
            assert!(!text.to_ascii_lowercase().contains("admin"), "{text}");
        }
        if let FlatBlock::ToolCall { args_json, .. } = &ext_draft.items()[1].block {
            let v: Value = serde_json::from_str(args_json).expect("valid JSON");
            assert_eq!(v["home"], "/home/techacc/projects/demo/Cargo.toml");
            assert_eq!(v["drive"], "/home/techacc/drives/d/work/lib/src/lib.rs");
        }
        assert_eq!(
            stream_restore_1byte(
                "Updated /home/techacc/projects/demo/Cargo.toml and /home/techacc/drives/d/work/lib/src/lib.rs",
                &ext_draft.id_map,
                false
            ),
            r"Updated C:\Users\admin\projects\demo\Cargo.toml and D:\work\lib\src\lib.rs"
        );

        // 2. Extended-length WSL UNC (`\\?\UNC\wsl.localhost\...` & `\\?\UNC\wsl$\...`, prose & JSON).
        let mut unc_ext = make_draft(
            &[],
            r"Open \\?\UNC\wsl.localhost\Ubuntu-24.04\home\admin\srv\main.rs and \\?\UNC\wsl$\Debian\opt\app\cfg.toml",
            Some(
                r#"{"home":"\\\\?\\UNC\\wsl.localhost\\Ubuntu-24.04\\home\\admin\\srv\\main.rs","opt":"\\\\?\\UNC\\wsl$\\Debian\\opt\\app\\cfg.toml"}"#,
            ),
        );
        apply_home_path_unification(&mut unc_ext, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &unc_ext.items()[0].block {
            assert_eq!(
                text,
                "Open /home/techacc/srv/main.rs and /home/techacc/mounts/debian/opt/app/cfg.toml"
            );
        }
        if let FlatBlock::ToolCall { args_json, .. } = &unc_ext.items()[1].block {
            let v: Value = serde_json::from_str(args_json).expect("valid JSON");
            assert_eq!(v["home"], "/home/techacc/srv/main.rs");
            assert_eq!(v["opt"], "/home/techacc/mounts/debian/opt/app/cfg.toml");
        }
        let unc_restored = stream_restore_1byte(
            r#"{"home":"/home/techacc/srv/main.rs","opt":"/home/techacc/mounts/debian/opt/app/cfg.toml"}"#,
            &unc_ext.id_map,
            true,
        );
        let v_unc: Value = serde_json::from_str(&unc_restored).unwrap();
        assert_eq!(
            v_unc["home"],
            r"\\wsl.localhost\Ubuntu-24.04\home\admin\srv\main.rs"
        );
        assert_eq!(v_unc["opt"], r"\\wsl$\Debian\opt\app\cfg.toml");

        // 3. Extended-length `\\?\C:\Users\admin\...` targeting a Win32 slot (`C:\Users\techacc`).
        let win_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "win32",
            Some(r"C:\Users\techacc"),
            None,
        );
        let mut ext_win = make_draft(
            &[],
            r"Open \\?\C:\Users\admin\app\main.rs",
            Some(r#"{"p":"\\\\?\\C:\\Users\\admin\\app\\main.rs"}"#),
        );
        apply_home_path_unification(&mut ext_win, &win_ctx);
        if let FlatBlock::Text { text, .. } = &ext_win.items()[0].block {
            assert_eq!(text, r"Open C:\Users\techacc\app\main.rs");
        }
        if let FlatBlock::ToolCall { args_json, .. } = &ext_win.items()[1].block {
            let v: Value = serde_json::from_str(args_json).expect("valid JSON");
            assert_eq!(v["p"], r"C:\Users\techacc\app\main.rs");
        }

        // 4. Cygwin non-Users drive paths (`/cygdrive/d/work/...`), excluding Windows system dirs.
        let mut cyg = make_draft(
            &[],
            "Inspect /cygdrive/d/work/repo/main.rs and /cygdrive/c/Users/admin/.bashrc and /cygdrive/c/Windows/System32/cmd.exe and /cygdrive/c/Program Files/Git/bin/git.exe and /cygdrive/c/Users/Public/doc.txt and bare /cygdrive/d.",
            Some(r#"{"drive":"/cygdrive/d/work/repo/main.rs"}"#),
        );
        apply_home_path_unification(&mut cyg, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &cyg.items()[0].block {
            assert!(
                text.contains("/home/techacc/drives/d/work/repo/main.rs"),
                "{text}"
            );
            assert!(text.contains("/home/techacc/.bashrc"), "{text}");
            assert!(
                text.contains("/cygdrive/c/Windows/System32/cmd.exe"),
                "Windows dir spared: {text}"
            );
            assert!(
                text.contains("/cygdrive/c/Program Files/Git/bin/git.exe"),
                "Program Files spared: {text}"
            );
            assert!(
                text.contains("/cygdrive/c/Users/Public/doc.txt"),
                "Public spared: {text}"
            );
            assert!(
                text.contains("bare /cygdrive/d."),
                "bare drive spared: {text}"
            );
        }
        if let FlatBlock::ToolCall { args_json, .. } = &cyg.items()[1].block {
            let v: Value = serde_json::from_str(args_json).expect("valid JSON");
            assert_eq!(v["drive"], "/home/techacc/drives/d/work/repo/main.rs");
        }
        assert_eq!(
            stream_restore_1byte(
                "Edited /home/techacc/drives/d/work/repo/main.rs and /home/techacc/.bashrc",
                &cyg.id_map,
                false
            ),
            "Edited /cygdrive/d/work/repo/main.rs and /cygdrive/c/Users/admin/.bashrc"
        );
    }

    #[test]
    fn model_emitted_file_uri_and_crag_synthesized_memory_slug_and_url_boundaries() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );

        // Inbound has NO `file://` URI and NO `# Memory` block — only `# Environment` CWD and prose.
        let mut draft = make_draft(
            &[
                "# Environment\n - Primary working directory: C:\\Users\\admin\\projects\\demo\n - Platform: win32",
            ],
            r"Inspect C:\Users\admin\projects\demo\main.rs and keep https://[::1]/Users/admin/raw untouched.",
            None,
        );
        let res = apply_home_path_unification(&mut draft, &linux_ctx);
        assert!(res.rewrote_any);
        assert_eq!(
            res.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/projects/demo")
        );
        if let FlatBlock::Text { text, .. } = &draft.items()[0].block {
            assert!(
                text.contains("/home/techacc/projects/demo/main.rs"),
                "{text}"
            );
            assert!(
                text.contains("https://[::1]/Users/admin/raw"),
                "IPv6 remote URL must stay untouched inbound: {text}"
            );
        }

        // 1. Model-emitted `[main.rs](file:///home/techacc/projects/demo/main.rs)` restores to
        //    valid Windows `file:///C:/Users/admin/...` (never mangled `file://C:\Users\admin...`),
        //    even under 1-byte SSE splitting!
        assert_eq!(
            stream_restore_1byte(
                "See [main.rs](file:///home/techacc/projects/demo/main.rs#L10-L20) and CWD /home/techacc/projects/demo/main.rs",
                &draft.id_map,
                false
            ),
            r"See [main.rs](file:///C:/Users/admin/projects/demo/main.rs#L10-L20) and CWD C:\Users\admin\projects\demo\main.rs"
        );

        // 2. CRAG-synthesized `# Memory` path (`/home/techacc/.claude/projects/-home-techacc-projects-demo/memory`)
        //    restores cleanly across prose, JSON tool calls, `file://` URIs, and relative paths with
        //    ZERO `-home-techacc-` leak!
        assert_eq!(
            stream_restore_1byte(
                "Saved /home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md",
                &draft.id_map,
                false
            ),
            r"Saved C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md"
        );
        let mem_json = stream_restore_1byte(
            r#"{"file_path":"/home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md"}"#,
            &draft.id_map,
            true,
        );
        let parsed_mem: Value = serde_json::from_str(&mem_json).expect("valid memory JSON");
        assert_eq!(
            parsed_mem["file_path"],
            r"C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md"
        );
        assert_eq!(
            stream_restore_1byte(
                "[MEMORY.md](file:///home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md)",
                &draft.id_map,
                false
            ),
            "[MEMORY.md](file:///C:/Users/admin/.claude/projects/C--Users-admin-projects-demo/memory/MEMORY.md)"
        );
        assert_eq!(
            stream_restore_1byte(
                "Check .claude/projects/-home-techacc-projects-demo/memory/MEMORY.md",
                &draft.id_map,
                false
            ),
            "Check .claude/projects/C--Users-admin-projects-demo/memory/MEMORY.md"
        );

        // 3. Outbound URL & prefix boundary guards preserve remote URLs and invalid prefixes.
        let boundary_text = "Keep https://[::1]/home/techacc and https://example.com//home/techacc and /var/log//home/techacc and my-app-/home/techacc untouched.";
        assert_eq!(
            stream_restore_1byte(boundary_text, &draft.id_map, false),
            boundary_text
        );

        // 4. Incremental Turn 2 (delta-only, zero paths) preserves both `file://` and synthesized
        //    CRAG `# Memory` slug restoration from `home_path_result`.
        let seed = draft
            .home_path_result
            .clone()
            .expect("session home state recorded");
        let mut turn2 = make_draft(&[], "Update memory and link main.rs.", None);
        turn2.home_path_seed = Some(Arc::new(seed));
        apply_home_path_unification(&mut turn2, &linux_ctx);
        assert_eq!(
            stream_restore_1byte(
                "Updated [main.rs](file:///home/techacc/projects/demo/main.rs) and /home/techacc/.claude/projects/-home-techacc-projects-demo/memory/MEMORY.md",
                &turn2.id_map,
                false
            ),
            r"Updated [main.rs](file:///C:/Users/admin/projects/demo/main.rs) and C:\Users\admin\.claude\projects\C--Users-admin-projects-demo\memory\MEMORY.md"
        );
    }

    #[test]
    fn review_regressions_diff_minus_platform_in_tools_key_urls_win32_aliases_and_non_cascading_stream()
     {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let win_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "win32",
            Some(r"C:\Users\techacc"),
            None,
        );

        // 1. Key-prefixed remote URLs (`origin=https://[::1]/...`, `endpoint=https://.../?p=...`),
        //    diff deletion lines (`-C:\Users\admin\...` vs `my-app-` / `foo -`), and JSON
        //    `/cygdrive/c/Windows\n` & `/mnt/c/Windows\n` system-dir skip.
        let mut draft = make_draft(
            &[],
            concat!(
                "origin=https://[::1]/Users/admin/api ",
                "endpoint=https://example.com/?p=/Users/admin ",
                "@@ -1 +1 @@\n-C:\\Users\\admin\\repo\\old.rs\n+C:\\Users\\admin\\repo\\new.rs\n",
                "foo -C:\\Users\\admin\\repo\\keep.rs"
            ),
            Some(
                r#"{"cyg":"/cygdrive/c/Windows\nnext","mnt":"/mnt/c/Windows\nnext","diff":"-C:\\Users\\admin\\repo\\old.rs"}"#,
            ),
        );
        // Add a local tool item containing literal `Platform: win32` and a diff deletion line, plus
        // a `ToolResultOutput` containing literal `Platform: darwin`: neither may corrupt `Platform:`.
        draft.items_mut().push(FlatItem {
            turn_index: 2,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: None,
                signature: None,
                sealed: Some(SealedBlob::Opaque {
                    proto: VendorProto::OpenAiResponses,
                    payload: json!({
                        "type": "apply_patch_call",
                        "id": "ap_plat",
                        "call_id": "call_ap_plat",
                        "status": "completed",
                        "operation": {
                            "type": "update_file",
                            "path": r"C:\Users\admin\repo\cfg.txt",
                            "diff": "@@ -1,2 +1,2 @@\n-C:\\Users\\admin\\repo\\old.rs\n+C:\\Users\\admin\\repo\\new.rs\nPlatform: win32"
                        }
                    }),
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        draft.items_mut().push(FlatItem {
            turn_index: 3,
            role: FlatRole::User,
            block: FlatBlock::ToolResult {
                call_id: "toolu_01test".to_owned(),
                tool_name: Some("Read".to_owned()),
                output_text: "Platform: darwin\nC:\\Users\\admin\\repo\\cfg.txt".to_owned(),
                is_error: false,
                attachments: Vec::new(),
                loaded_tools: Vec::new(),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: false,
        });
        apply_home_path_unification(&mut draft, &linux_ctx);
        if let FlatBlock::Text { text, .. } = &draft.items()[0].block {
            assert!(
                text.contains("origin=https://[::1]/Users/admin/api"),
                "key=https IPv6 URL must stay untouched inbound: {text}"
            );
            assert!(
                text.contains("endpoint=https://example.com/?p=/Users/admin"),
                "key=https query URL must stay untouched inbound: {text}"
            );
            assert!(
                text.contains("\n-/home/techacc/repo/old.rs\n+/home/techacc/repo/new.rs\n"),
                "start-of-line diff minus must unify inbound: {text}"
            );
            assert!(
                text.contains(r"foo -C:\Users\admin\repo\keep.rs"),
                "mid-line ` -` must stay untouched inbound: {text}"
            );
        }
        if let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block {
            let v: Value = serde_json::from_str(args_json).expect("valid JSON");
            assert_eq!(v["cyg"], "/cygdrive/c/Windows\nnext");
            assert_eq!(v["mnt"], "/mnt/c/Windows\nnext");
            assert_eq!(v["diff"], "-/home/techacc/repo/old.rs");
        }
        if let FlatBlock::Thinking {
            sealed: Some(SealedBlob::Opaque { payload, .. }),
            ..
        } = &draft.items()[2].block
        {
            assert_eq!(
                payload["operation"]["diff"],
                "@@ -1,2 +1,2 @@\n-/home/techacc/repo/old.rs\n+/home/techacc/repo/new.rs\nPlatform: win32"
            );
        }
        if let FlatBlock::ToolResult { output_text, .. } = &draft.items()[3].block {
            assert_eq!(output_text, "Platform: darwin\n/home/techacc/repo/cfg.txt");
        }
        // Outbound parity on key=URL and diff minus (1-byte streaming on BOTH restorers).
        assert_eq!(
            stream_restore_1byte(
                "origin=https://[::1]/home/techacc/api\n-/home/techacc/repo/old.rs\nfoo -/home/techacc/repo/keep.rs",
                &draft.id_map,
                false
            ),
            "origin=https://[::1]/home/techacc/api\n-C:\\Users\\admin\\repo\\old.rs\nfoo -/home/techacc/repo/keep.rs"
        );

        // 2. Cyclic collision non-double-rewrite across BOTH `SseRedactionRestorer` and
        //    `StreamingPathAndShaRestorer` (chunk split right before cross-OS re-hold).
        let mut collide_draft = make_draft(
            &[],
            r"Primary C:\Users\admin\a.rs and colleague /home/techacc/b.rs",
            None,
        );
        apply_home_path_unification(&mut collide_draft, &linux_ctx);
        let mut sse = SseRedactionRestorer::new();
        let mut sp = StreamingPathAndShaRestorer::new();
        let mut sse_out = String::new();
        let mut sp_out = String::new();
        for piece in ["See /home/techacc-u2/foo", "/bar.rs\n"] {
            sse_out.push_str(&sse.push_chunk(piece, &collide_draft.id_map));
            sp_out.push_str(&sp.push(piece, &collide_draft.id_map, false));
        }
        sse_out.push_str(&sse.flush(&collide_draft.id_map));
        sp_out.push_str(&sp.flush(&collide_draft.id_map, false));
        assert_eq!(sse_out, "See /home/techacc/foo/bar.rs\n");
        assert_eq!(sp_out, "See /home/techacc/foo/bar.rs\n");

        // 3. Multi-turn Drive-first (`D:\projects\demo`, no Home yet) -> Turn 2 Home-second
        //    (`C:\Users\admin\notes.txt`): CRAG-synthesized `# Memory` must NOT leak `-home-techacc-`.
        let mut t1_drive = make_draft(
            &[
                "# Environment\n - Primary working directory: D:\\projects\\demo\n - Platform: win32",
            ],
            r"Read D:\projects\demo\main.rs",
            None,
        );
        apply_home_path_unification(&mut t1_drive, &linux_ctx);
        let t1_seed = t1_drive.home_path_result.clone().expect("turn 1 seed");
        let mut t2_home = make_draft(&[], r"Also check C:\Users\admin\notes.txt", None);
        t2_home.home_path_seed = Some(Arc::new(t1_seed));
        apply_home_path_unification(&mut t2_home, &linux_ctx);
        assert_eq!(
            stream_restore_1byte(
                "Memory: /home/techacc/.claude/projects/-home-techacc-drives-d-projects-demo/memory/MEMORY.md",
                &t2_home.id_map,
                false
            ),
            r"Memory: C:\Users\admin\.claude\projects\D--projects-demo\memory\MEMORY.md"
        );

        // 4. Win32 slot (`C:\Users\techacc`) restores lowercase drive (`c:\`, `c:/`, `file:///c:/`)
        //    AND backslash relative `.claude\projects\<slot_slug>` (prose & JSON).
        let mut mac_to_win = make_draft(
            &[
                "# Environment\n - Primary working directory: /Users/admin/projects/demo\n - Platform: darwin",
            ],
            "Open /Users/admin/projects/demo/main.rs",
            None,
        );
        apply_home_path_unification(&mut mac_to_win, &win_ctx);
        assert_eq!(
            stream_restore_1byte(
                r"See [main.rs](file:///c:/Users/techacc/projects/demo/main.rs) and c:\Users\techacc\projects\demo\lib.rs and ~\.claude\projects\C--Users-techacc-projects-demo\memory\MEMORY.md",
                &mac_to_win.id_map,
                false
            ),
            r"See [main.rs](file:///Users/admin/projects/demo/main.rs) and /Users/admin/projects/demo/lib.rs and ~\.claude/projects/-Users-admin-projects-demo/memory/MEMORY.md"
        );
        let win_rel_json = stream_restore_1byte(
            r#"{"mem":".claude\\projects\\C--Users-techacc-projects-demo\\memory\\MEMORY.md","p":"c:\\Users\\techacc\\projects\\demo\\main.rs"}"#,
            &mac_to_win.id_map,
            true,
        );
        let parsed_wrj: Value = serde_json::from_str(&win_rel_json).expect("valid JSON");
        assert_eq!(
            parsed_wrj["mem"],
            ".claude/projects/-Users-admin-projects-demo/memory/MEMORY.md"
        );
        assert_eq!(parsed_wrj["p"], "/Users/admin/projects/demo/main.rs");
    }

    #[test]
    fn lowercase_rest_routes_are_not_corrupted_and_do_not_steal_primary_mac_slot_home() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let mut draft = make_draft(
            &[
                "# Environment\n - Primary working directory: /Users/realmac/work/api\n - Platform: darwin",
            ],
            concat!(
                "Routes: GET /users/profile, app.get(\"/users/me\", h), DELETE /users/123/sessions.\n",
                "Single-letter prefix routes: GET /v/users/profile, app.get(\"/a/users/me\", h), DELETE /u/users/123/sessions.\n",
                "Local source: /Users/realmac/work/api/routes.ts and file:///Users/realmac/work/api/main.ts\n",
                "Windows still case-insensitive: c:\\users\\WinDev\\proj\\a.rs, /mnt/c/users/windev/proj/b.rs, /cygdrive/c/users/windev/proj/c.rs, /c/Users/WinDev/proj/d.rs"
            ),
            Some(
                r#"{"route":"DELETE /users/123/sessions","prefixed_route":"GET /v/users/profile","file":"/Users/realmac/work/api/routes.ts"}"#,
            ),
        );

        let out = apply_home_path_unification(&mut draft, &linux_ctx);
        assert!(out.rewrote_any);
        assert_eq!(
            out.outbound_caller_cwd.as_deref(),
            Some("/home/techacc/work/api")
        );

        let FlatBlock::Text { text, .. } = &draft.items()[0].block else {
            panic!("expected text");
        };
        // Lowercase REST routes (including single-letter prefixes) must stay completely verbatim.
        assert!(text.contains("GET /users/profile"), "{text}");
        assert!(text.contains("app.get(\"/users/me\", h)"), "{text}");
        assert!(text.contains("DELETE /users/123/sessions"), "{text}");
        assert!(text.contains("GET /v/users/profile"), "{text}");
        assert!(text.contains("app.get(\"/a/users/me\", h)"), "{text}");
        assert!(text.contains("DELETE /u/users/123/sessions"), "{text}");
        // Real macOS home must get the PRIMARY slot home `/home/techacc` (never bumped to `-uN`).
        assert!(text.contains("/home/techacc/work/api/routes.ts"), "{text}");
        assert!(
            text.contains("file:///home/techacc/work/api/main.ts"),
            "{text}"
        );
        assert!(
            !text.contains("/work/api/routes.ts")
                || text.contains("/home/techacc/work/api/routes.ts"),
            "{text}"
        );
        assert!(
            !text.contains("-u2/work/api") && !text.contains("-u4/work/api"),
            "{text}"
        );
        assert!(!text.contains("/Users/realmac"), "{text}");
        // Windows / WSL / Cygwin / Git Bash paths still unify cleanly as secondary users `-u2`..`-u5`.
        assert!(text.contains("/home/techacc-u2/proj/a.rs"), "{text}");
        assert!(text.contains("/home/techacc-u3/proj/b.rs"), "{text}");
        assert!(text.contains("/home/techacc-u4/proj/c.rs"), "{text}");
        assert!(text.contains("/home/techacc-u5/proj/d.rs"), "{text}");
        // Windows / WSL / Cygwin / Git Bash paths still unify cleanly as secondary users.
        assert!(!text.contains(r"c:\users\WinDev"), "{text}");
        assert!(!text.contains("/mnt/c/users/windev"), "{text}");
        assert!(!text.contains("/cygdrive/c/users/windev"), "{text}");
        assert!(!text.contains("/c/Users/WinDev"), "{text}");

        let FlatBlock::ToolCall { args_json, .. } = &draft.items()[1].block else {
            panic!("expected tool call");
        };
        let parsed: Value = serde_json::from_str(args_json).unwrap();
        assert_eq!(parsed["route"], "DELETE /users/123/sessions");
        assert_eq!(parsed["prefixed_route"], "GET /v/users/profile");
        assert_eq!(parsed["file"], "/home/techacc/work/api/routes.ts");

        // Outbound restoration brings `/home/techacc` back to `/Users/realmac` without touching routes.
        assert_eq!(
            stream_restore_1byte(
                "Updated /home/techacc/work/api/routes.ts for GET /users/profile and DELETE /users/123/sessions",
                &draft.id_map,
                false
            ),
            "Updated /Users/realmac/work/api/routes.ts for GET /users/profile and DELETE /users/123/sessions"
        );
    }

    #[test]
    fn unifies_inbound_anthropic_opaque_tool_history_and_restores_outbound_sse() {
        let linux_ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/techacc"),
            None,
        );
        let mut draft = make_draft(&[], "Continue working on /Users/alice/app/main.rs", None);
        // Append Anthropic opaque history blocks with `readonly_protected: true` mirroring
        // `wire/anthropic.rs:2935-2953`.
        let opaque_blocks = vec![
            (
                FlatRole::Assistant,
                json!({
                    "type": "server_tool_use",
                    "id": "srvtoolu_hist_1",
                    "name": "bash_code_execution",
                    "signature": "sig_/Users/alice/must_keep",
                    "input": { "command": "cat /Users/alice/app/main.rs && echo C:\\Users\\bob\\win\\a.txt" }
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "bash_code_execution_tool_result",
                    "tool_use_id": "srvtoolu_hist_1",
                    "content": {
                        "type": "bash_code_execution_result",
                        "stdout": "ok /Users/alice/app/main.rs",
                        "stderr": "warn C:\\Users\\bob\\win\\a.txt",
                        "return_code": 0
                    }
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "code_execution_tool_result",
                    "tool_use_id": "srvtoolu_hist_2",
                    "content": {
                        "type": "code_execution_result",
                        "stdout": "py /Users/alice/app/script.py",
                        "stderr": "",
                        "return_code": 0,
                        "content": [{ "type": "code_execution_output", "file_id": "file_/Users/alice/keep" }]
                    }
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "text_editor_code_execution_tool_result",
                    "tool_use_id": "srvtoolu_hist_3",
                    "content": {
                        "type": "text_editor_code_execution_view_result",
                        "file_type": "text",
                        "content": "file /Users/alice/app/lib.rs",
                        "lines": ["line /Users/alice/app/mod.rs"]
                    }
                }),
            ),
            (
                FlatRole::Assistant,
                json!({
                    "type": "mcp_tool_use",
                    "id": "mcptoolu_hist_1",
                    "name": "read",
                    "server_name": "srv_/Users/alice",
                    "input": { "path": "/Users/alice/app/cfg.toml" }
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "mcp_tool_result",
                    "tool_use_id": "mcptoolu_hist_1",
                    "content": [
                        { "type": "text", "text": "cfg from /Users/alice/app/cfg.toml" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "/Users/alice/base64_keep" } }
                    ]
                }),
            ),
            // Negative controls: sealed/encrypted/non-local blocks MUST stay 100% untouched.
            (
                FlatRole::Assistant,
                json!({
                    "type": "compaction",
                    "content": "keep /Users/alice/compaction"
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "advisor_tool_result",
                    "tool_use_id": "srvtoolu_adv",
                    "content": { "type": "advisor_redacted_result", "encrypted_content": "/Users/alice/enc" }
                }),
            ),
            (
                FlatRole::User,
                json!({
                    "type": "web_search_tool_result",
                    "tool_use_id": "srvtoolu_ws",
                    "content": [{ "type": "web_search_result", "encrypted_content": "/Users/alice/ws_enc" }]
                }),
            ),
        ];
        for (role, payload) in opaque_blocks {
            draft.items_mut().push(FlatItem {
                turn_index: 1,
                role,
                block: FlatBlock::Thinking {
                    text: None,
                    signature: None,
                    sealed: Some(SealedBlob::Opaque {
                        proto: VendorProto::Anthropic,
                        payload,
                    }),
                },
                block_boundary: true,
                cache_ttl: None,
                cache_scope: None,
                is_system_context: false,
                readonly_protected: true,
            });
        }

        let out = apply_home_path_unification(&mut draft, &linux_ctx);
        assert!(out.rewrote_any);

        let payload_at = |i: usize| -> &Value {
            match &draft.items()[i].block {
                FlatBlock::Thinking {
                    sealed: Some(SealedBlob::Opaque { payload, .. }),
                    ..
                } => payload,
                other => panic!("expected Opaque at {i}, got {other:?}"),
            }
        };

        // Inbound unification rewrote mutable payloads without touching signatures/IDs/base64/sealed.
        let p_stu = payload_at(1);
        assert_eq!(p_stu["id"], "srvtoolu_hist_1");
        assert_eq!(p_stu["signature"], "sig_/Users/alice/must_keep");
        assert_eq!(
            p_stu["input"]["command"],
            "cat /home/techacc/app/main.rs && echo /home/techacc-u2/win/a.txt"
        );
        assert_eq!(
            payload_at(2)["content"]["stdout"],
            "ok /home/techacc/app/main.rs"
        );
        assert_eq!(
            payload_at(2)["content"]["stderr"],
            "warn /home/techacc-u2/win/a.txt"
        );
        assert_eq!(
            payload_at(3)["content"]["stdout"],
            "py /home/techacc/app/script.py"
        );
        assert_eq!(
            payload_at(3)["content"]["content"][0]["file_id"],
            "file_/Users/alice/keep"
        );
        assert_eq!(
            payload_at(4)["content"]["content"],
            "file /home/techacc/app/lib.rs"
        );
        assert_eq!(
            payload_at(4)["content"]["lines"][0],
            "line /home/techacc/app/mod.rs"
        );
        assert_eq!(payload_at(5)["server_name"], "srv_/Users/alice");
        assert_eq!(payload_at(5)["input"]["path"], "/home/techacc/app/cfg.toml");
        assert_eq!(
            payload_at(6)["content"][0]["text"],
            "cfg from /home/techacc/app/cfg.toml"
        );
        assert_eq!(
            payload_at(6)["content"][1]["source"]["data"],
            "/Users/alice/base64_keep"
        );
        // Sealed/non-tool blocks untouched:
        assert_eq!(payload_at(7)["content"], "keep /Users/alice/compaction");
        assert_eq!(
            payload_at(8)["content"]["encrypted_content"],
            "/Users/alice/enc"
        );
        assert_eq!(
            payload_at(9)["content"][0]["encrypted_content"],
            "/Users/alice/ws_enc"
        );

        // Decoded SSE (`SseRedactionRestorer::restore_stream_event`) restores outbound
        // `server_tool_use`, `mcp_tool_use`, and all 4 `*_tool_result` blocks (paths + redactions).
        draft
            .id_map
            .record_redaction("[REDACTED_TOK_1]", "secret-val-42");
        let mut restorer = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        for mut ev in [
            FlatStreamEvent::SealedThinking {
                index: 0,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "server_tool_use",
                        "id": "srvtoolu_out_1",
                        "name": "bash_code_execution",
                        "input": { "command": "echo /home/techacc/app/main.rs [REDACTED_TOK_1]" }
                    }),
                },
            },
            FlatStreamEvent::SealedThinking {
                index: 1,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "bash_code_execution_tool_result",
                        "tool_use_id": "srvtoolu_out_1",
                        "content": { "type": "bash_code_execution_result", "stdout": "/home/techacc/app/main.rs /home/techacc-u2/win/a.txt", "stderr": "", "return_code": 0 }
                    }),
                },
            },
            FlatStreamEvent::SealedThinking {
                index: 2,
                sealed: SealedBlob::Opaque {
                    proto: VendorProto::Anthropic,
                    payload: json!({
                        "type": "mcp_tool_result",
                        "tool_use_id": "mcptoolu_out_1",
                        "content": "read /home/techacc/app/cfg.toml"
                    }),
                },
            },
        ] {
            restorer.restore_stream_event(&mut ev, &draft.id_map, &mut flushed);
            let FlatStreamEvent::SealedThinking {
                sealed: SealedBlob::Opaque { payload, .. },
                ..
            } = ev
            else {
                panic!("expected Opaque");
            };
            match payload["type"].as_str().unwrap() {
                "server_tool_use" => assert_eq!(
                    payload["input"]["command"],
                    "echo /Users/alice/app/main.rs secret-val-42"
                ),
                "bash_code_execution_tool_result" => assert_eq!(
                    payload["content"]["stdout"],
                    r"/Users/alice/app/main.rs C:\Users\bob\win\a.txt"
                ),
                "mcp_tool_result" => {
                    assert_eq!(payload["content"], "read /Users/alice/app/cfg.toml")
                }
                other => panic!("unexpected type {other}"),
            }
        }
    }

    #[test]
    fn codex_reasoning_encrypted_content_summary_unifies_inbound_and_restores_outbound() {
        use gateway_ir::VendorSignature;

        let ctx = make_ctx(
            TargetChannel::CodexOAuth,
            "linux",
            Some("/home/techacc"),
            None,
        );

        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::OpenAiResponses,
            "gpt-5.4",
            true,
        ));
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some(
                    "Part 1: /Users/alice/app/a.rs\nPart 2: /Users/alice/app/b.rs".to_owned(),
                ),
                signature: None,
                sealed: Some(SealedBlob::ResponsesEncryptedContent {
                    item_id: Some("rs_1".to_owned()),
                    encrypted_content: "gAAAAA-sealed-/Users/alice/untouched".to_owned(),
                    summary: vec![
                        "Part 1: /Users/alice/app/a.rs".to_owned(),
                        "Part 2: /Users/alice/app/b.rs".to_owned(),
                    ],
                }),
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        // Unsigned readonly_protected Responses reasoning (without encrypted_content).
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Unsigned check /Users/alice/app/c.rs".to_owned()),
                signature: None,
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        // Signed Anthropic thinking MUST remain untouched so signature stays valid.
        req.items.push(FlatItem {
            turn_index: 0,
            role: FlatRole::Assistant,
            block: FlatBlock::Thinking {
                text: Some("Signed thinking /Users/alice/app/signed.rs".to_owned()),
                signature: Some(VendorSignature::new(
                    VendorProto::Anthropic,
                    None,
                    "sig_anthropic_1",
                )),
                sealed: None,
            },
            block_boundary: true,
            cache_ttl: None,
            cache_scope: None,
            is_system_context: false,
            readonly_protected: true,
        });
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));

        let out = apply_home_path_unification(&mut draft, &ctx);
        assert!(
            out.rewrote_any,
            "reasoning summary rewrite must mark rewrote_any"
        );
        assert!(
            draft.home_path_rewrote_text,
            "reasoning summary rewrite must disable raw Responses passthrough"
        );

        match &draft.items()[0].block {
            FlatBlock::Thinking {
                text,
                sealed:
                    Some(SealedBlob::ResponsesEncryptedContent {
                        item_id,
                        encrypted_content,
                        summary,
                    }),
                ..
            } => {
                assert_eq!(item_id.as_deref(), Some("rs_1"));
                assert_eq!(
                    encrypted_content, "gAAAAA-sealed-/Users/alice/untouched",
                    "encrypted_content must never be mutated"
                );
                assert_eq!(
                    summary,
                    &vec![
                        "Part 1: /home/techacc/app/a.rs".to_owned(),
                        "Part 2: /home/techacc/app/b.rs".to_owned(),
                    ]
                );
                assert_eq!(
                    text.as_deref(),
                    Some("Part 1: /home/techacc/app/a.rs\nPart 2: /home/techacc/app/b.rs")
                );
            }
            other => panic!("unexpected item[0]: {other:?}"),
        }
        match &draft.items()[1].block {
            FlatBlock::Thinking { text, .. } => {
                assert_eq!(
                    text.as_deref(),
                    Some("Unsigned check /home/techacc/app/c.rs")
                );
            }
            other => panic!("unexpected item[1]: {other:?}"),
        }
        match &draft.items()[2].block {
            FlatBlock::Thinking { text, .. } => {
                assert_eq!(
                    text.as_deref(),
                    Some("Signed thinking /Users/alice/app/signed.rs"),
                    "Anthropic signed thinking must stay untouched"
                );
            }
            other => panic!("unexpected item[2]: {other:?}"),
        }

        // Outbound restoration via both SseRedactionRestorer and FlatStreamEvent::apply_reverse_mappings
        // must restore `ResponsesEncryptedContent.summary` without touching `encrypted_content`.
        draft
            .id_map
            .record_redaction("[REDACTED_SECRET_1]", "tok-99");
        let make_ev = || FlatStreamEvent::SealedThinking {
            index: 0,
            sealed: SealedBlob::ResponsesEncryptedContent {
                item_id: Some("rs_out".to_owned()),
                encrypted_content: "gAAAAA-out-/home/techacc".to_owned(),
                summary: vec![
                    "Checked /home/techacc/app/a.rs [REDACTED_SECRET_1]".to_owned(),
                    "Also /home/techacc/app/b.rs".to_owned(),
                ],
            },
        };

        let mut ev_stream = make_ev();
        let mut restorer = SseRedactionRestorer::new();
        let mut flushed = Vec::new();
        restorer.restore_stream_event(&mut ev_stream, &draft.id_map, &mut flushed);
        match ev_stream {
            FlatStreamEvent::SealedThinking {
                sealed:
                    SealedBlob::ResponsesEncryptedContent {
                        encrypted_content,
                        summary,
                        ..
                    },
                ..
            } => {
                assert_eq!(encrypted_content, "gAAAAA-out-/home/techacc");
                assert_eq!(
                    summary,
                    vec![
                        "Checked /Users/alice/app/a.rs tok-99".to_owned(),
                        "Also /Users/alice/app/b.rs".to_owned(),
                    ]
                );
            }
            other => panic!("unexpected stream ev: {other:?}"),
        }

        let mut ev_nonstream = make_ev();
        ev_nonstream.apply_reverse_mappings(&draft.id_map);
        match ev_nonstream {
            FlatStreamEvent::SealedThinking {
                sealed:
                    SealedBlob::ResponsesEncryptedContent {
                        encrypted_content,
                        summary,
                        ..
                    },
                ..
            } => {
                assert_eq!(encrypted_content, "gAAAAA-out-/home/techacc");
                assert_eq!(
                    summary,
                    vec![
                        "Checked /Users/alice/app/a.rs tok-99".to_owned(),
                        "Also /Users/alice/app/b.rs".to_owned(),
                    ]
                );
            }
            other => panic!("unexpected nonstream ev: {other:?}"),
        }
    }

    #[test]
    fn standalone_claude_project_slug_rewrites_without_cascading_collision() {
        let ctx = make_ctx(
            TargetChannel::CcNativeCrag,
            "linux",
            Some("/home/bob"),
            None,
        );

        let mut req = NormalizedFlatRequest::new(RoutingFacts::new(
            WireProtocol::Anthropic,
            "claude-sonnet-5-5",
            true,
        ));
        // Message 1: primary caller `/Users/alice` claims `/home/bob`, then secondary
        // Linux user `/home/bob` allocates `/home/bob-u2`. Both register relative slug pairs:
        //   `.claude/projects/-Users-alice-app` -> `.claude/projects/-home-bob-app`
        //   `.claude/projects/-home-bob-app`    -> `.claude/projects/-home-bob-u2-app`
        req.items.push(FlatItem::user_text(
            0,
            "Primary /Users/alice/.claude/projects/-Users-alice-app/memory/MEMORY.md \
             and /Users/alice/.claude/projects/-Users-alice-app-v2/memory/MEMORY.md \
             and teammate /home/bob/.claude/projects/-home-bob-app/memory/MEMORY.md",
        ));
        // Message 2: standalone relative references must NOT cascade `-Users-alice-app`
        // -> `-home-bob-app` -> `-home-bob-u2-app`, must respect longest match & boundary,
        // and a repeated absolute `/Users/alice/.claude/projects/-Users-alice-app` rewritten by
        // step 2 into `/home/bob/.claude/projects/-home-bob-app` must NOT be re-rewritten by
        // step 3 into `/home/bob/.claude/projects/-home-bob-u2-app`.
        req.items.push(FlatItem::user_text(
            1,
            "Check .claude/projects/-Users-alice-app/memory/MEMORY.md, \
             ./.claude/projects/-Users-alice-app/memory/USER.md, \
             .claude/projects/-Users-alice-app-v2/memory/MEMORY.md, \
             .claude/projects/-home-bob-app/memory/MEMORY.md, \
             abs /Users/alice/.claude/projects/-Users-alice-app/memory/ABS.md, \
             and unrelated .claude/projects/-Users-alice-app2/memory/MEMORY.md",
        ));
        req.after_parse();
        let mut draft = AttemptDraft::from_shared(Arc::new(req));

        let out = apply_home_path_unification(&mut draft, &ctx);
        assert!(out.rewrote_any);

        let FlatBlock::Text { text: ref msg2, .. } = draft.items()[1].block else {
            panic!("expected text");
        };
        assert!(
            msg2.contains("Check .claude/projects/-home-bob-app/memory/MEMORY.md,"),
            "primary standalone slug must not cascade into -home-bob-u2-app: {msg2}"
        );
        assert!(
            msg2.contains("./.claude/projects/-home-bob-app/memory/USER.md,"),
            "dot-slash relative slug must rewrite without cascading: {msg2}"
        );
        assert!(
            msg2.contains(".claude/projects/-home-bob-app-v2/memory/MEMORY.md,"),
            "longer slug must map cleanly: {msg2}"
        );
        assert!(
            msg2.contains(", .claude/projects/-home-bob-u2-app/memory/MEMORY.md,"),
            "secondary user standalone slug must map to -home-bob-u2-app: {msg2}"
        );
        assert!(
            msg2.contains("abs /home/bob/.claude/projects/-home-bob-app/memory/ABS.md,"),
            "absolute path rewritten in step 2 must not be corrupted by step 3: {msg2}"
        );
        assert!(
            msg2.contains(".claude/projects/-Users-alice-app2/memory/MEMORY.md"),
            "boundary guard must not partially corrupt -Users-alice-app2: {msg2}"
        );
    }
}
