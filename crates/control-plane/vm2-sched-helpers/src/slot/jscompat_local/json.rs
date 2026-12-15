//! JavaScript-compatible JSON values.
//!
//! Every file the Node control plane hands to a slot (vm.json, kernel.json,
//! worker.json, credentials.json, …) is `JSON.stringify(x, null, 2)` output, and
//! the slot side compares bytes, so the Rust control plane has to reproduce the
//! exact ECMAScript behaviour rather than serde_json's:
//!
//! * object key order follows `OrdinaryOwnPropertyKeys`: array-index keys
//!   (`"0"`..`"4294967294"`, canonical form) first in ascending numeric order,
//!   then every other key in insertion order; re-assigning an existing key keeps
//!   its position (`Object.assign` / spread semantics), `delete` shifts;
//! * numbers are IEEE doubles printed with `Number.prototype.toString`
//!   (`1e+21`, `1e-7`, `0.000001`, never `5.0`); non-finite numbers print `null`;
//! * strings escape only `"`, `\`, `\b \f \n \r \t`, other C0 controls as
//!   lowercase `\u00xx`; `/`, DEL, U+2028/2029 and non-ASCII stay literal;
//! * `JSON.parse` keeps the first position and the last value of a duplicate key.
//!
//! Divergence: a lone UTF-16 surrogate escape (`"\ud800"`) cannot live in a Rust
//! `String`; the parser maps it to U+FFFD. Node never writes one into slot files.

use std::fmt::Write as _;

/// A parsed or constructed JSON value with JS semantics.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum JsValue {
    #[default]
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<JsValue>),
    Object(JsObject),
}

/// Ordered property bag with ECMAScript enumeration order.
#[derive(Clone, Debug, Default)]
pub struct JsObject {
    entries: Vec<(String, JsValue)>,
}

impl PartialEq for JsObject {
    fn eq(&self, other: &Self) -> bool {
        let a: Vec<_> = self.iter().collect();
        let b: Vec<_> = other.iter().collect();
        a == b
    }
}

/// `true` when `key` is an ECMAScript array index (canonical numeric string < 2^32-1).
pub fn is_array_index(key: &str) -> Option<u32> {
    let bytes = key.as_bytes();
    if bytes.is_empty() || bytes.len() > 10 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    let n: u64 = key.parse().ok()?;
    if n <= 4_294_967_294 {
        Some(n as u32)
    } else {
        None
    }
}

impl JsObject {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut JsValue> {
        self.entries
            .iter_mut()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.iter().any(|(k, _)| k == key)
    }

    /// `obj[key] = value`: replace in place, otherwise append.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<JsValue>) {
        let key = key.into();
        let value = value.into();
        if let Some(slot) = self.get_mut(&key) {
            *slot = value;
        } else {
            self.entries.push((key, value));
        }
    }

    /// Builder form of [`JsObject::set`].
    pub fn with(mut self, key: impl Into<String>, value: impl Into<JsValue>) -> Self {
        self.set(key, value);
        self
    }

    /// `delete obj[key]` (order of the remaining keys is kept).
    pub fn remove(&mut self, key: &str) -> Option<JsValue> {
        let idx = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(idx).1)
    }

    /// `Object.assign(this, other)`.
    pub fn assign(&mut self, other: &JsObject) {
        for (k, v) in other.iter() {
            self.set(k.to_string(), v.clone());
        }
    }

    /// Properties in ECMAScript enumeration order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsValue)> {
        let mut index_keys: Vec<(u32, usize)> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, (k, _))| is_array_index(k).map(|n| (n, i)))
            .collect();
        index_keys.sort_unstable();
        let order: Vec<usize> = index_keys
            .into_iter()
            .map(|(_, i)| i)
            .chain(
                self.entries
                    .iter()
                    .enumerate()
                    .filter(|(_, (k, _))| is_array_index(k).is_none())
                    .map(|(i, _)| i),
            )
            .collect();
        order
            .into_iter()
            .map(move |i| (self.entries[i].0.as_str(), &self.entries[i].1))
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.iter().map(|(k, _)| k)
    }
}

impl JsValue {
    pub fn object() -> Self {
        JsValue::Object(JsObject::new())
    }

    pub fn as_object(&self) -> Option<&JsObject> {
        match self {
            JsValue::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_object_mut(&mut self) -> Option<&mut JsObject> {
        match self {
            JsValue::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            JsValue::Number(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<JsValue>> {
        match self {
            JsValue::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, JsValue::Null)
    }

    /// `obj?.key` on any value (non-objects yield `None`).
    pub fn get(&self, key: &str) -> Option<&JsValue> {
        self.as_object().and_then(|o| o.get(key))
    }

    /// JS truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            JsValue::Null => false,
            JsValue::Bool(b) => *b,
            JsValue::Number(n) => *n != 0.0 && !n.is_nan(),
            JsValue::String(s) => !s.is_empty(),
            JsValue::Array(_) | JsValue::Object(_) => true,
        }
    }

    /// `String(value)` for the primitive cases the control plane relies on.
    pub fn to_js_string(&self) -> String {
        match self {
            JsValue::Null => "null".into(),
            JsValue::Bool(b) => b.to_string(),
            JsValue::Number(n) => js_number_to_string(*n),
            JsValue::String(s) => s.clone(),
            JsValue::Array(items) => items
                .iter()
                .map(|v| match v {
                    JsValue::Null => String::new(),
                    other => other.to_js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
            JsValue::Object(_) => "[object Object]".into(),
        }
    }
}

impl From<bool> for JsValue {
    fn from(v: bool) -> Self {
        JsValue::Bool(v)
    }
}
impl From<f64> for JsValue {
    fn from(v: f64) -> Self {
        JsValue::Number(v)
    }
}
impl From<i64> for JsValue {
    fn from(v: i64) -> Self {
        JsValue::Number(v as f64)
    }
}
impl From<u64> for JsValue {
    fn from(v: u64) -> Self {
        JsValue::Number(v as f64)
    }
}
impl From<u32> for JsValue {
    fn from(v: u32) -> Self {
        JsValue::Number(f64::from(v))
    }
}
impl From<i32> for JsValue {
    fn from(v: i32) -> Self {
        JsValue::Number(f64::from(v))
    }
}
impl From<&str> for JsValue {
    fn from(v: &str) -> Self {
        JsValue::String(v.to_string())
    }
}
impl From<String> for JsValue {
    fn from(v: String) -> Self {
        JsValue::String(v)
    }
}
impl From<JsObject> for JsValue {
    fn from(v: JsObject) -> Self {
        JsValue::Object(v)
    }
}
impl From<Vec<JsValue>> for JsValue {
    fn from(v: Vec<JsValue>) -> Self {
        JsValue::Array(v)
    }
}
impl<T: Into<JsValue>> From<Option<T>> for JsValue {
    fn from(v: Option<T>) -> Self {
        v.map_or(JsValue::Null, Into::into)
    }
}

// ---------------------------------------------------------------------------
// Number formatting

/// `Number.prototype.toString()` (radix 10) for a finite or non-finite double.
pub fn js_number_to_string(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x == 0.0 {
        return "0".into();
    }
    if x.is_infinite() {
        return if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        };
    }
    if x < 0.0 {
        return format!("-{}", js_number_to_string(-x));
    }
    // Rust's `{:e}` gives the shortest round-trip digit count k. When two k-digit
    // strings are equally close to x, V8 (bignum-dtoa) rounds the last digit to
    // even while Rust's shortest mode may not; the exact k-digit rounding
    // (`{:.*e}`, Dragon4 with ties-to-even) is V8's pick whenever it still
    // round-trips, which it does except at asymmetric power-of-two boundaries.
    let shortest = format!("{x:e}");
    let k_digits = shortest
        .split_once('e')
        .map_or(1, |(m, _)| m.chars().filter(char::is_ascii_digit).count());
    let exact = format!("{:.*e}", k_digits.saturating_sub(1), x);
    let sci = if exact.parse::<f64>() == Ok(x) {
        exact
    } else {
        shortest
    };
    let (mantissa, exp) = sci
        .split_once('e')
        .expect("LowerExp always has an exponent");
    let exp: i32 = exp.parse().expect("exponent is an integer");
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = if digits.len() > 1 {
        digits.trim_end_matches('0').to_string()
    } else {
        digits
    };
    let k = digits.len() as i32;
    let n = exp + 1;
    if k <= n && n <= 21 {
        let mut s = digits;
        s.extend(std::iter::repeat_n('0', (n - k) as usize));
        s
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{}", "0".repeat((-n) as usize), digits)
    } else {
        let e = n - 1;
        let sign = if e < 0 { '-' } else { '+' };
        if k == 1 {
            format!("{digits}e{sign}{}", e.abs())
        } else {
            format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], e.abs())
        }
    }
}

/// `Number(string)` (ToNumber on a string): trims JS whitespace, `""` is 0,
/// accepts decimal, `0x`/`0o`/`0b` and `Infinity`; anything else is NaN.
pub fn js_string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_whitespace);
    if t.is_empty() {
        return 0.0;
    }
    let lower = t.to_ascii_lowercase();
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.is_empty() || !rest.chars().all(|c| c.is_digit(radix)) {
                return f64::NAN;
            }
            let mut v = 0f64;
            for c in rest.chars() {
                v = v * f64::from(radix) + f64::from(c.to_digit(radix).unwrap_or(0));
            }
            return v;
        }
    }
    match t {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    // StrDecimalLiteral: digits [. digits] [e[+-]digits] or .digits
    let valid = {
        let b = body.as_bytes();
        let mut i = 0;
        let mut int_digits = 0;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            int_digits += 1;
        }
        let mut frac_digits = 0;
        if i < b.len() && b[i] == b'.' {
            i += 1;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
                frac_digits += 1;
            }
        }
        let mut ok = int_digits + frac_digits > 0;
        if ok && i < b.len() && (b[i] == b'e' || b[i] == b'E') {
            i += 1;
            if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                i += 1;
            }
            let start = i;
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            ok = i > start;
        }
        ok && i == b.len()
    };
    if !valid {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// ECMAScript WhiteSpace + LineTerminator (what `String.prototype.trim` strips).
pub fn is_js_whitespace(c: char) -> bool {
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

/// `String.prototype.trim`.
pub fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

// ---------------------------------------------------------------------------
// Serialization

fn quote_into(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_value(out: &mut String, v: &JsValue, gap: &str, indent: &mut String) {
    match v {
        JsValue::Null => out.push_str("null"),
        JsValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsValue::Number(n) => {
            if n.is_finite() {
                out.push_str(&js_number_to_string(*n));
            } else {
                out.push_str("null");
            }
        }
        JsValue::String(s) => quote_into(out, s),
        JsValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            let stepback = indent.clone();
            indent.push_str(gap);
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !gap.is_empty() {
                    out.push('\n');
                    out.push_str(indent);
                }
                write_value(out, item, gap, indent);
            }
            if !gap.is_empty() {
                out.push('\n');
                out.push_str(&stepback);
            }
            out.push(']');
            indent.truncate(stepback.len());
        }
        JsValue::Object(obj) => {
            if obj.is_empty() {
                out.push_str("{}");
                return;
            }
            let stepback = indent.clone();
            indent.push_str(gap);
            out.push('{');
            for (i, (k, item)) in obj.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !gap.is_empty() {
                    out.push('\n');
                    out.push_str(indent);
                }
                quote_into(out, k);
                out.push(':');
                if !gap.is_empty() {
                    out.push(' ');
                }
                write_value(out, item, gap, indent);
            }
            if !gap.is_empty() {
                out.push('\n');
                out.push_str(&stepback);
            }
            out.push('}');
            indent.truncate(stepback.len());
        }
    }
}

/// `JSON.stringify(v, null, 2)`.
pub fn stringify_pretty(v: &JsValue) -> String {
    let mut out = String::new();
    write_value(&mut out, v, "  ", &mut String::new());
    out
}

/// `JSON.stringify(v)`.
pub fn stringify(v: &JsValue) -> String {
    let mut out = String::new();
    write_value(&mut out, v, "", &mut String::new());
    out
}

// ---------------------------------------------------------------------------
// Parsing

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("JSON parse error at byte {pos}: {msg}")]
pub struct ParseError {
    pub pos: usize,
    pub msg: &'static str,
}

const MAX_DEPTH: usize = 512;

struct Parser<'a> {
    b: &'a [u8],
    s: &'a str,
    i: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn err<T>(&self, msg: &'static str) -> Result<T, ParseError> {
        Err(ParseError { pos: self.i, msg })
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn value(&mut self) -> Result<JsValue, ParseError> {
        self.ws();
        let Some(&c) = self.b.get(self.i) else {
            return self.err("unexpected end");
        };
        match c {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => Ok(JsValue::String(self.string()?)),
            b't' => self.literal("true", JsValue::Bool(true)),
            b'f' => self.literal("false", JsValue::Bool(false)),
            b'n' => self.literal("null", JsValue::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => self.err("unexpected character"),
        }
    }

    fn literal(&mut self, word: &'static str, v: JsValue) -> Result<JsValue, ParseError> {
        if self.s[self.i..].starts_with(word) {
            self.i += word.len();
            Ok(v)
        } else {
            self.err("invalid literal")
        }
    }

    fn number(&mut self) -> Result<JsValue, ParseError> {
        let start = self.i;
        if self.b[self.i] == b'-' {
            self.i += 1;
        }
        match self.b.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                    self.i += 1;
                }
            }
            _ => return self.err("invalid number"),
        }
        if self.b.get(self.i) == Some(&b'.') {
            self.i += 1;
            if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                return self.err("invalid fraction");
            }
            while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        if matches!(self.b.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.b.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                return self.err("invalid exponent");
            }
            while matches!(self.b.get(self.i), Some(b'0'..=b'9')) {
                self.i += 1;
            }
        }
        let text = &self.s[start..self.i];
        // str::parse is correctly rounded, like JSON.parse.
        Ok(JsValue::Number(text.parse::<f64>().unwrap_or(f64::NAN)))
    }

    fn hex4(&mut self) -> Result<u32, ParseError> {
        let Some(h) = self.s.get(self.i..self.i + 4) else {
            return self.err("short unicode escape");
        };
        let v = u32::from_str_radix(h, 16).or_else(|_| self.err("bad unicode escape"))?;
        if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return self.err("bad unicode escape");
        }
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, ParseError> {
        self.i += 1; // opening quote
        let mut out = String::new();
        loop {
            let start = self.i;
            while self.i < self.b.len()
                && self.b[self.i] != b'"'
                && self.b[self.i] != b'\\'
                && self.b[self.i] >= 0x20
            {
                self.i += 1;
            }
            out.push_str(&self.s[start..self.i]);
            match self.b.get(self.i) {
                None => return self.err("unterminated string"),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    let Some(&e) = self.b.get(self.i) else {
                        return self.err("unterminated escape");
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi) {
                                let save = self.i;
                                if self.s[self.i..].starts_with("\\u") {
                                    self.i += 2;
                                    let lo = self.hex4()?;
                                    if (0xDC00..0xE000).contains(&lo) {
                                        let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                        continue;
                                    }
                                    self.i = save;
                                }
                                out.push('\u{FFFD}');
                            } else if (0xDC00..0xE000).contains(&hi) {
                                out.push('\u{FFFD}');
                            } else {
                                out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                            }
                        }
                        _ => return self.err("invalid escape"),
                    }
                }
                Some(_) => return self.err("control character in string"),
            }
        }
    }

    fn array(&mut self) -> Result<JsValue, ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err("nesting too deep");
        }
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.b.get(self.i) == Some(&b']') {
            self.i += 1;
            self.depth -= 1;
            return Ok(JsValue::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Ok(JsValue::Array(items));
                }
                _ => return self.err("expected , or ]"),
            }
        }
    }

    fn object(&mut self) -> Result<JsValue, ParseError> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return self.err("nesting too deep");
        }
        self.i += 1;
        let mut obj = JsObject::new();
        self.ws();
        if self.b.get(self.i) == Some(&b'}') {
            self.i += 1;
            self.depth -= 1;
            return Ok(JsValue::Object(obj));
        }
        loop {
            self.ws();
            if self.b.get(self.i) != Some(&b'"') {
                return self.err("expected key");
            }
            let key = self.string()?;
            self.ws();
            if self.b.get(self.i) != Some(&b':') {
                return self.err("expected :");
            }
            self.i += 1;
            let v = self.value()?;
            obj.set(key, v);
            self.ws();
            match self.b.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Ok(JsValue::Object(obj));
                }
                _ => return self.err("expected , or }"),
            }
        }
    }
}

/// `JSON.parse(text)`.
pub fn parse(text: &str) -> Result<JsValue, ParseError> {
    let mut p = Parser {
        b: text.as_bytes(),
        s: text,
        i: 0,
        depth: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.i != p.b.len() {
        return p.err("trailing characters");
    }
    Ok(v)
}

/// Build a [`JsObject`] literal: `js_obj! { "a" => 1, "b" => "x" }`.
#[macro_export]
macro_rules! js_obj {
    () => { $crate::slot::jscompat_local::json::JsObject::new() };
    ($($k:expr => $v:expr),+ $(,)?) => {{
        let mut o = $crate::slot::jscompat_local::json::JsObject::new();
        $( o.set($k, $v); )+
        o
    }};
}
