//! `JSON.parse` / `JSON.stringify` with V8 semantics over `serde_json::Value`.
//!
//! - Numbers are JS doubles: parsed with correct rounding, stored canonically (integral values with
//!   |x| <= 2^53 as integers, others as f64), printed with `Number.prototype.toString`.
//! - Object keys print in JS own-property order: array-index keys ("0".."4294967294") ascending first,
//!   then the rest in insertion order. Duplicate keys keep the first position and the last value.
//! - Lone surrogate escapes (`"\ud800"`) become U+FFFD (a Rust `String` cannot hold them).
//! - `1e400` (Infinity in JS) parses to `null` (serde_json cannot hold non-finite numbers).

use super::number::number_to_string;
use serde_json::{Map, Number, Value};
use std::fmt::Write as _;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct JsonError {
    pub message: String,
    pub position: usize,
}

/// A JS double as a canonical `serde_json::Value`.
pub fn num(x: f64) -> Value {
    if !x.is_finite() {
        return Value::Null;
    }
    if x.trunc() == x && x.abs() <= 9_007_199_254_740_992.0 {
        if x >= 0.0 {
            return Value::Number(Number::from(x as u64));
        }
        return Value::Number(Number::from(x as i64));
    }
    Number::from_f64(x)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// Array-index key per ECMAScript (canonical numeric string below 2^32 - 1).
pub fn array_index(key: &str) -> Option<u32> {
    let b = key.as_bytes();
    if b.is_empty() || b.len() > 10 || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if b.len() > 1 && b[0] == b'0' {
        return None;
    }
    let v: u64 = key.parse().ok()?;
    if v < 4_294_967_295 {
        Some(v as u32)
    } else {
        None
    }
}

/// Keys in JS own-property order.
pub fn js_keys(map: &Map<String, Value>) -> Vec<&String> {
    let mut idx: Vec<(u32, &String)> = Vec::new();
    let mut rest: Vec<&String> = Vec::new();
    for k in map.keys() {
        match array_index(k) {
            Some(i) => idx.push((i, k)),
            None => rest.push(k),
        }
    }
    if idx.is_empty() {
        return rest;
    }
    idx.sort_by_key(|(i, _)| *i);
    let mut out: Vec<&String> = idx.into_iter().map(|(_, k)| k).collect();
    out.extend(rest);
    out
}

pub fn parse(text: &str) -> Result<Value, JsonError> {
    parse_inner(text, false)
}

/// For patches where an explicit `null` resets a setting, overflow must stay distinguishable.
pub fn parse_finite(text: &str) -> Result<Value, JsonError> {
    parse_inner(text, true)
}

fn parse_inner(text: &str, reject_overflow: bool) -> Result<Value, JsonError> {
    let mut p = Parser {
        s: text.as_bytes(),
        src: text,
        i: 0,
        reject_overflow,
    };
    p.ws();
    let v = p.value(0)?;
    p.ws();
    if p.i != p.s.len() {
        return Err(p.err("Unexpected non-whitespace character after JSON"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    src: &'a str,
    i: usize,
    reject_overflow: bool,
}

impl Parser<'_> {
    fn err(&self, what: &str) -> JsonError {
        if self.i >= self.s.len() {
            return JsonError {
                message: "Unexpected end of JSON input".to_owned(),
                position: self.i,
            };
        }
        JsonError {
            message: format!("{what} in JSON at position {}", self.i),
            position: self.i,
        }
    }

    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn lit(&mut self, word: &str, v: Value) -> Result<Value, JsonError> {
        if self.s[self.i..].starts_with(word.as_bytes()) {
            self.i += word.len();
            Ok(v)
        } else {
            Err(self.err("Unexpected token"))
        }
    }

    fn value(&mut self, depth: usize) -> Result<Value, JsonError> {
        if depth > 10_000 {
            return Err(self.err("Maximum nesting depth exceeded"));
        }
        let Some(&c) = self.s.get(self.i) else {
            return Err(self.err("Unexpected end of JSON input"));
        };
        match c {
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b'"' => self.string().map(Value::String),
            b't' => self.lit("true", Value::Bool(true)),
            b'f' => self.lit("false", Value::Bool(false)),
            b'n' => self.lit("null", Value::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(self.err("Unexpected token")),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Value, JsonError> {
        self.i += 1;
        let mut map = Map::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.ws();
            if self.s.get(self.i) != Some(&b'"') {
                return Err(self.err("Expected double-quoted property name"));
            }
            let key = self.string()?;
            self.ws();
            if self.s.get(self.i) != Some(&b':') {
                return Err(self.err("Expected ':' after property name"));
            }
            self.i += 1;
            self.ws();
            let v = self.value(depth + 1)?;
            // IndexMap insert keeps the first position and stores the last value, like JS.
            map.insert(key, v);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    return Ok(Value::Object(map));
                }
                _ => return Err(self.err("Expected ',' or '}' after property value")),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value, JsonError> {
        self.i += 1;
        let mut out = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            return Ok(Value::Array(out));
        }
        loop {
            self.ws();
            out.push(self.value(depth + 1)?);
            self.ws();
            match self.s.get(self.i) {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(Value::Array(out));
                }
                _ => return Err(self.err("Expected ',' or ']' after array element")),
            }
        }
    }

    fn number(&mut self) -> Result<Value, JsonError> {
        let start = self.i;
        if self.s[self.i] == b'-' {
            self.i += 1;
        }
        match self.s.get(self.i) {
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                while self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
                    self.i += 1;
                }
            }
            _ => return Err(self.err("No number after minus sign")),
        }
        if self.s.get(self.i) == Some(&b'.') {
            self.i += 1;
            if !self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
                return Err(self.err("Unterminated fractional number"));
            }
            while self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
                self.i += 1;
            }
        }
        if matches!(self.s.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if !self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
                return Err(self.err("Exponent part is missing a number"));
            }
            while self.s.get(self.i).is_some_and(u8::is_ascii_digit) {
                self.i += 1;
            }
        }
        let x: f64 = self.src[start..self.i].parse().unwrap_or(f64::NAN);
        if self.reject_overflow && !x.is_finite() {
            return Err(JsonError {
                message: format!("Number out of range in JSON at position {start}"),
                position: start,
            });
        }
        Ok(num(x))
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let Some(h) = self.src.get(self.i..self.i + 4) else {
            return Err(self.err("Bad Unicode escape"));
        };
        let v = u32::from_str_radix(h, 16).map_err(|_| self.err("Bad Unicode escape"))?;
        if !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(self.err("Bad Unicode escape"));
        }
        self.i += 4;
        Ok(v)
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.i += 1;
        let mut out = String::new();
        loop {
            let run = self.i;
            while self.i < self.s.len() && !matches!(self.s[self.i], b'"' | b'\\' | 0x00..=0x1f) {
                self.i += 1;
            }
            out.push_str(&self.src[run..self.i]);
            match self.s.get(self.i) {
                None => return Err(self.err("Unterminated string")),
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.i += 1;
                    let Some(&e) = self.s.get(self.i) else {
                        return Err(self.err("Unterminated string"));
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.hex4()?;
                            if (0xD800..0xDC00).contains(&hi)
                                && self.s.get(self.i) == Some(&b'\\')
                                && self.s.get(self.i + 1) == Some(&b'u')
                            {
                                let save = self.i;
                                self.i += 2;
                                let lo = self.hex4()?;
                                if (0xDC00..0xE000).contains(&lo) {
                                    let cp = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
                                    out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                                    continue;
                                }
                                self.i = save;
                            }
                            out.push(char::from_u32(hi).unwrap_or('\u{FFFD}'));
                        }
                        _ => {
                            self.i -= 1;
                            return Err(self.err("Bad escaped character"));
                        }
                    }
                }
                Some(_) => return Err(self.err("Bad control character in string literal")),
            }
        }
    }
}

/// `JSON.stringify(v)`.
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v, None, 0);
    out
}

/// `JSON.stringify(v, null, 2)`.
pub fn stringify_pretty(v: &Value) -> String {
    let mut out = String::new();
    write_value(&mut out, v, Some("  "), 0);
    out
}

/// QuoteJSONString.
pub fn quote(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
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

fn newline(out: &mut String, indent: &str, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str(indent);
    }
}

fn write_value(out: &mut String, v: &Value, indent: Option<&str>, depth: usize) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() {
                out.push_str(&number_to_string(x));
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => quote(out, s),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some(ind) = indent {
                    newline(out, ind, depth + 1);
                }
                write_value(out, item, indent, depth + 1);
            }
            if let Some(ind) = indent {
                newline(out, ind, depth);
            }
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (i, k) in js_keys(map).into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Some(ind) = indent {
                    newline(out, ind, depth + 1);
                }
                quote(out, k);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                if let Some(val) = map.get(k) {
                    write_value(out, val, indent, depth + 1);
                }
            }
            if let Some(ind) = indent {
                newline(out, ind, depth);
            }
            out.push('}');
        }
    }
}
