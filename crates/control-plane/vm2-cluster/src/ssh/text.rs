//! Output accumulation of `execCollect` (`ssh-link.mjs:446`): a streaming UTF-8 decoder
//! (`StringDecoder('utf8')`) and the prefix / tail caps, measured in UTF-16 code units like
//! JavaScript string lengths.

/// `StringDecoder('utf8')`: bytes in, text out; an incomplete trailing sequence is held back.
#[derive(Default, Debug)]
pub struct Utf8Stream {
    carry: Vec<u8>,
}

impl Utf8Stream {
    pub fn write(&mut self, chunk: &[u8]) -> Vec<u16> {
        let mut buf = std::mem::take(&mut self.carry);
        buf.extend_from_slice(chunk);
        let keep = incomplete_tail(&buf);
        self.carry = buf.split_off(buf.len() - keep);
        String::from_utf8_lossy(&buf).encode_utf16().collect()
    }

    pub fn end(&mut self) -> Vec<u16> {
        let buf = std::mem::take(&mut self.carry);
        String::from_utf8_lossy(&buf).encode_utf16().collect()
    }
}

/// Length of a trailing incomplete (but so far valid) UTF-8 sequence.
fn incomplete_tail(b: &[u8]) -> usize {
    let n = b.len();
    for back in 1..=3.min(n) {
        let c = b[n - back];
        if c & 0xC0 == 0x80 {
            continue;
        }
        let need = if c & 0xE0 == 0xC0 {
            2
        } else if c & 0xF0 == 0xE0 {
            3
        } else if c & 0xF8 == 0xF0 {
            4
        } else {
            return 0;
        };
        return if need > back { back } else { 0 };
    }
    0
}

/// `appendPrefix(cur, text)`: keep the first `max` units.
pub fn append_prefix(cur: &mut Vec<u16>, text: &[u16], max: usize) {
    if cur.len() >= max {
        return;
    }
    let room = max - cur.len();
    cur.extend_from_slice(&text[..text.len().min(room)]);
}

/// `appendTail(cur, text)`: keep the last `max` units.
pub fn append_tail(cur: &mut Vec<u16>, text: &[u16], max: usize) {
    if text.is_empty() {
        return;
    }
    if text.len() >= max {
        *cur = text[text.len() - max..].to_vec();
        return;
    }
    cur.extend_from_slice(text);
    if cur.len() > max {
        let cut = cur.len() - max;
        cur.drain(..cut);
    }
}

/// UTF-16 units → Rust text (lone surrogates become U+FFFD; DIFFERENCES.md S10-02).
pub fn utf16_text(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// JS `s.length`.
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `s.slice(-n)` for `n > 0`.
pub fn js_slice_tail(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().collect();
    if u.len() <= n {
        return s.to_string();
    }
    String::from_utf16_lossy(&u[u.len() - n..])
}

/// JS `s.trim()` (ECMAScript white space + line terminators).
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}
