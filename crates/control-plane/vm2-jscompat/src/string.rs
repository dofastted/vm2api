use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

pub type JsString = Vec<u16>;

pub fn w(s: &str) -> JsString {
    s.encode_utf16().collect()
}

pub fn lossy(s: &[u16]) -> String {
    String::from_utf8(utf8(s)).unwrap_or_else(|_| String::from_utf16_lossy(s))
}

pub fn eq_str(a: &[u16], b: &str) -> bool {
    a.iter().copied().eq(b.encode_utf16())
}

pub fn is_js_space(c: u32) -> bool {
    matches!(
        c,
        0x09..=0x0D | 0x20 | 0xA0 | 0x1680 | 0x2000..=0x200A | 0x2028 | 0x2029 | 0x202F | 0x205F | 0x3000 | 0xFEFF
    )
}

pub fn is_line_terminator(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

pub fn trim(s: &[u16]) -> &[u16] {
    trim_end(trim_start(s))
}

pub fn trim_start(s: &[u16]) -> &[u16] {
    let start = s
        .iter()
        .position(|&c| !is_js_space(c as u32))
        .unwrap_or(s.len());
    &s[start..]
}

pub fn trim_end(s: &[u16]) -> &[u16] {
    let end = s
        .iter()
        .rposition(|&c| !is_js_space(c as u32))
        .map_or(0, |i| i + 1);
    &s[..end]
}

pub fn is_blank(s: &[u16]) -> bool {
    s.iter().all(|&c| is_js_space(c as u32))
}

fn rel_index(len: usize, i: i64) -> usize {
    if i < 0 {
        len.saturating_sub(i.unsigned_abs().min(len as u64) as usize)
    } else {
        (i as u64).min(len as u64) as usize
    }
}

pub fn slice(s: &[u16], start: i64, end: Option<i64>) -> &[u16] {
    let len = s.len();
    let from = rel_index(len, start);
    let to = end.map_or(len, |e| rel_index(len, e));
    if from >= to { &s[0..0] } else { &s[from..to] }
}

pub fn slice_tail(s: &[u16], n: usize) -> &[u16] {
    if n == 0 {
        s
    } else {
        &s[s.len().saturating_sub(n)..]
    }
}

pub fn slice_head(s: &[u16], n: usize) -> &[u16] {
    &s[..n.min(s.len())]
}

pub fn index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(hay.len()));
    }
    if needle.len() > hay.len() {
        return None;
    }
    let first = needle[0];
    let last_start = hay.len() - needle.len();
    let mut i = from;
    while i <= last_start {
        if hay[i] == first && hay[i..i + needle.len()] == *needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

pub fn last_index_of(hay: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    let mut i = from.min(hay.len() - needle.len());
    loop {
        if hay[i..i + needle.len()] == *needle {
            return Some(i);
        }
        if i == 0 {
            return None;
        }
        i -= 1;
    }
}

pub fn contains(hay: &[u16], needle: &[u16]) -> bool {
    index_of(hay, needle, 0).is_some()
}

pub fn starts_with(s: &[u16], prefix: &[u16]) -> bool {
    s.len() >= prefix.len() && s[..prefix.len()] == *prefix
}

pub fn ends_with(s: &[u16], suffix: &[u16]) -> bool {
    s.len() >= suffix.len() && s[s.len() - suffix.len()..] == *suffix
}

pub fn join<S: AsRef<[u16]>>(parts: &[S], sep: &[u16]) -> JsString {
    let mut out = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(sep);
        }
        out.extend_from_slice(p.as_ref());
    }
    out
}

pub fn concat(parts: &[&[u16]]) -> JsString {
    let mut out = Vec::with_capacity(parts.iter().map(|p| p.len()).sum());
    for p in parts {
        out.extend_from_slice(p);
    }
    out
}

pub fn split_str<'a>(s: &'a [u16], sep: &[u16]) -> Vec<&'a [u16]> {
    debug_assert!(!sep.is_empty());
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while let Some(at) = index_of(s, sep, i) {
        out.push(&s[start..at]);
        start = at + sep.len();
        i = start;
    }
    out.push(&s[start..]);
    out
}

fn segments(s: &[u16]) -> Vec<(&[u16], Option<u16>)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if (0xD800..=0xDBFF).contains(&c)
            && i + 1 < s.len()
            && (0xDC00..=0xDFFF).contains(&s[i + 1])
        {
            i += 2;
            continue;
        }
        if (0xD800..=0xDFFF).contains(&c) {
            out.push((&s[start..i], Some(c)));
            start = i + 1;
        }
        i += 1;
    }
    out.push((&s[start..], None));
    out
}

fn map_segments(s: &[u16], f: impl Fn(&str) -> String) -> JsString {
    if s.iter().all(|&c| c < 0x80) {
        let ascii: String = s.iter().map(|&c| c as u8 as char).collect();
        return w(&f(&ascii));
    }
    let mut out = Vec::with_capacity(s.len());
    for (seg, lone) in segments(s) {
        let text = String::from_utf16(seg).expect("segment is valid UTF-16");
        out.extend(f(&text).encode_utf16());
        if let Some(c) = lone {
            out.push(c);
        }
    }
    out
}

pub fn to_lower(s: &[u16]) -> JsString {
    if s.iter().all(|&c| c < 0x80) {
        return s
            .iter()
            .map(|&c| if (65..=90).contains(&c) { c + 32 } else { c })
            .collect();
    }
    map_segments(s, |t| t.to_lowercase())
}

pub fn to_upper(s: &[u16]) -> JsString {
    if s.iter().all(|&c| c < 0x80) {
        return s
            .iter()
            .map(|&c| if (97..=122).contains(&c) { c - 32 } else { c })
            .collect();
    }
    map_segments(s, |t| t.to_uppercase())
}

pub fn nfkc(s: &[u16]) -> JsString {
    if s.iter().all(|&c| c < 0x80) {
        return s.to_vec();
    }
    map_segments(s, |t| t.nfkc().collect())
}

pub fn code_points(s: &[u16]) -> Vec<u32> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let c = s[i] as u32;
        if (0xD800..=0xDBFF).contains(&c)
            && i + 1 < s.len()
            && (0xDC00..=0xDFFF).contains(&(s[i + 1] as u32))
        {
            out.push(0x10000 + ((c - 0xD800) << 10) + (s[i + 1] as u32 - 0xDC00));
            i += 2;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

pub fn utf8_into(s: &[u16], out: &mut Vec<u8>) {
    out.reserve(s.len());
    let n = s.len();
    let mut i = 0;
    while i < n {
        let run = s[i..].iter().position(|&c| c >= 0x80).unwrap_or(n - i);
        out.extend(s[i..i + run].iter().map(|&c| c as u8));
        i += run;
        if i >= n {
            break;
        }
        let c = s[i];
        if c < 0x800 {
            out.extend_from_slice(&[0xC0 | (c >> 6) as u8, 0x80 | (c & 0x3F) as u8]);
            i += 1;
        } else if (0xD800..0xDC00).contains(&c) && i + 1 < n && (0xDC00..0xE000).contains(&s[i + 1])
        {
            let cp = 0x10000 + ((u32::from(c) - 0xD800) << 10) + (u32::from(s[i + 1]) - 0xDC00);
            out.extend_from_slice(&[
                0xF0 | (cp >> 18) as u8,
                0x80 | ((cp >> 12) & 0x3F) as u8,
                0x80 | ((cp >> 6) & 0x3F) as u8,
                0x80 | (cp & 0x3F) as u8,
            ]);
            i += 2;
        } else if (0xD800..0xE000).contains(&c) {
            out.extend_from_slice(&[0xEF, 0xBF, 0xBD]);
            i += 1;
        } else {
            out.extend_from_slice(&[
                0xE0 | (c >> 12) as u8,
                0x80 | ((c >> 6) & 0x3F) as u8,
                0x80 | (c & 0x3F) as u8,
            ]);
            i += 1;
        }
    }
}

pub fn utf8(s: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    utf8_into(s, &mut out);
    out
}

pub fn utf8_chunks(s: &[u16], mut sink: impl FnMut(&[u8])) {
    const UNITS: usize = 16 * 1024;
    let mut buf = Vec::with_capacity(UNITS * 3 + 4);
    let mut i = 0;
    while i < s.len() {
        let mut end = (i + UNITS).min(s.len());
        // Keep a high surrogate with its low half (the next chunk would see a lone low half).
        if end < s.len() && (0xD800..0xDC00).contains(&s[end - 1]) {
            end += 1;
        }
        buf.clear();
        utf8_into(&s[i..end], &mut buf);
        sink(&buf);
        i = end;
    }
}

pub fn sha256_units(s: &[u16]) -> [u8; 32] {
    let mut h = Sha256::new();
    utf8_chunks(s, |b| h.update(b));
    h.finalize().into()
}

pub fn sha256_hex(s: &[u16]) -> String {
    hex::encode(sha256_units(s))
}

pub fn collapse_space(s: &[u16]) -> JsString {
    let mut out = Vec::with_capacity(s.len());
    let mut start = 0;
    let mut i = 0;
    while i < s.len() {
        let unit = s[i];
        if !is_js_space(u32::from(unit))
            || (unit == 0x20 && (i + 1 == s.len() || !is_js_space(u32::from(s[i + 1]))))
        {
            i += 1;
            continue;
        }
        out.extend_from_slice(&s[start..i]);
        out.push(0x20);
        i += 1;
        while i < s.len() && is_js_space(u32::from(s[i])) {
            i += 1;
        }
        start = i;
    }
    out.extend_from_slice(&s[start..]);
    out
}

pub fn dedupe(list: Vec<JsString>) -> Vec<JsString> {
    let mut out: Vec<JsString> = Vec::with_capacity(list.len());
    let mut seen = std::collections::HashSet::new();
    for item in list {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

#[test]
fn collapse_space_preserves_utf16_and_js_whitespace_semantics() {
    for unit in 0..=u16::MAX {
        let sample = [32, 32, 65, 32, unit, 32, 66, 0xd800, 9, unit, 10, 32];
        let mut expected = Vec::new();
        for c in sample {
            if !is_js_space(c.into()) {
                expected.push(c);
            } else if expected.last() != Some(&32) {
                expected.push(32);
            }
        }
        assert_eq!(collapse_space(&sample), expected);
    }
}
