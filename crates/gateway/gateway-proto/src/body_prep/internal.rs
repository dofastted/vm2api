use regex::Regex;
use std::sync::LazyLock;

static INTERNAL_SHM_PATH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"/(?:[^\s"'`<>]+/)?shm-(?:w|egress)-?\d+-[0-9a-f]{6,32}(?:/[^\s"'`<>]*)?"#)
        .unwrap()
});
static INTERNAL_CRAG_SESSION_PATH_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"/[^\s"'`<>]*\.crag-sessions/sessions/[^\s"'`<>]+"#).unwrap());
static EMPTY_CONTEXT_REMINDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^<system-reminder>\s*(?:As you answer the user's questions, you can use the following context:\s*)?</system-reminder>$").unwrap()
});
static EMPTY_PLAIN_CONTEXT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:As you answer the user's questions, you can use the following context:\s*)?$",
    )
    .unwrap()
});
fn strip_user_email_section_lines(text: &str) -> String {
    let mut out_lines: Vec<&str> = Vec::new();
    let mut skipping = false;
    for line in text.split('\n') {
        let stripped = line.trim_end_matches('\r');
        if stripped == "# userEmail" {
            skipping = true;
            continue;
        }
        if skipping {
            let trimmed = stripped.trim_start_matches([' ', '\t']);
            if trimmed.starts_with("# ")
                || trimmed.starts_with("#\t")
                || trimmed.starts_with("</system-reminder>")
            {
                skipping = false;
                out_lines.push(line);
            }
            continue;
        }
        out_lines.push(line);
    }
    let mut joined = out_lines.join("\n");
    while joined.contains("\n\n\n") {
        joined = joined.replace("\n\n\n", "\n\n");
    }
    joined
}

fn strip_user_email_section_from_reminder(reminder: &str) -> String {
    let joined = strip_user_email_section_lines(reminder);
    if EMPTY_CONTEXT_REMINDER_RE.is_match(joined.trim()) {
        String::new()
    } else {
        joined
    }
}

pub fn scrub_internal_leaks(
    text: &str,
    scrub_user_email: bool,
    scrub_internal_paths: bool,
) -> String {
    scrub_internal_leaks_with_context(text, scrub_user_email, scrub_internal_paths, false)
}

pub fn scrub_internal_leaks_with_context(
    text: &str,
    scrub_user_email: bool,
    scrub_internal_paths: bool,
    is_system_context: bool,
) -> String {
    if text.is_empty() {
        return String::new();
    }
    let mut next = text.to_owned();
    if scrub_user_email && next.contains("# userEmail") {
        if next.contains("<system-reminder>") {
            let mut rebuilt = String::with_capacity(next.len());
            let mut pos = 0usize;
            while let Some(rel_start) = next[pos..].find("<system-reminder>") {
                let start = pos + rel_start;
                rebuilt.push_str(&next[pos..start]);
                if let Some(rel_end) = next[start..].find("</system-reminder>") {
                    let end = start + rel_end + "</system-reminder>".len();
                    let block = &next[start..end];
                    if block.contains("# userEmail") {
                        rebuilt.push_str(&strip_user_email_section_from_reminder(block));
                    } else {
                        rebuilt.push_str(block);
                    }
                    pos = end;
                } else {
                    rebuilt.push_str(&next[start..]);
                    pos = next.len();
                    break;
                }
            }
            rebuilt.push_str(&next[pos..]);
            if !text.starts_with('\n') {
                next = rebuilt.trim_start_matches('\n').to_owned();
            } else {
                next = rebuilt;
            }
        }
        if is_system_context && next.contains("# userEmail") {
            let mut stripped = strip_user_email_section_lines(&next);
            if !text.starts_with('\n') {
                stripped = stripped.trim_start_matches('\n').to_owned();
            }
            if !text.ends_with('\n') {
                stripped = stripped.trim_end_matches('\n').to_owned();
            }
            if EMPTY_PLAIN_CONTEXT_RE.is_match(stripped.trim()) {
                next = String::new();
            } else {
                next = stripped;
            }
        }
    }
    if scrub_internal_paths && (next.contains("/shm-") || next.contains(".crag-sessions/")) {
        let s1 = INTERNAL_SHM_PATH_RE.replace_all(&next, "/tmp");
        let s2 = INTERNAL_CRAG_SESSION_PATH_RE.replace_all(&s1, "/tmp/workspace");
        next = s2.into_owned();
    }
    next
}
