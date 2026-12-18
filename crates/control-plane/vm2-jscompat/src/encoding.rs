//! Node `Buffer` text encodings used by the review code.

/// `Buffer.from(text, 'base64')`: Node's forgiving decoder. Each UTF-16 unit is read as its low
/// byte (`static_cast<uint8_t>`, so U+4E2D '中' reads as '-' and U+202F as '/'); bytes outside the
/// base64 and base64url alphabets are skipped, decoding stops at the first `=`, a final group of
/// 2 or 3 characters yields 1 or 2 bytes (spare bits ignored), a single trailing one is dropped.
pub fn base64_decode_lenient(text: &[u16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let mut acc: u32 = 0;
    let mut n = 0;
    for &unit in text {
        let c = unit & 0xFF;
        let v = match c {
            0x41..=0x5A => c - 0x41,
            0x61..=0x7A => c - 0x61 + 26,
            0x30..=0x39 => c - 0x30 + 52,
            0x2B | 0x2D => 62,
            0x2F | 0x5F => 63,
            0x3D => break,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
        }
    }
    match n {
        2 => out.push((acc >> 4) as u8),
        3 => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]),
        _ => {}
    }
    out
}

/// `Buffer.from(bytes).toString('base64')` (standard alphabet, padded).
pub fn base64_encode(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let v = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(A[(v >> 18) as usize & 63] as char);
        out.push(A[(v >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(v >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[v as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// UTF-8 bytes → JS string when they are valid UTF-8 (what a fatal `TextDecoder` accepts, and
/// what `buf.toString('utf8')` round-trips); `strip_bom` drops one leading U+FEFF as
/// `TextDecoder` does by default (`Buffer#toString` keeps it).
pub fn utf8_decode_strict(bytes: &[u8], strip_bom: bool) -> Option<Vec<u16>> {
    let text = std::str::from_utf8(bytes).ok()?;
    let text = if strip_bom {
        text.strip_prefix('\u{FEFF}').unwrap_or(text)
    } else {
        text
    };
    Some(text.encode_utf16().collect())
}
