//! JSON values with JavaScript semantics: `JSON.parse` / `JSON.stringify` byte-for-byte as V8.
//!
//! - strings are UTF-16 (`\ud800` escapes survive; `JSON.stringify` writes lone surrogates as
//!   lowercase `\udXXX`, everything else from U+0020 up raw);
//! - objects keep JS own-property order: array-index keys ascending first, then the other keys in
//!   insertion order; a duplicate key in `JSON.parse` keeps its first position and the last value;
//! - numbers are `f64`, printed with `Number.prototype.toString`.

use crate::number::number_to_string;
use crate::string::{JsString, w};

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(JsString),
    Array(Vec<Value>),
    Object(Object),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Object {
    entries: Vec<(JsString, Value)>,
}

/// Canonical array index (`"0"`, `"17"`, ≤ 2^32 − 2): JS orders these keys first, ascending.
fn array_index(key: &[u16]) -> Option<u32> {
    if key.is_empty() || key.len() > 10 {
        return None;
    }
    if key.len() > 1 && key[0] == b'0' as u16 {
        return None;
    }
    let mut n: u64 = 0;
    for &c in key {
        if !(48..=57).contains(&c) {
            return None;
        }
        n = n * 10 + (c - 48) as u64;
    }
    if n <= 0xFFFF_FFFE {
        Some(n as u32)
    } else {
        None
    }
}

impl Object {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&JsString, &Value)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    fn position(&self, key: &[u16]) -> Option<usize> {
        self.entries.iter().position(|(k, _)| k.as_slice() == key)
    }

    pub fn get_units(&self, key: &[u16]) -> Option<&Value> {
        self.position(key).map(|i| &self.entries[i].1)
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.entries
            .iter()
            .find(|(k, _)| crate::string::eq_str(k, key))
            .map(|(_, v)| v)
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut Value> {
        self.entries
            .iter_mut()
            .find(|(k, _)| crate::string::eq_str(k, key))
            .map(|(_, v)| v)
    }

    pub fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// `obj[key] = value`: replaces in place, or inserts at the JS property-order position.
    pub fn set_units(&mut self, key: JsString, value: Value) {
        if let Some(i) = self.position(&key) {
            self.entries[i].1 = value;
            return;
        }
        if let Some(idx) = array_index(&key) {
            let at = self
                .entries
                .iter()
                .position(|(k, _)| array_index(k).is_none_or(|other| other > idx))
                .unwrap_or(self.entries.len());
            self.entries.insert(at, (key, value));
        } else {
            self.entries.push((key, value));
        }
    }

    pub fn set(&mut self, key: &str, value: Value) {
        self.set_units(w(key), value);
    }

    /// `delete obj[key]`.
    pub fn remove(&mut self, key: &str) -> Option<Value> {
        let i = self
            .entries
            .iter()
            .position(|(k, _)| crate::string::eq_str(k, key))?;
        Some(self.entries.remove(i).1)
    }
}

impl Value {
    pub fn str(s: &str) -> Value {
        Value::String(w(s))
    }

    pub fn as_str(&self) -> Option<&[u16]> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<Value>> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&Object> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }

    pub fn is_nullish(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// JS truthiness.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Null => false,
            Value::Bool(b) => *b,
            Value::Number(n) => *n != 0.0 && !n.is_nan(),
            Value::String(s) => !s.is_empty(),
            Value::Array(_) | Value::Object(_) => true,
        }
    }

    /// `value && typeof value === 'object'` (arrays included, null excluded).
    pub fn is_object_like(&self) -> bool {
        matches!(self, Value::Array(_) | Value::Object(_))
    }

    /// Property read `value?.[key]` (only plain objects have named properties here; `length`
    /// and indices on arrays/strings are not used through this helper).
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Object(o) => o.get(key),
            _ => None,
        }
    }

    /// `typeof value[key] === 'string'`.
    pub fn get_str(&self, key: &str) -> Option<&[u16]> {
        self.get(key).and_then(Value::as_str)
    }

    pub fn get_array(&self, key: &str) -> Option<&Vec<Value>> {
        self.get(key).and_then(Value::as_array)
    }

    /// `value[key] != null` (present and not null).
    pub fn has_value(&self, key: &str) -> bool {
        self.get(key).is_some_and(|v| !v.is_nullish())
    }
}

// ---------------------------------------------------------------------------------------------
// ToString / Number::toString

/// JS `ToString(value)` for JSON values (`String(v)`, template literals, `Array.prototype.join`
/// elements). `null` gives `"null"`; inside `join` callers map null to `""` themselves.
pub fn to_js_string(v: &Value) -> JsString {
    match v {
        Value::Null => w("null"),
        Value::Bool(b) => w(if *b { "true" } else { "false" }),
        Value::Number(n) => w(&number_to_string(*n)),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let parts: Vec<JsString> = items
                .iter()
                .map(|i| {
                    if i.is_nullish() {
                        Vec::new()
                    } else {
                        to_js_string(i)
                    }
                })
                .collect();
            crate::string::join(&parts, &[b',' as u16])
        }
        Value::Object(_) => w("[object Object]"),
    }
}

/// JS `ToNumber` of a JSON value (`Number(v)`): null 0, booleans 0/1, strings by
/// `StringToNumber`, arrays through `join` (`[]` 0, `[5]` 5), objects NaN.
pub fn to_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::Number(n) => *n,
        Value::String(s) => crate::number::string_to_number(s),
        Value::Array(_) => crate::number::string_to_number(&to_js_string(v)),
        Value::Object(_) => f64::NAN,
    }
}

// ---------------------------------------------------------------------------------------------
// stringify

fn hex4(out: &mut JsString, c: u16) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.extend_from_slice(&[b'\\' as u16, b'u' as u16]);
    for shift in [12, 8, 4, 0] {
        out.push(HEX[((c >> shift) & 0xF) as usize] as u16);
    }
}

/// Units `JSON.stringify` copies unchanged (no escape, not a surrogate).
#[inline(always)]
fn plain_unit(c: u16) -> bool {
    c >= 0x20 && c != 0x22 && c != 0x5C && !(0xD800..=0xDFFF).contains(&c)
}

/// JSON-quote a string exactly like `JSON.stringify(s)` (well-formed variant, ES2019+).
pub fn quote_into(out: &mut JsString, s: &[u16]) {
    out.push(b'"' as u16);
    out.reserve(s.len() + 1);
    let n = s.len();
    let mut i = 0;
    while i < n {
        // Copy the run of plain units in one go.
        let run = s[i..].iter().position(|&c| !plain_unit(c)).unwrap_or(n - i);
        out.extend_from_slice(&s[i..i + run]);
        i += run;
        if i >= n {
            break;
        }
        let c = s[i];
        match c {
            0x22 => out.extend_from_slice(&[b'\\' as u16, b'"' as u16]),
            0x5C => out.extend_from_slice(&[b'\\' as u16, b'\\' as u16]),
            0x08 => out.extend_from_slice(&[b'\\' as u16, b'b' as u16]),
            0x09 => out.extend_from_slice(&[b'\\' as u16, b't' as u16]),
            0x0A => out.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
            0x0C => out.extend_from_slice(&[b'\\' as u16, b'f' as u16]),
            0x0D => out.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
            0..=0x1F => hex4(out, c),
            0xD800..=0xDBFF => {
                if i + 1 < n && (0xDC00..=0xDFFF).contains(&s[i + 1]) {
                    out.push(c);
                } else {
                    hex4(out, c);
                }
            }
            0xDC00..=0xDFFF => {
                if i > 0 && (0xD800..=0xDBFF).contains(&s[i - 1]) {
                    out.push(c);
                } else {
                    hex4(out, c);
                }
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out.push(b'"' as u16);
}

pub fn quote(s: &[u16]) -> JsString {
    let mut out = Vec::with_capacity(s.len() + 2);
    quote_into(&mut out, s);
    out
}

/// JSON-escaped width of one UTF-16 unit (policy-document.mjs `unitCost`).
pub fn unit_cost(s: &[u16], i: usize) -> usize {
    let c = s[i];
    match c {
        0x22 | 0x5C | 0x08 | 0x09 | 0x0A | 0x0C | 0x0D => 2,
        0..=0x1F => 6,
        0xD800..=0xDBFF => {
            if i + 1 < s.len() && (0xDC00..=0xDFFF).contains(&s[i + 1]) {
                1
            } else {
                6
            }
        }
        0xDC00..=0xDFFF => {
            if i > 0 && (0xD800..=0xDBFF).contains(&s[i - 1]) {
                1
            } else {
                6
            }
        }
        _ => 1,
    }
}

/// `JSON.stringify(s).length` without building the string.
pub fn json_string_len(s: &[u16]) -> usize {
    let mut len = 2 + s.len();
    for i in 0..s.len() {
        if !plain_unit(s[i]) {
            len += unit_cost(s, i) - 1;
        }
    }
    len
}

pub fn stringify_into(out: &mut JsString, v: &Value) {
    match v {
        Value::Null => out.extend("null".encode_utf16()),
        Value::Bool(b) => out.extend(if *b { "true" } else { "false" }.encode_utf16()),
        Value::Number(n) => {
            if n.is_finite() {
                out.extend(number_to_string(*n).encode_utf16())
            } else {
                out.extend("null".encode_utf16())
            }
        }
        Value::String(s) => quote_into(out, s),
        Value::Array(items) => {
            out.push(b'[' as u16);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',' as u16);
                }
                stringify_into(out, item);
            }
            out.push(b']' as u16);
        }
        Value::Object(o) => {
            out.push(b'{' as u16);
            for (i, (k, item)) in o.entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',' as u16);
                }
                quote_into(out, k);
                out.push(b':' as u16);
                stringify_into(out, item);
            }
            out.push(b'}' as u16);
        }
    }
}

/// `JSON.stringify(value)`.
pub fn stringify(v: &Value) -> JsString {
    let mut out = Vec::new();
    stringify_into(&mut out, v);
    out
}

/// `JSON.stringify(value, null, indent)`: `indent` is the gap string (a number `n` in JS means
/// `min(n, 10)` spaces; a string gap is cut to 10 units — pass it already cut).
pub fn stringify_pretty(v: &Value, indent: &str) -> JsString {
    let gap: Vec<u16> = indent.encode_utf16().take(10).collect();
    let mut out = Vec::new();
    if gap.is_empty() {
        stringify_into(&mut out, v);
    } else {
        pretty_into(&mut out, v, &gap, 0);
    }
    out
}

fn newline_indent(out: &mut JsString, gap: &[u16], level: usize) {
    out.push(b'\n' as u16);
    for _ in 0..level {
        out.extend_from_slice(gap);
    }
}

fn pretty_into(out: &mut JsString, v: &Value, gap: &[u16], level: usize) {
    match v {
        Value::Array(items) if !items.is_empty() => {
            out.push(b'[' as u16);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',' as u16);
                }
                newline_indent(out, gap, level + 1);
                pretty_into(out, item, gap, level + 1);
            }
            newline_indent(out, gap, level);
            out.push(b']' as u16);
        }
        Value::Object(o) if !o.is_empty() => {
            out.push(b'{' as u16);
            for (i, (k, item)) in o.entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',' as u16);
                }
                newline_indent(out, gap, level + 1);
                quote_into(out, k);
                out.extend_from_slice(&[b':' as u16, b' ' as u16]);
                pretty_into(out, item, gap, level + 1);
            }
            newline_indent(out, gap, level);
            out.push(b'}' as u16);
        }
        _ => stringify_into(out, v),
    }
}

/// `JSON.stringify(value).length`.
pub fn stringify_len(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(b) => {
            if *b {
                4
            } else {
                5
            }
        }
        Value::Number(n) => {
            if n.is_finite() {
                number_to_string(*n).len()
            } else {
                4
            }
        }
        Value::String(s) => json_string_len(s),
        Value::Array(items) => {
            2 + items.iter().map(stringify_len).sum::<usize>() + items.len().saturating_sub(1)
        }
        Value::Object(o) => {
            2 + o
                .entries
                .iter()
                .map(|(k, v)| json_string_len(k) + 1 + stringify_len(v))
                .sum::<usize>()
                + o.entries.len().saturating_sub(1)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// parse

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError;

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid JSON")
    }
}

impl std::error::Error for ParseError {}

/// Nesting deeper than this is rejected (V8 overflows its stack somewhere above ~10^4).
const MAX_DEPTH: usize = 4096;

struct Parser<'a> {
    s: &'a [u16],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], 0x20 | 0x09 | 0x0A | 0x0D) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn lit(&mut self, word: &str) -> Result<(), ParseError> {
        for c in word.encode_utf16() {
            if self.peek() != Some(c) {
                return Err(ParseError);
            }
            self.i += 1;
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Value, ParseError> {
        if depth > MAX_DEPTH {
            return Err(ParseError);
        }
        self.ws();
        match self.peek().ok_or(ParseError)? {
            0x7B => {
                self.i += 1;
                let mut obj = Object::new();
                self.ws();
                if self.peek() == Some(0x7D) {
                    self.i += 1;
                    return Ok(Value::Object(obj));
                }
                loop {
                    self.ws();
                    if self.peek() != Some(0x22) {
                        return Err(ParseError);
                    }
                    let key = self.string()?;
                    self.ws();
                    if self.peek() != Some(0x3A) {
                        return Err(ParseError);
                    }
                    self.i += 1;
                    let v = self.value(depth + 1)?;
                    obj.set_units(key, v);
                    self.ws();
                    match self.peek() {
                        Some(0x2C) => self.i += 1,
                        Some(0x7D) => {
                            self.i += 1;
                            return Ok(Value::Object(obj));
                        }
                        _ => return Err(ParseError),
                    }
                }
            }
            0x5B => {
                self.i += 1;
                let mut items = Vec::new();
                self.ws();
                if self.peek() == Some(0x5D) {
                    self.i += 1;
                    return Ok(Value::Array(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    match self.peek() {
                        Some(0x2C) => self.i += 1,
                        Some(0x5D) => {
                            self.i += 1;
                            return Ok(Value::Array(items));
                        }
                        _ => return Err(ParseError),
                    }
                }
            }
            0x22 => Ok(Value::String(self.string()?)),
            0x74 => self.lit("true").map(|_| Value::Bool(true)),
            0x66 => self.lit("false").map(|_| Value::Bool(false)),
            0x6E => self.lit("null").map(|_| Value::Null),
            _ => self.number(),
        }
    }

    fn string(&mut self) -> Result<JsString, ParseError> {
        self.i += 1; // opening quote
        // Plain run up to the first quote / backslash / control character, copied in one go.
        let rest = &self.s[self.i..];
        let plain = rest
            .iter()
            .position(|&c| c == 0x22 || c == 0x5C || c < 0x20)
            .unwrap_or(rest.len());
        let mut out = Vec::with_capacity(plain + 8);
        out.extend_from_slice(&rest[..plain]);
        self.i += plain;
        loop {
            let c = self.peek().ok_or(ParseError)?;
            self.i += 1;
            match c {
                0x22 => return Ok(out),
                0x5C => {
                    let e = self.peek().ok_or(ParseError)?;
                    self.i += 1;
                    match e {
                        0x22 | 0x5C | 0x2F => out.push(e),
                        0x62 => out.push(0x08),
                        0x66 => out.push(0x0C),
                        0x6E => out.push(0x0A),
                        0x72 => out.push(0x0D),
                        0x74 => out.push(0x09),
                        0x75 => {
                            let mut v: u16 = 0;
                            for _ in 0..4 {
                                let h = self.peek().ok_or(ParseError)?;
                                let d = match h {
                                    48..=57 => h - 48,
                                    65..=70 => h - 55,
                                    97..=102 => h - 87,
                                    _ => return Err(ParseError),
                                };
                                v = v * 16 + d;
                                self.i += 1;
                            }
                            out.push(v);
                        }
                        _ => return Err(ParseError),
                    }
                }
                0..=0x1F => return Err(ParseError),
                _ => out.push(c),
            }
        }
    }

    fn number(&mut self) -> Result<Value, ParseError> {
        let start = self.i;
        let digit = |c: Option<u16>| c.is_some_and(|c| (48..=57).contains(&c));
        if self.peek() == Some(0x2D) {
            self.i += 1;
        }
        match self.peek() {
            Some(0x30) => self.i += 1,
            Some(49..=57) => {
                while digit(self.peek()) {
                    self.i += 1;
                }
            }
            _ => return Err(ParseError),
        }
        if self.peek() == Some(0x2E) {
            self.i += 1;
            if !digit(self.peek()) {
                return Err(ParseError);
            }
            while digit(self.peek()) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(0x65 | 0x45)) {
            self.i += 1;
            if matches!(self.peek(), Some(0x2B | 0x2D)) {
                self.i += 1;
            }
            if !digit(self.peek()) {
                return Err(ParseError);
            }
            while digit(self.peek()) {
                self.i += 1;
            }
        }
        let text: String = self.s[start..self.i]
            .iter()
            .map(|&c| c as u8 as char)
            .collect();
        text.parse::<f64>()
            .map(Value::Number)
            .map_err(|_| ParseError)
    }
}

/// `JSON.parse(text)` over a JS string.
pub fn parse_units(s: &[u16]) -> Result<Value, ParseError> {
    let mut p = Parser { s, i: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.i != s.len() {
        return Err(ParseError);
    }
    Ok(v)
}

/// `JSON.parse(text)` over UTF-8 text.
pub fn parse(s: &str) -> Result<Value, ParseError> {
    parse_units(&w(s))
}
