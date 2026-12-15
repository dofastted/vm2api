//! `splitSqlStatements` from `src/lib/db/pg/sql-compat.mjs:856`: split a migration file on
//! top-level `;`, skipping quotes, `E''` strings, dollar quoting, line and nested block comments.

use crate::jscompat_local::js_trim;

fn is_ident_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '$' || (c as u32) >= 0x80
}

fn is_tag_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || (c as u32) >= 0x80
}

fn is_tag_cont(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || (c as u32) >= 0x80
}

/// `^\$(?:[a-zA-Z_\x80-￿][a-zA-Z0-9_\x80-￿]*)?\$` at `chars[i..]`; returns the tag length.
fn dollar_tag_len(chars: &[char], i: usize) -> Option<usize> {
    if chars.get(i) != Some(&'$') {
        return None;
    }
    let mut j = i + 1;
    if chars.get(j).copied().is_some_and(is_tag_start) {
        j += 1;
        while chars.get(j).copied().is_some_and(is_tag_cont) {
            j += 1;
        }
    }
    if chars.get(j) == Some(&'$') {
        Some(j + 1 - i)
    } else {
        None
    }
}

pub fn split_sql_statements(sql: &str) -> Vec<String> {
    let chars: Vec<char> = sql.chars().collect();
    let n = chars.len();
    let mut statements = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut dollar_tag: Option<Vec<char>> = None;
    let push = |statements: &mut Vec<String>, from: usize, to: usize| {
        let s: String = chars[from..to].iter().collect();
        let t = js_trim(&s);
        if !t.is_empty() {
            statements.push(t.to_string());
        }
    };
    while i < n {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();
        if let Some(tag) = &dollar_tag {
            if chars[i..].starts_with(tag) {
                i += tag.len();
                dollar_tag = None;
                continue;
            }
            i += 1;
            continue;
        }
        if (ch == 'E' || ch == 'e')
            && next == Some('\'')
            && (i == 0 || !is_ident_cont(chars[i - 1]))
        {
            i += 2;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '\'' {
                    if chars.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            let q = ch;
            i += 1;
            while i < n {
                if chars[i] == q {
                    if chars.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '-' && next == Some('-') {
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && next == Some('*') {
            i += 2;
            let mut depth = 1;
            while i < n && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        if ch == '$' {
            if let Some(len) = dollar_tag_len(&chars, i) {
                dollar_tag = Some(chars[i..i + len].to_vec());
                i += len;
                continue;
            }
        }
        if ch == ';' {
            push(&mut statements, start, i);
            start = i + 1;
        }
        i += 1;
    }
    if start < n {
        push(&mut statements, start, n);
    }
    statements
}
