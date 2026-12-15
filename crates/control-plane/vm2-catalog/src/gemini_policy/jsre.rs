//! ECMAScript regular expressions with `String#replace` / `RegExp#test` semantics.
//!
//! The Gemini prompt pipeline is a chain of JS regexes (lookbehind, `\p{…}`, lazy quantifiers,
//! `/i` without `/u`). They are compiled from the *verbatim* JS source with
//! `vm2_jscompat::regexp` (the workspace ECMAScript engine, checked against V8 on 488k cases), so
//! the port does not re-express each pattern. The engine matches on UTF-16 code units like V8;
//! this wrapper keeps a `&str` API with UTF-8 byte offsets (callers compare offsets only against
//! other byte offsets of the same text). A match boundary inside a surrogate pair (possible only
//! for a non-`u` pattern counting code units) is widened to the whole character.

use std::borrow::Cow;

use vm2_jscompat::regexp::Regex;

/// A compiled JS regex (`new RegExp(source, flags)`); the `g` flag is implied by the replace/iter
/// helpers that want it.
pub struct JsRegex {
    re: Regex,
}

/// One match: whole-match byte range plus capture groups (`None` = did not participate).
pub struct JsMatch<'t> {
    pub text: &'t str,
    pub start: usize,
    pub end: usize,
    pub groups: Vec<Option<(usize, usize)>>,
}

impl<'t> JsMatch<'t> {
    pub fn as_str(&self) -> &'t str {
        &self.text[self.start..self.end]
    }
    /// Capture `i` (1-based) or `""` when it did not participate (JS gives `undefined`).
    pub fn group(&self, i: usize) -> Option<&'t str> {
        self.groups
            .get(i.wrapping_sub(1))
            .copied()
            .flatten()
            .map(|(s, e)| &self.text[s..e])
    }
}

/// A text as UTF-16 units plus the unit -> byte offset map (none for ASCII, where they agree).
struct Units {
    units: Vec<u16>,
    /// `byte[i]` = byte offset of unit `i`; a low surrogate maps to its pair's start. Length
    /// `units.len() + 1`.
    byte: Option<Vec<usize>>,
}

impl Units {
    fn new(text: &str) -> Self {
        let units: Vec<u16> = text.encode_utf16().collect();
        if text.is_ascii() {
            return Self { units, byte: None };
        }
        let mut byte = Vec::with_capacity(units.len() + 1);
        for (b, ch) in text.char_indices() {
            byte.push(b);
            if ch.len_utf16() == 2 {
                byte.push(b);
            }
        }
        byte.push(text.len());
        Self {
            units,
            byte: Some(byte),
        }
    }

    /// Byte offset of a match start (inside a pair: the pair's start).
    fn start(&self, u: usize) -> usize {
        self.byte.as_ref().map_or(u, |b| b[u])
    }

    /// Byte offset of a match end (inside a pair: the pair's end).
    fn end(&self, text: &str, u: usize) -> usize {
        let Some(b) = &self.byte else { return u };
        let off = b[u];
        if u > 0 && u < self.units.len() && b[u - 1] == off {
            // `u` is the low half of a pair that starts at `off`.
            off + text[off..].chars().next().map_or(0, char::len_utf8)
        } else {
            off
        }
    }

    /// UTF-16 index of a byte offset (a char boundary).
    fn unit_of(&self, text: &str, byte: usize) -> usize {
        match &self.byte {
            None => byte,
            Some(_) => text[..byte].encode_utf16().count(),
        }
    }

    fn to_match<'t>(&self, text: &'t str, m: &vm2_jscompat::regexp::Match) -> JsMatch<'t> {
        JsMatch {
            text,
            start: self.start(m.start()),
            end: self.end(text, m.end()),
            groups: (1..=m.group_count())
                .map(|i| m.group(i).map(|(s, e)| (self.start(s), self.end(text, e))))
                .collect(),
        }
    }
}

impl JsRegex {
    /// Panics on an invalid pattern: every pattern here is a constant copied from Node.
    pub fn new(source: &str, flags: &str) -> Self {
        let f: String = flags.chars().filter(|c| *c != 'g' && *c != 'y').collect();
        match Regex::new(source, &f) {
            Ok(re) => Self { re },
            Err(e) => panic!("invalid JS regex /{source}/{flags}: {e:?}"),
        }
    }

    /// `/re/.test(text)` (non-global).
    pub fn test(&self, text: &str) -> bool {
        self.re.is_match(&Units::new(text).units)
    }

    /// First match (`re.exec(text)` for a non-global regex).
    pub fn exec<'t>(&self, text: &'t str) -> Option<JsMatch<'t>> {
        let u = Units::new(text);
        self.re.find(&u.units).map(|m| u.to_match(text, &m))
    }

    /// All matches of a global regex (`text.matchAll(re)` from `lastIndex = 0`).
    pub fn find_iter<'t>(&self, text: &'t str) -> Vec<JsMatch<'t>> {
        self.find_iter_from(text, 0)
    }

    /// All matches starting the scan at byte `start` (`lastIndex = start`).
    pub fn find_iter_from<'t>(&self, text: &'t str, start: usize) -> Vec<JsMatch<'t>> {
        if start > text.len() {
            return Vec::new();
        }
        let u = Units::new(text);
        let mut last = u.unit_of(text, start);
        let mut out = Vec::new();
        while last <= u.units.len() {
            let Some(m) = self.re.exec_at(&u.units, last) else {
                break;
            };
            last = if m.end() != m.start() {
                m.end()
            } else if self.re.flags().unicode
                && m.end() + 1 < u.units.len()
                && (0xD800..=0xDBFF).contains(&u.units[m.end()])
                && (0xDC00..=0xDFFF).contains(&u.units[m.end() + 1])
            {
                m.end() + 2
            } else {
                m.end() + 1
            };
            out.push(u.to_match(text, &m));
        }
        out
    }

    /// `text.replace(re /g, replacement)` with JS `GetSubstitution` (`$$ $& $\` $' $n $nn`).
    pub fn replace_all<'t>(&self, text: &'t str, replacement: &str) -> Cow<'t, str> {
        self.replace_all_with(text, |m| expand(m, replacement))
    }

    /// `text.replace(re /g, fn)`.
    pub fn replace_all_with<'t, F>(&self, text: &'t str, mut f: F) -> Cow<'t, str>
    where
        F: FnMut(&JsMatch<'t>) -> String,
    {
        let matches = self.find_iter(text);
        if matches.is_empty() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for m in &matches {
            if m.start < last {
                continue;
            }
            out.push_str(&text[last..m.start]);
            out.push_str(&f(m));
            last = m.end;
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }

    /// `text.replace(re, replacement)` for a non-global regex (first match only).
    pub fn replace_first<'t>(&self, text: &'t str, replacement: &str) -> Cow<'t, str> {
        match self.exec(text) {
            None => Cow::Borrowed(text),
            Some(m) => {
                let mut out = String::with_capacity(text.len());
                out.push_str(&text[..m.start]);
                out.push_str(&expand(&m, replacement));
                out.push_str(&text[m.end..]);
                Cow::Owned(out)
            }
        }
    }
}

/// ECMAScript GetSubstitution (no named groups: none of the ported patterns use them).
pub fn expand(m: &JsMatch<'_>, replacement: &str) -> String {
    if !replacement.contains('$') {
        return replacement.to_owned();
    }
    let ngroups = m.groups.len();
    let b = replacement.as_bytes();
    let mut out = String::with_capacity(replacement.len());
    let mut i = 0;
    let mut lit_start = 0;
    while i < b.len() {
        if b[i] != b'$' || i + 1 >= b.len() {
            i += 1;
            continue;
        }
        let next = b[i + 1];
        let (consumed, piece): (usize, Option<&str>) = match next {
            b'$' => (2, Some("$")),
            b'&' => (2, Some(m.as_str())),
            b'`' => (2, Some(&m.text[..m.start])),
            b'\'' => (2, Some(&m.text[m.end..])),
            b'0'..=b'9' => {
                let d1 = usize::from(next - b'0');
                let two = (i + 2 < b.len() && b[i + 2].is_ascii_digit())
                    .then(|| d1 * 10 + usize::from(b[i + 2] - b'0'));
                match two {
                    Some(nn) if nn >= 1 && nn <= ngroups => (3, Some(m.group(nn).unwrap_or(""))),
                    _ if d1 >= 1 && d1 <= ngroups => (2, Some(m.group(d1).unwrap_or(""))),
                    _ => (0, None),
                }
            }
            _ => (0, None),
        };
        match piece {
            Some(p) => {
                out.push_str(&replacement[lit_start..i]);
                out.push_str(p);
                i += consumed;
                lit_start = i;
            }
            None => i += 1,
        }
    }
    out.push_str(&replacement[lit_start..]);
    out
}

/// Lazily compiled static JS regex: `static R: Lazy = js_re!(r"...", "gi");`
#[macro_export]
macro_rules! js_re {
    ($src:expr, $flags:expr) => {
        std::sync::LazyLock::new(|| $crate::gemini_policy::jsre::JsRegex::new($src, $flags))
    };
}

pub type LazyJsRegex = std::sync::LazyLock<JsRegex>;
