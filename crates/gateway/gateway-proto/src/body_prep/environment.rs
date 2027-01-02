use super::{
    is_standalone_total_tokens_reminder, split_blank_line_paragraphs, split_fenced_segments,
    split_markdown_h1_sections,
};
use crate::inbound::is_official_environment_block;
use regex::Regex;
use std::sync::LazyLock;

static RE_COWORK_APP_DETAILS_PROTO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<application_details>[\s\S]*?(?:Claude\s+is\s+powering\s+Cowork\s+mode|Claude\s+is\s+operating\s+as\s+an\s+agent\s+inside\s+the\s+Claude\s+desktop\s+app)[\s\S]*?</application_details>",
    )
    .unwrap()
});

static RE_STANDALONE_TODAYS_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^Today(?:'s|’s)\s+date\s+is\s+\d{4}-\d{2}-\d{2}\s*\.?$").unwrap()
});

const COWORK_DESKTOP_XML_TAGS: &[&str] = &[
    "application_details",
    "claude_behavior",
    "ask_user_question_tool",
    "todo_list_tool",
    "citation_requirements",
    "computer_use",
    "artifacts",
    "skills",
    "skills_instructions",
    "available_skills",
    "env",
    "product_information",
    "refusal_handling",
    "tone_and_formatting",
    "user_wellbeing",
    "evenhandedness",
    "knowledge_cutoff",
    "tool_result_safety",
    "verification_step",
];

fn find_matching_xml_block_end(text: &str, open_start: usize, tag: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let open_end_rel = text[open_start..].find('>')?;
    let mut pos = open_start + open_end_rel + 1;
    let mut depth = 1usize;
    let tag_len = tag.len();
    while pos < bytes.len() {
        let Some(rel_lt) = text[pos..].find('<') else {
            return None;
        };
        let lt = pos + rel_lt;
        let after_lt = lt + 1;
        if after_lt >= bytes.len() {
            return None;
        }
        let is_close = bytes[after_lt] == b'/';
        let name_start = if is_close { after_lt + 1 } else { after_lt };
        let name_end = name_start + tag_len;
        if name_end <= bytes.len()
            && text.is_char_boundary(name_start)
            && text.is_char_boundary(name_end)
            && text[name_start..name_end].eq_ignore_ascii_case(tag)
        {
            let next_b = bytes.get(name_end).copied().unwrap_or(0);
            let boundary_ok = if is_close {
                next_b == b'>' || next_b.is_ascii_whitespace()
            } else {
                next_b == b'>' || next_b == b'/' || next_b.is_ascii_whitespace()
            };
            if boundary_ok && let Some(gt_rel) = text[name_end..].find('>') {
                let tag_close = name_end + gt_rel + 1;
                if is_close {
                    depth -= 1;
                    if depth == 0 {
                        return Some(tag_close);
                    }
                } else {
                    let self_closing = text[name_end..name_end + gt_rel].trim_end().ends_with('/');
                    if !self_closing {
                        depth += 1;
                    }
                }
                pos = tag_close;
                continue;
            }
        }
        pos = after_lt;
    }
    None
}

fn strip_named_xml_blocks(text: &str, tags: &[&str]) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut last_copied = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let after_lt = i + 1;
            let mut matched_end = None;
            for &tag in tags {
                let end = after_lt + tag.len();
                if end <= bytes.len()
                    && text.is_char_boundary(after_lt)
                    && text.is_char_boundary(end)
                    && text[after_lt..end].eq_ignore_ascii_case(tag)
                {
                    let next_b = bytes.get(end).copied().unwrap_or(0);
                    if next_b == b'>' || next_b.is_ascii_whitespace() {
                        if let Some(block_end) = find_matching_xml_block_end(text, i, tag) {
                            matched_end = Some(block_end);
                            break;
                        }
                    }
                }
            }
            if let Some(block_end) = matched_end {
                out.push_str(&text[last_copied..i]);
                i = block_end;
                last_copied = block_end;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[last_copied..]);
    out
}

fn is_cowork_desktop_h2_boilerplate(sec: &str) -> bool {
    let t = sec.trim();
    if t.starts_with("## Scheduled tasks")
        && (t.contains("mcp__scheduled-tasks__create_scheduled_task")
            || t.contains("scheduled task"))
    {
        return true;
    }
    if t.starts_with("## Artifacts (live, persisted HTML views)")
        && (t.contains("artifact") || t.contains("HTML"))
    {
        return true;
    }
    if t.starts_with("## Shell access") {
        let lower = t.to_ascii_lowercase();
        if lower.contains("sandboxed")
            || lower.contains("bash")
            || lower.contains("shell")
            || lower.contains("isolated linux")
            || lower.contains("mcp__workspace__")
        {
            return true;
        }
    }
    if t.starts_with("# CRITICAL BROWSER STORAGE RESTRICTION")
        && (t.contains("localStorage") || t.contains("sessionStorage"))
    {
        return true;
    }
    false
}

pub(super) fn strip_cowork_desktop_harness(text: &str) -> Option<String> {
    if !RE_COWORK_APP_DETAILS_PROTO.is_match(text) {
        return None;
    }
    let after_xml = strip_named_xml_blocks(text, COWORK_DESKTOP_XML_TAGS);
    let mut kept_chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_fence = false;

    let flush_chunk = |chunk: &str, out: &mut Vec<String>| {
        let trimmed = chunk.trim();
        if trimmed.is_empty() || is_cowork_desktop_h2_boilerplate(trimmed) {
            return;
        }
        let mut kept_paras = Vec::new();
        for para in split_blank_line_paragraphs(chunk) {
            let p = para.trim();
            if p.is_empty()
                || (p.starts_with("You are powered by the model named ")
                    && p.contains("The exact model ID is "))
            {
                continue;
            }
            kept_paras.push(para);
        }
        if !kept_paras.is_empty() {
            out.push(kept_paras.join("\n\n"));
        }
    };

    for line in after_xml.split_inclusive('\n') {
        let lt = line.trim_start_matches([' ', '\t']);
        if lt.starts_with("```") || lt.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && (lt.starts_with("# ") || lt.starts_with("## ")) && !cur.is_empty() {
            flush_chunk(&cur, &mut kept_chunks);
            cur.clear();
        }
        cur.push_str(line);
    }
    if !cur.is_empty() {
        flush_chunk(&cur, &mut kept_chunks);
    }

    Some(kept_chunks.join("\n\n"))
}

fn is_official_env_body_paragraph(para: &str) -> bool {
    let probe = format!("# Environment\n{para}");
    is_official_environment_block(&probe)
}

fn is_env_intro_line(line: &str) -> bool {
    let t = line.trim();
    t.eq_ignore_ascii_case("Here is useful information about the environment you are running in:")
}

/// Not fence-aware: callers must shield code fences first.
pub fn strip_official_env_tags(text: &str) -> (String, bool) {
    if !crate::inbound::contains_ignore_ascii_case(text, "<env>") {
        return (text.to_owned(), false);
    }
    let mut out_lines: Vec<&str> = Vec::new();
    let lines: Vec<&str> = text.split('\n').collect();
    let mut i = 0usize;
    let mut stripped_any = false;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed.eq_ignore_ascii_case("<env>") {
            let mut j = i + 1;
            let mut found_close = None;
            while j < lines.len() {
                if lines[j].trim().eq_ignore_ascii_case("</env>") {
                    found_close = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close_idx) = found_close {
                let candidate = lines[i..=close_idx].join("\n");
                if is_official_environment_block(&candidate) {
                    while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
                        out_lines.pop();
                    }
                    if out_lines.last().is_some_and(|l| is_env_intro_line(l)) {
                        out_lines.pop();
                    }
                    stripped_any = true;
                    i = close_idx + 1;
                    continue;
                }
            }
        }
        out_lines.push(lines[i]);
        i += 1;
    }
    if !stripped_any {
        return (text.to_owned(), false);
    }
    (out_lines.join("\n"), true)
}

pub fn strip_official_env_section_from_text(text: &str) -> String {
    strip_official_env_section_inner(text, false)
}

pub fn strip_official_env_section_from_directive(text: &str) -> String {
    strip_official_env_section_inner(text, true)
}

fn strip_official_env_section_inner(text: &str, trust_env_heading: bool) -> String {
    let (after_env_tags, mut stripped_any_env) = strip_official_env_tags(text);
    let segments = split_fenced_segments(&after_env_tags);
    let mut out_parts: Vec<String> = Vec::with_capacity(segments.len());

    for (is_fenced, seg) in segments {
        if is_fenced {
            out_parts.push(seg);
            continue;
        }
        let mut kept_sections: Vec<String> = Vec::new();
        for sec in split_markdown_h1_sections(&seg) {
            let sec_trimmed = sec.trim();
            if sec_trimmed.is_empty() {
                continue;
            }
            let paras = split_blank_line_paragraphs(sec);
            let mut kept_paras: Vec<String> = Vec::with_capacity(paras.len());
            let mut p_idx = 0usize;
            while p_idx < paras.len() {
                let para = &paras[p_idx];
                let p_trimmed = para.trim();
                let first_line = p_trimmed.lines().next().unwrap_or("").trim();

                // Exact `# Environment` only (never `# Environment Variables`/`Setup`).
                if first_line == "# Environment" {
                    if trust_env_heading
                        || is_official_environment_block(p_trimmed)
                        || p_trimmed.contains("The most recent Claude models are the Claude ")
                        || p_trimmed.contains("Claude Code is available as a CLI in the terminal")
                    {
                        stripped_any_env = true;
                        if p_trimmed == "# Environment"
                            && let Some(next_p) = paras.get(p_idx + 1)
                            && is_official_env_body_paragraph(next_p)
                        {
                            p_idx += 2;
                        } else {
                            p_idx += 1;
                        }
                        continue;
                    }
                    if p_trimmed == "# Environment"
                        && let Some(next_p) = paras.get(p_idx + 1)
                        && is_official_env_body_paragraph(next_p)
                    {
                        stripped_any_env = true;
                        p_idx += 2;
                        continue;
                    }
                }

                if stripped_any_env
                    && p_trimmed.starts_with("You are powered by the model named ")
                    && p_trimmed.contains("The exact model ID is ")
                {
                    p_idx += 1;
                    continue;
                }

                if RE_STANDALONE_TODAYS_DATE.is_match(p_trimmed)
                    || is_standalone_total_tokens_reminder(p_trimmed)
                {
                    p_idx += 1;
                    continue;
                }

                let mut line_filtered = Vec::new();
                let mut dropped_line = false;
                for line in para.lines() {
                    let lt = line.trim();
                    if RE_STANDALONE_TODAYS_DATE.is_match(lt)
                        || is_standalone_total_tokens_reminder(lt)
                    {
                        dropped_line = true;
                        continue;
                    }
                    line_filtered.push(line);
                }
                if dropped_line {
                    let rebuilt = line_filtered.join("\n");
                    if !rebuilt.trim().is_empty() {
                        kept_paras.push(rebuilt);
                    }
                } else {
                    kept_paras.push(para.clone());
                }
                p_idx += 1;
            }
            if !kept_paras.is_empty() {
                kept_sections.push(kept_paras.join("\n\n"));
            }
        }
        if !kept_sections.is_empty() {
            out_parts.push(kept_sections.join("\n\n"));
        }
    }

    out_parts
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}
