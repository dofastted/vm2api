//! V8's `JSON.parse` error message for a body that is not JSON (node-fetch puts it in
//! `invalid json response body at <url> reason: <message>`, which the geo lookup stores as
//! `geo_bad_payload:<first 120 characters>`).
//!
//! Covered exactly: empty input, a wrong first token (HTML / text pages — the common case),
//! trailing data after a complete value. Other syntax errors inside a JSON-looking body report
//! `Unexpected token` at serde's error position (only reachable past the 120-character cut for the
//! default endpoint; display text only, never health).

/// `Unexpected token 'c', "<context>" is not valid JSON` context rule (V8 JsonParser): the whole
/// source up to 20 characters, else 10 characters either side of the position with `...`.
fn context(src: &[u16], pos: usize) -> String {
    let s = |a: usize, b: usize| String::from_utf16_lossy(&src[a..b]);
    if src.len() <= 20 {
        return format!("\"{}\"", s(0, src.len()));
    }
    let start = pos.saturating_sub(10);
    let end = (pos + 10).min(src.len());
    format!(
        "{}\"{}\"{}",
        if start > 0 { "..." } else { "" },
        s(start, end),
        if end < src.len() { "..." } else { "" }
    )
}

fn is_ws(c: u16) -> bool {
    matches!(c, 0x20 | 0x09 | 0x0a | 0x0d)
}

fn line_col(src: &[u16], pos: usize) -> (usize, usize) {
    let mut line = 1;
    let mut col = 1;
    for &c in &src[..pos.min(src.len())] {
        if c == 0x0a {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn token_at(src: &[u16], pos: usize) -> String {
    let c = src[pos];
    if (0xd800..0xdc00).contains(&c) && pos + 1 < src.len() {
        String::from_utf16_lossy(&src[pos..pos + 2])
    } else {
        String::from_utf16_lossy(&src[pos..pos + 1])
    }
}

/// The message `JSON.parse(text)` throws (`text` must not be valid JSON).
pub fn v8_json_parse_error(text: &str) -> String {
    let src: Vec<u16> = text.encode_utf16().collect();
    let Some(first) = src.iter().position(|c| !is_ws(*c)) else {
        return "Unexpected end of JSON input".into();
    };
    let starts_value = matches!(src[first], 0x7b | 0x5b | 0x22 | 0x2d | 0x74 | 0x66 | 0x6e)
        || (0x30..=0x39).contains(&src[first]);
    if !starts_value {
        return format!(
            "Unexpected token '{}', {} is not valid JSON",
            token_at(&src, first),
            context(&src, first)
        );
    }
    // A complete value followed by something else.
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde_json::Value>();
    match stream.next() {
        Some(Ok(_)) => {
            let byte_end = stream.byte_offset();
            let mut pos = text[..byte_end].encode_utf16().count();
            while pos < src.len() && is_ws(src[pos]) {
                pos += 1;
            }
            if pos >= src.len() {
                return "Unexpected end of JSON input".into();
            }
            let (l, c) = line_col(&src, pos);
            format!(
                "Unexpected non-whitespace character after JSON at position {pos} (line {l} column {c})"
            )
        }
        Some(Err(e)) if e.is_eof() => "Unexpected end of JSON input".into(),
        Some(Err(e)) => {
            // serde: 1-based line / column (bytes); map back to a UTF-16 position.
            let mut byte = 0usize;
            for (i, l) in text.split('\n').enumerate() {
                if i + 1 == e.line() {
                    byte += e.column().saturating_sub(1).min(l.len());
                    break;
                }
                byte += l.len() + 1;
            }
            let byte = byte.min(text.len());
            let mut pos = text[..floor_char(text, byte)].encode_utf16().count();
            if pos >= src.len() {
                pos = src.len() - 1;
            }
            format!(
                "Unexpected token '{}', {} is not valid JSON",
                token_at(&src, pos),
                context(&src, pos)
            )
        }
        None => "Unexpected end of JSON input".into(),
    }
}

fn floor_char(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}
