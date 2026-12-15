//! JS string helpers: the `trim()` whitespace set and UTF-16 lengths/prefixes.

/// JS `WhiteSpace` + `LineTerminator` (what `String.prototype.trim` and `\s` remove).
/// Differs from `char::is_whitespace`: includes U+FEFF, excludes U+0085 and U+180E.
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `s.trim()`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// `s.length` (UTF-16 code units).
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `s.slice(0, n)`. A cut through a surrogate pair would leave a lone high surrogate in JS; a Rust
/// `String` cannot hold one, so the pair is dropped whole (see DIFFERENCES.md).
pub fn utf16_prefix(s: &str, n: usize) -> &str {
    let mut units = 0usize;
    for (i, c) in s.char_indices() {
        let w = c.len_utf16();
        if units + w > n {
            return &s[..i];
        }
        units += w;
    }
    s
}

/// `s.toLowerCase()` (full Unicode mapping, final sigma included in both).
pub fn js_lower(s: &str) -> String {
    s.to_lowercase()
}
