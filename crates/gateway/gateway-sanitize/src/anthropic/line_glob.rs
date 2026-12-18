//! Case-insensitive single-line glob matching for Anthropic custom sanitizer rules.

#[derive(Clone, Debug)]
pub(super) struct ParsedLineGlob {
    lower_segments: Vec<Vec<char>>,
    has_wildcard: bool,
    pub(super) is_empty_match: bool,
    has_leading_wildcard: bool,
    has_trailing_wildcard: bool,
    first_literal_idx: usize,
    last_literal_idx: usize,
    any_segment_has_newline: bool,
}

fn char_to_same_len_lower(ch: char) -> char {
    if ch.is_ascii() {
        return ch.to_ascii_lowercase();
    }
    if ch == '\u{0130}' {
        return 'i';
    }
    let mut lower = ch.to_lowercase();
    let first = lower.next().unwrap_or(ch);
    if lower.next().is_none() { first } else { ch }
}

pub(super) fn parse_line_glob_pattern(pattern: &str) -> ParsedLineGlob {
    if pattern.is_empty() {
        return ParsedLineGlob {
            lower_segments: vec![Vec::new()],
            has_wildcard: false,
            is_empty_match: true,
            has_leading_wildcard: false,
            has_trailing_wildcard: false,
            first_literal_idx: 0,
            last_literal_idx: 0,
            any_segment_has_newline: false,
        };
    }

    let mut segments: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut has_wildcard = false;
    let mut chars = pattern.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => buf.push('\n'),
                    'r' => buf.push('\r'),
                    't' => buf.push('\t'),
                    '\\' => buf.push('\\'),
                    '*' => buf.push('*'),
                    other => {
                        buf.push('\\');
                        buf.push(other);
                    }
                }
            } else {
                buf.push('\\');
            }
            continue;
        }
        if ch == '*' {
            segments.push(std::mem::take(&mut buf));
            has_wildcard = true;
            while chars.peek() == Some(&'*') {
                chars.next();
            }
            continue;
        }
        buf.push(ch);
    }
    segments.push(buf);

    let is_empty_match = segments.iter().all(String::is_empty);
    let lower_segments: Vec<Vec<char>> = segments
        .iter()
        .map(|s| s.chars().map(char_to_same_len_lower).collect())
        .collect();
    let has_leading_wildcard = has_wildcard && segments.first().is_some_and(String::is_empty);
    let has_trailing_wildcard = has_wildcard && segments.last().is_some_and(String::is_empty);
    let first_literal_idx = usize::from(has_leading_wildcard);
    let last_literal_idx = if has_trailing_wildcard && segments.len() >= 2 {
        segments.len() - 2
    } else {
        segments.len().saturating_sub(1)
    };
    let mut any_segment_has_newline = false;
    if !is_empty_match && first_literal_idx <= last_literal_idx {
        for seg in &segments[first_literal_idx..=last_literal_idx] {
            if seg.contains('\n') || seg.contains('\r') {
                any_segment_has_newline = true;
                break;
            }
        }
    }

    ParsedLineGlob {
        lower_segments,
        has_wildcard,
        is_empty_match,
        has_leading_wildcard,
        has_trailing_wildcard,
        first_literal_idx,
        last_literal_idx,
        any_segment_has_newline,
    }
}

fn find_char_subslice(haystack: &[char], needle: &[char], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from <= haystack.len()).then_some(from);
    }
    if from + needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last_start = haystack.len() - needle.len();
    (from..=last_start)
        .find(|&idx| haystack[idx] == first && haystack[idx..idx + needle.len()] == *needle)
}

fn find_line_end_chars(chars: &[char], start: usize) -> usize {
    let mut idx = start;
    while idx < chars.len() {
        if matches!(chars[idx], '\n' | '\r') {
            return idx;
        }
        idx += 1;
    }
    chars.len()
}

pub(super) fn apply_single_line_glob(
    text: &str,
    parsed: &ParsedLineGlob,
    replacement: &str,
) -> Option<String> {
    if text.is_empty() || parsed.is_empty_match {
        return None;
    }
    let orig_chars: Vec<char> = text.chars().collect();
    let lower_chars: Vec<char> = orig_chars
        .iter()
        .copied()
        .map(char_to_same_len_lower)
        .collect();

    if !parsed.has_wildcard {
        let needle = &parsed.lower_segments[0];
        let mut cursor = 0usize;
        let mut out: Option<String> = None;
        while let Some(hit) = find_char_subslice(&lower_chars, needle, cursor) {
            let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
            buf.extend(&orig_chars[cursor..hit]);
            buf.push_str(replacement);
            cursor = hit + needle.len();
        }
        let mut final_str = out?;
        final_str.extend(&orig_chars[cursor..]);
        return (final_str != text).then_some(final_str);
    }

    let first_needle = &parsed.lower_segments[parsed.first_literal_idx];
    let first_len = first_needle.len();
    let mut cursor = 0usize;
    let mut search_from = 0usize;
    let mut out: Option<String> = None;

    while search_from <= lower_chars.len() {
        let Some(hit) = find_char_subslice(&lower_chars, first_needle, search_from) else {
            break;
        };

        let mut match_start = hit;
        if parsed.has_leading_wildcard {
            let mut ms = hit;
            while ms > cursor {
                if matches!(lower_chars[ms - 1], '\n' | '\r') {
                    break;
                }
                ms -= 1;
            }
            match_start = ms;
        }

        let mut pos = hit + first_len;
        let mut matched = true;
        let mut failed_line_end: Option<usize> = None;
        let mut no_more_in_text = false;

        for j in (parsed.first_literal_idx + 1)..=parsed.last_literal_idx {
            let seg = &parsed.lower_segments[j];
            let line_end = find_line_end_chars(&lower_chars, pos);
            let Some(next_hit) = find_char_subslice(&lower_chars, seg, pos) else {
                matched = false;
                no_more_in_text = true;
                break;
            };
            if next_hit > line_end {
                matched = false;
                failed_line_end = Some(line_end);
                break;
            }
            pos = next_hit + seg.len();
        }

        if no_more_in_text {
            break;
        }
        if !matched {
            if !parsed.any_segment_has_newline {
                if let Some(le) = failed_line_end {
                    search_from = le + 1;
                    continue;
                }
            }
            search_from = hit + 1;
            continue;
        }

        if parsed.has_trailing_wildcard {
            pos = find_line_end_chars(&lower_chars, pos);
        }

        let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
        buf.extend(&orig_chars[cursor..match_start]);
        buf.push_str(replacement);
        cursor = pos;
        search_from = pos;
    }

    let mut final_str = out?;
    final_str.extend(&orig_chars[cursor..]);
    (final_str != text).then_some(final_str)
}
