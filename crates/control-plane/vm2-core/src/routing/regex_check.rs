//! `assertSafeToolDescriptionRegex` (gemini/tool-description-rules.mjs:131): the static ReDoS scan,
//! then `new RegExp(pattern, flags)`. The compile step uses `regress` (ECMAScript syntax); swap to
//! `vm2-jscompat::regexp` once it is merged (see DIFFERENCES.md).

struct Quant {
    end: usize,
    repeating: bool,
    possessive: bool,
}

/// `readQuantifierInfo(pattern, index)`; `p` is the pattern as UTF-16-ish units (chars suffice: every
/// comparison is against ASCII).
fn read_quantifier(p: &[char], index: usize) -> Option<Quant> {
    let at = |i: usize| p.get(i).copied();
    match at(index)? {
        '*' | '+' => {
            let lazy = at(index + 1) == Some('?');
            Some(Quant {
                end: index + if lazy { 2 } else { 1 },
                repeating: true,
                possessive: !lazy && at(index + 1) == Some('+'),
            })
        }
        '?' => {
            let lazy = at(index + 1) == Some('?');
            Some(Quant {
                end: index + if lazy { 2 } else { 1 },
                repeating: false,
                possessive: !lazy && at(index + 1) == Some('+'),
            })
        }
        '{' => {
            // /^\{(\d+)(?:,(\d*))?\}/
            let mut i = index + 1;
            let d1 = i;
            while at(i).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
            }
            if i == d1 {
                return None;
            }
            let min: f64 = p[d1..i]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(f64::INFINITY);
            let mut max = min;
            if at(i) == Some(',') {
                i += 1;
                let d2 = i;
                while at(i).is_some_and(|c| c.is_ascii_digit()) {
                    i += 1;
                }
                max = if i == d2 {
                    f64::INFINITY
                } else {
                    p[d2..i]
                        .iter()
                        .collect::<String>()
                        .parse()
                        .unwrap_or(f64::INFINITY)
                };
            }
            if at(i) != Some('}') {
                return None;
            }
            let after = i + 1;
            let lazy = at(after) == Some('?');
            Some(Quant {
                end: after + usize::from(lazy),
                repeating: max > 1.0,
                possessive: !lazy && at(after) == Some('+'),
            })
        }
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct Group {
    has_quantifier: bool,
    has_alternation: bool,
}

/// `Ok(())` when Node's check passes; `Err(reason)` otherwise.
pub fn assert_safe_tool_description_regex(
    pattern: &str,
    flags: &str,
    max_len: usize,
) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("pattern must be a non-empty string".to_owned());
    }
    if crate::jscompat_local::utf16_len(pattern) > max_len {
        return Err("pattern too long".to_owned());
    }
    let p: Vec<char> = pattern.chars().collect();
    let at = |i: usize| p.get(i).copied();
    let mut in_class = false;
    let mut class_start: isize = -1;
    let mut escaped = false;
    let mut unbounded_wildcards = 0;
    let mut stack = vec![Group {
        has_quantifier: false,
        has_alternation: false,
    }];
    let mut i = 0usize;
    while i < p.len() {
        let ch = p[i];
        if escaped {
            if !in_class {
                if ('1'..='9').contains(&ch) {
                    return Err("backreference".to_owned());
                }
                if ch == 'k' && at(i + 1) == Some('<') {
                    return Err("named backreference".to_owned());
                }
            }
            escaped = false;
            i += 1;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_class {
            if ch == ']' && (i as isize) > class_start {
                in_class = false;
                class_start = -1;
                if let Some(q) = read_quantifier(&p, i + 1) {
                    if q.possessive {
                        return Err("possessive".to_owned());
                    }
                    if q.repeating {
                        if let Some(top) = stack.last_mut() {
                            top.has_quantifier = true;
                        }
                    }
                    i = q.end;
                    continue;
                }
            }
            i += 1;
            continue;
        }
        match ch {
            '[' => {
                in_class = true;
                class_start = i as isize + 1;
                if at(i + 1) == Some('^') {
                    class_start += 1;
                }
            }
            '(' => {
                if at(i + 1) == Some('?') {
                    let next = at(i + 2);
                    if matches!(next, Some('=' | '!' | '>' | '(')) {
                        return Err("lookaround".to_owned());
                    }
                    if next == Some('<') && matches!(at(i + 3), Some('=' | '!')) {
                        return Err("lookbehind".to_owned());
                    }
                }
                stack.push(Group {
                    has_quantifier: false,
                    has_alternation: false,
                });
            }
            '|' => {
                if let Some(top) = stack.last_mut() {
                    top.has_alternation = true;
                }
            }
            ')' => {
                if stack.len() <= 1 {
                    return Err("unmatched )".to_owned());
                }
                let group = stack.pop().unwrap_or(Group {
                    has_quantifier: false,
                    has_alternation: false,
                });
                if let Some(q) = read_quantifier(&p, i + 1) {
                    if q.possessive {
                        return Err("possessive".to_owned());
                    }
                    if q.repeating && group.has_quantifier {
                        return Err("nested quantifier".to_owned());
                    }
                    if q.repeating && group.has_alternation {
                        return Err("quantified alternation".to_owned());
                    }
                    if let Some(parent) = stack.last_mut() {
                        if q.repeating {
                            parent.has_quantifier = true;
                        }
                        if group.has_quantifier {
                            parent.has_quantifier = true;
                        }
                    }
                    i = q.end;
                    continue;
                }
                if group.has_quantifier {
                    if let Some(parent) = stack.last_mut() {
                        parent.has_quantifier = true;
                    }
                }
            }
            '.' => {
                if let Some(q) = read_quantifier(&p, i + 1) {
                    if q.possessive {
                        return Err("possessive".to_owned());
                    }
                    if q.repeating {
                        if let Some(top) = stack.last_mut() {
                            top.has_quantifier = true;
                        }
                        unbounded_wildcards += 1;
                        if unbounded_wildcards > 1 {
                            return Err("repeated wildcards".to_owned());
                        }
                    }
                    i = q.end;
                    continue;
                }
            }
            _ => {
                if let Some(q) = read_quantifier(&p, i) {
                    if q.possessive {
                        return Err("possessive".to_owned());
                    }
                    if q.repeating {
                        if let Some(top) = stack.last_mut() {
                            top.has_quantifier = true;
                        }
                    }
                    i = q.end;
                    continue;
                }
            }
        }
        i += 1;
    }
    compile_js_regexp(pattern, flags)
}

/// `new RegExp(pattern, flags)` succeeds.
pub fn compile_js_regexp(pattern: &str, flags: &str) -> Result<(), String> {
    let mut f = regress::Flags::default();
    for c in flags.chars() {
        match c {
            'g' | 'y' | 'd' => {}
            'i' => f.icase = true,
            'm' => f.multiline = true,
            's' => f.dot_all = true,
            'u' => f.unicode = true,
            'v' => f.unicode_sets = true,
            _ => return Err(format!("invalid flag {c}")),
        }
    }
    regress::Regex::with_flags(pattern, f)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
