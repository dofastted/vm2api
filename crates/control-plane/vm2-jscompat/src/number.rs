//! `Number.prototype.toString()` (radix 10), the formatting `String(n)`, template literals and
//! `JSON.stringify` use. Digits come from Rust's shortest round-trip formatter (the same digit
//! string the ECMAScript algorithm selects); the layout rules are ECMA-262 Number::toString.

/// `Number.prototype.toString()` (radix 10), via `ryu-js` (ECMA-262 Number::toString).
pub fn number_to_string(x: f64) -> String {
    if x == 0.0 {
        return "0".into();
    }
    let mut buf = ryu_js::Buffer::new();
    buf.format(x).to_string()
}

/// ECMAScript `StringToNumber` (what `Number(str)` does): JS whitespace trimmed, `""` is 0,
/// `0x`/`0o`/`0b` integers, `Infinity` with an optional sign, decimal literals; anything else NaN.
pub fn string_to_number(s: &[u16]) -> f64 {
    let t = crate::string::trim(s);
    if t.is_empty() {
        return 0.0;
    }
    if t.iter().any(|&c| c >= 0x80) {
        return f64::NAN;
    }
    let text: String = t.iter().map(|&c| c as u8 as char).collect();
    let radix = |prefix: &str, radix: u32| -> Option<f64> {
        let digits = text
            .strip_prefix(prefix)
            .or_else(|| text.strip_prefix(&prefix.to_uppercase()))?;
        if digits.is_empty() {
            return Some(f64::NAN);
        }
        let mut v = 0f64;
        for ch in digits.chars() {
            let Some(d) = ch.to_digit(radix) else {
                return Some(f64::NAN);
            };
            v = v * radix as f64 + d as f64;
        }
        Some(v)
    };
    if let Some(v) = radix("0x", 16)
        .or_else(|| radix("0o", 8))
        .or_else(|| radix("0b", 2))
    {
        return v;
    }
    match text.as_str() {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    // StrDecimalLiteral: [+-]? (digits [. digits?] | . digits) ([eE][+-]? digits)?
    let b = text.as_bytes();
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let int_start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    let mut digits = i - int_start;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        digits += i - frac_start;
    }
    if digits == 0 {
        return f64::NAN;
    }
    if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return f64::NAN;
        }
    }
    if i != b.len() {
        return f64::NAN;
    }
    text.parse::<f64>().unwrap_or(f64::NAN)
}

/// `ToUint32` (`x >>> 0`).
pub fn to_uint32(x: f64) -> u32 {
    if !x.is_finite() {
        return 0;
    }
    let m = x.trunc() % 4_294_967_296.0;
    (if m < 0.0 { m + 4_294_967_296.0 } else { m }) as u32
}

/// `Number.prototype.toString(radix)` for non-negative integers (e.g. `n.toString(36)`).
pub fn uint_to_radix(mut n: u64, radix: u32) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % radix as u64) as usize]);
        n /= radix as u64;
    }
    out.reverse();
    String::from_utf8(out).expect("ascii digits")
}
