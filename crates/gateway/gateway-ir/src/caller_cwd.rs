//! Single-source-of-truth inbound `caller_cwd` extraction and validation.
//!
//! Kept in exact 1:1 parity with Node `legacy/node/src/lib/identity/cwd-mapping.mjs`
//! (`validateCallerCwd` / `detectCallerCwdFromBody`) and CRAG `validate_caller_cwd`,
//! verified by the shared golden fixture `test/fixtures/caller-cwd-parity.json`.

use crate::draft::AttemptDraft;
use crate::model::{DirectivePos, FlatBlock};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

const MAX_CALLER_CWD_BYTES: usize = 512;

const INTERNAL_PROBE_CWD_MARKERS: &[&str] = &[
    "crag-selfprobe-",
    "shm-w",
    "shm-egress-",
    "shm-sess-",
    "/run/kin/work",
    ".crag-sessions",
    "/var/lib/kin-slot",
];

static RE_HTML_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)&(?:#[0-9]+|#x[0-9a-f]+|[a-z][a-z0-9]*);").expect("valid html entity regex")
});

static RE_CWD_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<cwd>[ \t]*\r?\n?[ \t]*([^\r\n<]+?)[ \t]*\r?\n?[ \t]*</cwd>")
        .expect("valid cwd tag regex")
});

static RE_PRIMARY_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Primary working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid primary cwd regex")
});

static RE_CURRENT_CWD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Current working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid current cwd regex")
});

static RE_WORKING_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?im)^[ \t]*(?:[-*][ \t]*)?Working directory:[ \t]*([^\r\n<]+)\r?$")
        .expect("valid working dir regex")
});

/// A bare `cwd:` key (any case, optional `-`/`*` bullet), as CRAG `split_fact_line` reads it.
static RE_BARE_CWD_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[-*][ \t]*)?cwd:[ \t]*(.+)$").expect("valid bare cwd regex")
});

/// A Markdown fence opener/closer: 3+ backticks or tildes (CommonMark), returning its char/length.
fn code_fence(line: &str) -> Option<(char, usize)> {
    let ch = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let len = line.chars().take_while(|&c| c == ch).count();
    (len >= 3).then_some((ch, len))
}

/// Lowest tier (vm2api#4806): a bare `cwd:` line, only inside an exact `# Environment` section or
/// a closed `<env>…</env>` block and never inside a Markdown code fence, so prose, YAML or a
/// pasted example `cwd:` never becomes the working directory.
fn extract_bare_env_cwd(text: &str) -> Option<String> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|raw| raw.trim_end_matches('\r').trim_matches([' ', '\t']))
        .collect();
    let mut fence: Option<(char, usize)> = None;
    let mut in_section = false;
    let mut in_tag = false;
    for (i, &line) in lines.iter().enumerate() {
        if let Some((ch, len)) = fence {
            // An unclosed fence runs to the end of the text.
            if code_fence(line).is_some_and(|(c, l)| c == ch && l >= len)
                && line.trim_start_matches(ch).is_empty()
            {
                fence = None;
            }
            continue;
        }
        if let Some(open) = code_fence(line) {
            fence = Some(open);
            continue;
        }
        if line.starts_with('#') {
            in_section = line == "# Environment";
            in_tag = false;
            continue;
        }
        if line.eq_ignore_ascii_case("<env>") {
            // Only a block with its own `</env>` (before any heading or fence) counts.
            in_tag = lines[i + 1..]
                .iter()
                .take_while(|l| !l.starts_with('#') && code_fence(l).is_none())
                .any(|l| l.eq_ignore_ascii_case("</env>"));
            continue;
        }
        if line.eq_ignore_ascii_case("</env>") {
            in_tag = false;
            continue;
        }
        if !(in_section || in_tag) {
            continue;
        }
        if let Some(valid) = RE_BARE_CWD_LINE
            .captures(line)
            .and_then(|c| validate_caller_cwd(&c[1]))
        {
            return Some(valid);
        }
    }
    None
}

fn is_internal_probe_or_sandbox_cwd(normalized: &str) -> bool {
    let lower_fwd = normalized.replace('\\', "/").to_ascii_lowercase();
    INTERNAL_PROBE_CWD_MARKERS
        .iter()
        .any(|marker| lower_fwd.contains(marker))
}

/// Validates and normalizes a caller-supplied working directory path.
///
/// Rules (aligned 1:1 with CRAG `validate_caller_cwd` and Node `validateCallerCwd`):
/// - Trims leading/trailing ASCII spaces (`' '`), rejects empty or > 512 UTF-8 bytes.
/// - Rejects control chars, `<`, `>`, Unicode line/paragraph separators, and HTML entities.
/// - Requires an absolute path: Unix `/...`, Windows drive `C:\...` or `C:/...`, or UNC
///   `\\server\share...` (with non-empty, non-`.`/`..` server and share and no `"|?*:`).
/// - Trims trailing path separators while preserving root (`/` or `C:\` / `C:/`).
/// - Rejects internal probe/sandbox paths (`crag-selfprobe-`, `shm-w`, `shm-egress-`,
///   `shm-sess-`, `/run/kin/work`, `.crag-sessions`, `/var/lib/kin-slot`).
pub fn validate_caller_cwd(raw: &str) -> Option<String> {
    let value = raw.trim_matches(' ');
    if value.is_empty() || value.len() > MAX_CALLER_CWD_BYTES {
        return None;
    }
    if value
        .chars()
        .any(|ch| ch.is_control() || matches!(ch, '<' | '>' | '\u{2028}' | '\u{2029}'))
        || RE_HTML_ENTITY.is_match(value)
    {
        return None;
    }

    let normalized = if value.starts_with('/') {
        let trimmed = value.trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            "/".to_owned()
        } else {
            trimmed.to_owned()
        }
    } else {
        match value.as_bytes() {
            [drive, b':', sep @ (b'\\' | b'/'), ..] if drive.is_ascii_alphabetic() => {
                let tail = &value[2..];
                if tail.contains(['"', '|', '?', '*', ':']) {
                    return None;
                }
                let trimmed_tail = tail.trim_end_matches(['/', '\\']);
                if trimmed_tail.is_empty() {
                    format!("{}{}", &value[..2], *sep as char)
                } else {
                    format!("{}{}", &value[..2], trimmed_tail)
                }
            }
            [b'\\', b'\\', ..] => {
                if value.contains(['"', '|', '?', '*', ':']) {
                    return None;
                }
                let mut parts = value[2..].split(['\\', '/']);
                for part in [parts.next()?, parts.next()?] {
                    if matches!(part.trim_matches(' '), "" | "." | "..") {
                        return None;
                    }
                }
                value.trim_end_matches(['/', '\\']).to_owned()
            }
            _ => return None,
        }
    };

    if is_internal_probe_or_sandbox_cwd(&normalized) {
        return None;
    }
    Some(normalized)
}

/// Canonical target/caller OS path family used for cross-OS `caller_cwd` virtualization.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CwdOsFamily {
    Linux,
    Darwin,
    Win32,
}

impl CwdOsFamily {
    /// Parses `os_family` / platform strings (`linux`, `darwin`/`macos`/`osx`, `win32`/`windows`/`win`).
    pub fn from_str_lossy(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "linux" => Some(Self::Linux),
            "darwin" | "macos" | "osx" => Some(Self::Darwin),
            "win32" | "windows" | "win" => Some(Self::Win32),
            _ => None,
        }
    }

    pub const fn as_platform_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Darwin => "darwin",
            Self::Win32 => "win32",
        }
    }

    pub const fn default_work_root(self) -> &'static str {
        match self {
            Self::Linux => "/home/user/work",
            Self::Darwin => "/Users/user/work",
            Self::Win32 => r"C:\Users\user\work",
        }
    }
}

/// Detects the unmistakable OS path family of a validated working directory path.
///
/// - Windows drive (`C:\...`, `C:/...`) or UNC (`\\server\share...`) -> `Some(CwdOsFamily::Win32)`
/// - macOS paths (`/Users/...`, `/Volumes/...`, `/Applications/...`, `/Library/...`,
///   `/private/var/...`, `/private/tmp/...`) -> `Some(CwdOsFamily::Darwin)`
/// - Linux paths (`/home/...`, `/root`, `/srv/...`, `/mnt/...`, `/proc/...`, `/sys/...`) ->
///   `Some(CwdOsFamily::Linux)`
/// - OS-neutral POSIX paths (e.g. `/workspace/repo`, `/opt/app`, `/tmp/demo`) -> `None`.
pub fn detect_cwd_os_family(path: &str) -> Option<CwdOsFamily> {
    let normalized = validate_caller_cwd(path)?;
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return Some(CwdOsFamily::Win32);
    }
    if normalized.starts_with(r"\\") {
        return Some(CwdOsFamily::Win32);
    }
    let is_darwin_users = normalized.eq_ignore_ascii_case("/users")
        || normalized
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("/users/"));
    if is_darwin_users
        || normalized.starts_with("/Volumes/")
        || normalized.starts_with("/Applications/")
        || normalized.starts_with("/Library/")
        || normalized.starts_with("/private/var/")
        || normalized.starts_with("/private/tmp/")
    {
        return Some(CwdOsFamily::Darwin);
    }
    if normalized == "/home"
        || normalized.starts_with("/home/")
        || normalized == "/root"
        || normalized.starts_with("/root/")
        || normalized.starts_with("/srv/")
        || normalized.starts_with("/mnt/")
        || normalized.starts_with("/proc/")
        || normalized.starts_with("/sys/")
    {
        return Some(CwdOsFamily::Linux);
    }
    None
}

/// True when `caller_cwd` has an OS path family incompatible with `target_os`
/// (e.g., macOS `/Users/...` or Windows `C:\...` targeting a Linux slot, Linux `/home/...`
/// targeting a virtual `darwin`/`win32` slot, or any Unix `/...` targeting a `win32` slot).
pub fn cwd_mismatches_target_os(caller_cwd: &str, target_os: CwdOsFamily) -> bool {
    let Some(normalized) = validate_caller_cwd(caller_cwd) else {
        return false;
    };
    match detect_cwd_os_family(&normalized) {
        Some(caller_os) => caller_os != target_os,
        None => target_os == CwdOsFamily::Win32 && normalized.starts_with('/'),
    }
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &b in bytes {
        hash ^= b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn sanitize_project_slug(caller_cwd: &str) -> String {
    let basename = caller_cwd
        .rsplit(['/', '\\'])
        .find(|seg| {
            let s = seg.trim();
            !s.is_empty()
                && s != "."
                && s != ".."
                && !(s.len() == 2
                    && s.as_bytes()[0].is_ascii_alphabetic()
                    && s.as_bytes()[1] == b':')
        })
        .unwrap_or("");

    let mut slug = String::with_capacity(basename.len().min(48));
    let mut prev_dash = false;
    for ch in basename.chars() {
        if slug.len() >= 48 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if matches!(ch, '-' | '_' | '.') {
            if !slug.is_empty() && !prev_dash {
                slug.push(ch);
                prev_dash = ch == '-';
            }
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches(|c| matches!(c, '-' | '_' | '.'));
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("project-{:08x}", fnv1a_32(caller_cwd.as_bytes()))
    } else {
        trimmed.to_owned()
    }
}

/// Automatically derives a slot-compatible virtual workspace path
/// `<effective_slot_work_root>/<project_slug>` when `caller_cwd` mismatches `target_os`.
///
/// Returns `None` when `caller_cwd` is invalid or already compatible with `target_os`.
pub fn derive_cross_os_virtual_cwd(
    caller_cwd: &str,
    target_os: CwdOsFamily,
    effective_work_root: Option<&str>,
) -> Option<String> {
    let normalized = validate_caller_cwd(caller_cwd)?;
    if !cwd_mismatches_target_os(&normalized, target_os) {
        return None;
    }

    let chosen_root = effective_work_root
        .and_then(validate_caller_cwd)
        .filter(|root| !cwd_mismatches_target_os(root, target_os))
        .unwrap_or_else(|| target_os.default_work_root().to_owned());

    let slug = sanitize_project_slug(&normalized);
    let derived = match target_os {
        CwdOsFamily::Win32 => {
            let root_win = chosen_root.replace('/', "\\");
            let trimmed_root = root_win.trim_end_matches('\\');
            format!(r"{trimmed_root}\{slug}")
        }
        CwdOsFamily::Linux | CwdOsFamily::Darwin => {
            let root_unix = chosen_root.replace('\\', "/");
            let trimmed_root = root_unix.trim_end_matches('/');
            if trimmed_root.is_empty() {
                format!("/{slug}")
            } else {
                format!("{trimmed_root}/{slug}")
            }
        }
    };
    validate_caller_cwd(&derived)
}

/// Extracts and validates the caller's working directory across ordered text slices using
/// strict 4-tier precedence:
/// 1. `<cwd>...</cwd>`
/// 2. `Primary working directory:`
/// 3. `Current working directory:`
/// 4. `Working directory:`
/// 5. bare `cwd:` inside `# Environment` / `<env>` only
pub fn extract_caller_cwd_from_texts(texts: &[&str]) -> Option<String> {
    let patterns: [&Regex; 4] = [
        &RE_CWD_TAG,
        &RE_PRIMARY_CWD,
        &RE_CURRENT_CWD,
        &RE_WORKING_DIR,
    ];
    for re in patterns {
        for text in texts {
            for caps in re.captures_iter(text) {
                if let Some(m) = caps.get(1) {
                    if let Some(valid) = validate_caller_cwd(m.as_str()) {
                        return Some(valid);
                    }
                }
            }
        }
    }
    texts.iter().find_map(|text| extract_bare_env_cwd(text))
}

/// Extracts the real inbound caller working directory from an [`AttemptDraft`] BEFORE
/// downstream builders strip `# Environment` / `system[]`.
///
/// Scans:
/// 1. Leading directives (`system[]`)
/// 2. Non-leading directives (`role: "system"` / `role: "developer"` / extracted `# Environment`)
/// 3. Text items before the first `assistant` item (`user` / `<system-reminder>`)
pub fn extract_caller_cwd_from_draft(draft: &AttemptDraft) -> Option<String> {
    let mut texts: Vec<&str> = Vec::new();
    for dir in draft.directives() {
        if dir.position == DirectivePos::Leading && !dir.text.is_empty() {
            texts.push(dir.text.as_str());
        }
    }
    for dir in draft.directives() {
        if dir.position != DirectivePos::Leading && !dir.text.is_empty() {
            texts.push(dir.text.as_str());
        }
    }
    let bound = draft.first_assistant_index().unwrap_or(draft.items().len());
    for item in &draft.items()[..bound] {
        if let FlatBlock::Text { text, .. } = &item.block {
            if !text.is_empty() {
                texts.push(text.as_str());
            }
        }
    }
    extract_caller_cwd_from_texts(&texts)
}

fn push_content_texts<'a>(val: &'a Value, out: &mut Vec<&'a str>) {
    match val {
        Value::String(s) if !s.is_empty() => out.push(s.as_str()),
        Value::Array(arr) => {
            for item in arr {
                match item {
                    Value::String(s) if !s.is_empty() => out.push(s.as_str()),
                    Value::Object(map) => {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            let is_text = map
                                .get("type")
                                .and_then(Value::as_str)
                                .is_none_or(|t| t == "text");
                            if is_text && !text.is_empty() {
                                out.push(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Extracts the real inbound caller working directory from a raw Anthropic JSON request body
/// (`system` + `role: "system"`/`"developer"` messages + pre-first-`assistant` messages).
pub fn extract_caller_cwd_from_json_body(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    let mut texts: Vec<&str> = Vec::new();
    if let Some(sys) = obj.get("system") {
        push_content_texts(sys, &mut texts);
    }
    if let Some(msgs) = obj.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if matches!(role, "system" | "developer") {
                if let Some(content) = msg.get("content") {
                    push_content_texts(content, &mut texts);
                }
            }
        }
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "assistant" {
                break;
            }
            if !matches!(role, "system" | "developer") {
                if let Some(content) = msg.get("content") {
                    push_content_texts(content, &mut texts);
                }
            }
        }
    }
    extract_caller_cwd_from_texts(&texts)
}
