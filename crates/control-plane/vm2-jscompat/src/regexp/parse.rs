//! ECMAScript RegExp pattern parser: the Annex B (web-compatibility) grammar for patterns without
//! the `u` flag, which is what `new RegExp(source, 'i')` accepts in V8, and the strict grammar
//! with `\p{…}` / `\u{…}` for `u` patterns. Also accepts ES2025 modifiers `(?ims-ims:…)` and
//! duplicate named groups in different alternatives (both shipped in Node 24).

use super::charset::{CharSet, unicode_property};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Escape {
    Digit,
    NotDigit,
    Space,
    NotSpace,
    Word,
    NotWord,
}

#[derive(Clone, Debug)]
pub enum ClassItem {
    Set(CharSet),
    Escape(Escape),
}

#[derive(Clone, Debug)]
pub enum Node {
    Empty,
    Char(u32),
    Class {
        items: Vec<ClassItem>,
        negated: bool,
    },
    Dot,
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    /// `cap` is the 1-based group number for capturing groups.
    Group {
        cap: Option<usize>,
        node: Box<Node>,
    },
    Mods {
        add: u8,
        remove: u8,
        node: Box<Node>,
    },
    /// Captures defined inside the atom are `cap_lo..cap_hi` (group numbers).
    Repeat {
        node: Box<Node>,
        min: u32,
        max: Option<u32>,
        greedy: bool,
        cap_lo: usize,
        cap_hi: usize,
    },
    Backref(Vec<usize>),
    Start,
    End,
    WordBoundary {
        negated: bool,
    },
    Look {
        behind: bool,
        negated: bool,
        node: Box<Node>,
    },
}

pub const FLAG_I: u8 = 1;
pub const FLAG_M: u8 = 2;
pub const FLAG_S: u8 = 4;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyntaxError(pub String);

impl std::fmt::Display for SyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Invalid regular expression: {}", self.0)
    }
}

impl std::error::Error for SyntaxError {}

type PResult<T> = Result<T, SyntaxError>;

fn err<T>(msg: &str) -> PResult<T> {
    Err(SyntaxError(msg.to_string()))
}

pub struct Parsed {
    pub node: Node,
    pub ncaps: usize,
    pub names: Vec<(Vec<u32>, usize)>,
}

struct NamedGroup {
    name: Vec<u32>,
    index: usize,
    path: Vec<(usize, usize)>,
}

struct Parser<'a> {
    src: &'a [u32],
    pos: usize,
    unicode: bool,
    total_caps: usize,
    has_named: bool,
    ncaps: usize,
    groups: Vec<NamedGroup>,
    alt_path: Vec<(usize, usize)>,
    next_disj: usize,
    pending_names: Vec<(Vec<u32>, usize)>,
}

const fn is_syntax_char(c: u32) -> bool {
    matches!(
        c,
        0x5E | 0x24
            | 0x5C
            | 0x2E
            | 0x2A
            | 0x2B
            | 0x3F
            | 0x28
            | 0x29
            | 0x5B
            | 0x5D
            | 0x7B
            | 0x7D
            | 0x7C
    )
}

fn is_digit(c: Option<u32>) -> bool {
    c.is_some_and(|c| (0x30..=0x39).contains(&c))
}

fn is_octal(c: Option<u32>) -> bool {
    c.is_some_and(|c| (0x30..=0x37).contains(&c))
}

fn hex_val(c: u32) -> Option<u32> {
    match c {
        0x30..=0x39 => Some(c - 0x30),
        0x41..=0x46 => Some(c - 0x41 + 10),
        0x61..=0x66 => Some(c - 0x61 + 10),
        _ => None,
    }
}

fn is_id_start(c: u32) -> bool {
    matches!(c, 0x24 | 0x5F | 0x41..=0x5A | 0x61..=0x7A)
        || (c > 0x7F && char::from_u32(c).is_some_and(char::is_alphabetic))
}

fn is_id_part(c: u32) -> bool {
    is_id_start(c)
        || (0x30..=0x39).contains(&c)
        || c == 0x200C
        || c == 0x200D
        || (c > 0x7F && char::from_u32(c).is_some_and(char::is_alphanumeric))
}

/// Count capturing groups and detect named groups, skipping escapes and classes.
fn prescan(src: &[u32]) -> (usize, bool) {
    let mut i = 0;
    let mut caps = 0;
    let mut named = false;
    let mut in_class = false;
    while i < src.len() {
        let c = src[i];
        if c == 0x5C {
            i += 2;
            continue;
        }
        if in_class {
            if c == 0x5D {
                in_class = false;
            }
        } else if c == 0x5B {
            in_class = true;
        } else if c == 0x28 {
            if src.get(i + 1) != Some(&0x3F) {
                caps += 1;
            } else if src.get(i + 2) == Some(&0x3C)
                && !matches!(src.get(i + 3), Some(&0x3D) | Some(&0x21))
            {
                caps += 1;
                named = true;
            }
        }
        i += 1;
    }
    (caps, named)
}

impl Parser<'_> {
    fn peek(&self) -> Option<u32> {
        self.src.get(self.pos).copied()
    }

    fn peek_at(&self, k: usize) -> Option<u32> {
        self.src.get(self.pos + k).copied()
    }

    fn eat(&mut self, c: u32) -> bool {
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn disjunction(&mut self) -> PResult<Node> {
        let id = self.next_disj;
        self.next_disj += 1;
        let mut alts = Vec::new();
        let mut idx = 0;
        loop {
            self.alt_path.push((id, idx));
            let alt = self.alternative();
            self.alt_path.pop();
            alts.push(alt?);
            if self.eat(0x7C) {
                idx += 1;
                continue;
            }
            break;
        }
        Ok(if alts.len() == 1 {
            alts.pop().expect("one")
        } else {
            Node::Alt(alts)
        })
    }

    fn alternative(&mut self) -> PResult<Node> {
        let mut terms = Vec::new();
        while let Some(c) = self.peek() {
            if c == 0x7C || c == 0x29 {
                break;
            }
            terms.push(self.term()?);
        }
        Ok(match terms.len() {
            0 => Node::Empty,
            1 => terms.pop().expect("one"),
            _ => Node::Seq(terms),
        })
    }

    fn term(&mut self) -> PResult<Node> {
        let c = self.peek().expect("term needs input");
        match c {
            0x5E => {
                self.pos += 1;
                return Ok(Node::Start);
            }
            0x24 => {
                self.pos += 1;
                return Ok(Node::End);
            }
            0x5C if matches!(self.peek_at(1), Some(0x62) | Some(0x42)) => {
                let negated = self.peek_at(1) == Some(0x42);
                self.pos += 2;
                return Ok(Node::WordBoundary { negated });
            }
            0x28 if self.peek_at(1) == Some(0x3F) => {
                let (behind, negated, skip) = match (self.peek_at(2), self.peek_at(3)) {
                    (Some(0x3D), _) => (false, false, 3),
                    (Some(0x21), _) => (false, true, 3),
                    (Some(0x3C), Some(0x3D)) => (true, false, 4),
                    (Some(0x3C), Some(0x21)) => (true, true, 4),
                    _ => return self.quantified_atom(),
                };
                self.pos += skip;
                let cap_lo = self.ncaps + 1;
                let body = self.disjunction()?;
                if !self.eat(0x29) {
                    return err("Unterminated group");
                }
                let node = Node::Look {
                    behind,
                    negated,
                    node: Box::new(body),
                };
                if behind || self.unicode {
                    if self.quantifier_ahead() {
                        return err("Nothing to repeat");
                    }
                    return Ok(node);
                }
                // Annex B: a lookahead is a quantifiable assertion without the u flag.
                return self.quantify(node, cap_lo);
            }
            _ => {}
        }
        self.quantified_atom()
    }

    /// Would the next characters parse as a quantifier?
    fn quantifier_ahead(&self) -> bool {
        match self.peek() {
            Some(0x2A) | Some(0x2B) | Some(0x3F) => true,
            Some(0x7B) => self.braced_at(self.pos).is_some() || self.unicode,
            _ => false,
        }
    }

    /// Parse `{n}`, `{n,}`, `{n,m}` starting at `at`; returns (min, max, end position).
    fn braced_at(&self, at: usize) -> Option<(u32, Option<u32>, usize)> {
        let mut i = at + 1;
        let digits = |i: &mut usize| -> Option<u32> {
            let start = *i;
            let mut v: u64 = 0;
            while *i < self.src.len() && (0x30..=0x39).contains(&self.src[*i]) {
                v = (v * 10 + (self.src[*i] - 0x30) as u64).min(u32::MAX as u64);
                *i += 1;
            }
            if *i == start { None } else { Some(v as u32) }
        };
        let min = digits(&mut i)?;
        let max;
        if self.src.get(i) == Some(&0x2C) {
            i += 1;
            if self.src.get(i) == Some(&0x7D) {
                max = None;
            } else {
                max = Some(digits(&mut i)?);
            }
        } else {
            max = Some(min);
        }
        if self.src.get(i) != Some(&0x7D) {
            return None;
        }
        Some((min, max, i + 1))
    }

    fn quantified_atom(&mut self) -> PResult<Node> {
        let cap_lo = self.ncaps + 1;
        let atom = self.atom()?;
        self.quantify(atom, cap_lo)
    }

    fn quantify(&mut self, atom: Node, cap_lo: usize) -> PResult<Node> {
        let (min, max) = match self.peek() {
            Some(0x2A) => {
                self.pos += 1;
                (0, None)
            }
            Some(0x2B) => {
                self.pos += 1;
                (1, None)
            }
            Some(0x3F) => {
                self.pos += 1;
                (0, Some(1))
            }
            Some(0x7B) => match self.braced_at(self.pos) {
                Some((min, max, end)) => {
                    self.pos = end;
                    if max.is_some_and(|m| m < min) {
                        return err("numbers out of order in {} quantifier");
                    }
                    (min, max)
                }
                None if self.unicode => return err("Incomplete quantifier"),
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        let greedy = !self.eat(0x3F);
        Ok(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
            cap_lo,
            cap_hi: self.ncaps + 1,
        })
    }

    fn atom(&mut self) -> PResult<Node> {
        let c = self.peek().expect("atom needs input");
        match c {
            0x2E => {
                self.pos += 1;
                Ok(Node::Dot)
            }
            0x28 => self.group(),
            0x5B => self.class(),
            0x5C => {
                self.pos += 1;
                self.atom_escape()
            }
            0x2A | 0x2B | 0x3F => err("Nothing to repeat"),
            0x7B => {
                if self.unicode || self.braced_at(self.pos).is_some() {
                    return err("Nothing to repeat");
                }
                self.pos += 1;
                Ok(Node::Char(c))
            }
            0x7D | 0x5D => {
                if self.unicode {
                    return err("Lone quantifier brackets");
                }
                self.pos += 1;
                Ok(Node::Char(c))
            }
            _ => {
                self.pos += 1;
                Ok(Node::Char(c))
            }
        }
    }

    fn group(&mut self) -> PResult<Node> {
        self.pos += 1; // (
        if self.eat(0x3F) {
            match self.peek() {
                Some(0x3A) => {
                    self.pos += 1;
                    let body = self.disjunction()?;
                    if !self.eat(0x29) {
                        return err("Unterminated group");
                    }
                    return Ok(Node::Group {
                        cap: None,
                        node: Box::new(body),
                    });
                }
                Some(0x3C) => {
                    self.pos += 1;
                    let name = self.group_name()?;
                    self.ncaps += 1;
                    let index = self.ncaps;
                    self.register_name(name, index)?;
                    let body = self.disjunction()?;
                    if !self.eat(0x29) {
                        return err("Unterminated group");
                    }
                    return Ok(Node::Group {
                        cap: Some(index),
                        node: Box::new(body),
                    });
                }
                _ => return self.modifiers(),
            }
        }
        self.ncaps += 1;
        let index = self.ncaps;
        let body = self.disjunction()?;
        if !self.eat(0x29) {
            return err("Unterminated group");
        }
        Ok(Node::Group {
            cap: Some(index),
            node: Box::new(body),
        })
    }

    fn modifiers(&mut self) -> PResult<Node> {
        let flag = |c: u32| match c {
            0x69 => Some(FLAG_I),
            0x6D => Some(FLAG_M),
            0x73 => Some(FLAG_S),
            _ => None,
        };
        let mut add = 0u8;
        let mut remove = 0u8;
        let mut seen = 0u8;
        let mut dash = false;
        loop {
            match self.peek() {
                Some(0x3A) => {
                    self.pos += 1;
                    break;
                }
                Some(0x2D) if !dash => {
                    dash = true;
                    self.pos += 1;
                }
                Some(c) => {
                    let Some(f) = flag(c) else {
                        return err("Invalid group");
                    };
                    if seen & f != 0 {
                        return err("Repeated flag in modifiers");
                    }
                    seen |= f;
                    if dash {
                        remove |= f;
                    } else {
                        add |= f;
                    }
                    self.pos += 1;
                }
                None => return err("Invalid group"),
            }
        }
        if dash && add == 0 && remove == 0 {
            return err("Invalid group");
        }
        if !dash && add == 0 {
            return err("Invalid group");
        }
        let body = self.disjunction()?;
        if !self.eat(0x29) {
            return err("Unterminated group");
        }
        Ok(Node::Mods {
            add,
            remove,
            node: Box::new(body),
        })
    }

    fn group_name(&mut self) -> PResult<Vec<u32>> {
        let mut name = Vec::new();
        loop {
            let Some(mut c) = self.peek() else {
                return err("Invalid capture group name");
            };
            if c == 0x3E {
                self.pos += 1;
                break;
            }
            self.pos += 1;
            if c == 0x5C {
                // \uXXXX or \u{…} inside a name.
                if !self.eat(0x75) {
                    return err("Invalid capture group name");
                }
                c = self
                    .unicode_escape_value(true)
                    .ok_or_else(|| SyntaxError("Invalid Unicode escape".into()))?;
            } else if (0xD800..=0xDBFF).contains(&c) {
                if let Some(lo) = self.peek().filter(|lo| (0xDC00..=0xDFFF).contains(lo)) {
                    self.pos += 1;
                    c = 0x10000 + ((c - 0xD800) << 10) + (lo - 0xDC00);
                }
            }
            let ok = if name.is_empty() {
                is_id_start(c)
            } else {
                is_id_part(c)
            };
            if !ok {
                return err("Invalid capture group name");
            }
            name.push(c);
        }
        if name.is_empty() {
            return err("Invalid capture group name");
        }
        Ok(name)
    }

    fn register_name(&mut self, name: Vec<u32>, index: usize) -> PResult<()> {
        let path = self.alt_path.clone();
        for g in &self.groups {
            if g.name != name {
                continue;
            }
            // Allowed only when the two groups sit in different alternatives of one disjunction.
            let mut disjoint = false;
            for (a, b) in g.path.iter().zip(path.iter()) {
                if a.0 != b.0 {
                    break;
                }
                if a.1 != b.1 {
                    disjoint = true;
                    break;
                }
            }
            if !disjoint {
                return err("Duplicate capture group name");
            }
        }
        self.groups.push(NamedGroup { name, index, path });
        Ok(())
    }

    /// After `\u`: `XXXX` (joined with a following `\uXXXX` low surrogate in unicode mode) or,
    /// in unicode mode (or group names), `{…}`.
    fn unicode_escape_value(&mut self, braces_ok: bool) -> Option<u32> {
        if (self.unicode || braces_ok) && self.peek() == Some(0x7B) {
            let save = self.pos;
            self.pos += 1;
            let mut v: u32 = 0;
            let mut n = 0;
            while let Some(h) = self.peek().and_then(hex_val) {
                v = v.saturating_mul(16).saturating_add(h);
                n += 1;
                self.pos += 1;
            }
            if n == 0 || v > 0x10FFFF || !self.eat(0x7D) {
                self.pos = save;
                return None;
            }
            return Some(v);
        }
        let v = self.hex_n(4)?;
        if self.unicode
            && (0xD800..=0xDBFF).contains(&v)
            && self.peek() == Some(0x5C)
            && self.peek_at(1) == Some(0x75)
        {
            let save = self.pos;
            self.pos += 2;
            match self.hex_n(4) {
                Some(lo) if (0xDC00..=0xDFFF).contains(&lo) => {
                    return Some(0x10000 + ((v - 0xD800) << 10) + (lo - 0xDC00));
                }
                _ => self.pos = save,
            }
        }
        Some(v)
    }

    fn hex_n(&mut self, n: usize) -> Option<u32> {
        let mut v = 0;
        for k in 0..n {
            v = v * 16 + self.peek_at(k).and_then(hex_val)?;
        }
        self.pos += n;
        Some(v)
    }

    /// Annex B LegacyOctalEscapeSequence starting at the current digit.
    fn legacy_octal(&mut self) -> u32 {
        let d0 = self.peek().expect("octal digit") - 0x30;
        self.pos += 1;
        if !is_octal(self.peek()) {
            return d0;
        }
        let d1 = self.peek().expect("octal digit") - 0x30;
        self.pos += 1;
        if d0 <= 3 && is_octal(self.peek()) {
            let d2 = self.peek().expect("octal digit") - 0x30;
            self.pos += 1;
            return d0 * 64 + d1 * 8 + d2;
        }
        d0 * 8 + d1
    }

    fn class_escape_kind(c: u32) -> Option<Escape> {
        Some(match c {
            0x64 => Escape::Digit,
            0x44 => Escape::NotDigit,
            0x73 => Escape::Space,
            0x53 => Escape::NotSpace,
            0x77 => Escape::Word,
            0x57 => Escape::NotWord,
            _ => return None,
        })
    }

    fn control_escape(c: u32) -> Option<u32> {
        Some(match c {
            0x66 => 0x0C,
            0x6E => 0x0A,
            0x72 => 0x0D,
            0x74 => 0x09,
            0x76 => 0x0B,
            _ => return None,
        })
    }

    fn property(&mut self, negated: bool) -> PResult<CharSet> {
        if !self.eat(0x7B) {
            return err("Invalid property name");
        }
        let mut name = String::new();
        loop {
            match self.peek() {
                Some(0x7D) => {
                    self.pos += 1;
                    break;
                }
                Some(c)
                    if c < 0x80
                        && (char::from_u32(c).is_some_and(|ch| ch.is_ascii_alphanumeric())
                            || c == 0x5F
                            || c == 0x3D) =>
                {
                    name.push(char::from_u32(c).expect("ascii"));
                    self.pos += 1;
                }
                _ => return err("Invalid property name"),
            }
        }
        unicode_property(&name, negated).ok_or_else(|| SyntaxError("Invalid property name".into()))
    }

    /// After a backslash outside a class.
    fn atom_escape(&mut self) -> PResult<Node> {
        let Some(c) = self.peek() else {
            return err("\\ at end of pattern");
        };
        if let Some(kind) = Self::class_escape_kind(c) {
            self.pos += 1;
            return Ok(Node::Class {
                items: vec![ClassItem::Escape(kind)],
                negated: false,
            });
        }
        if let Some(v) = Self::control_escape(c) {
            self.pos += 1;
            return Ok(Node::Char(v));
        }
        match c {
            0x63 => {
                // \cX
                if let Some(l) = self
                    .peek_at(1)
                    .filter(|l| matches!(l, 0x41..=0x5A | 0x61..=0x7A))
                {
                    self.pos += 2;
                    return Ok(Node::Char(l % 32));
                }
                if self.unicode {
                    return err("Invalid unicode escape");
                }
                // Annex B: the backslash is literal and `c` is parsed next.
                Ok(Node::Char(0x5C))
            }
            0x30 if !is_digit(self.peek_at(1)) => {
                self.pos += 1;
                Ok(Node::Char(0))
            }
            0x30..=0x39 => {
                let start = self.pos;
                let mut n: u64 = 0;
                while is_digit(self.peek()) {
                    n = (n * 10 + (self.peek().expect("digit") - 0x30) as u64).min(u32::MAX as u64);
                    self.pos += 1;
                }
                if c != 0x30 && n as usize <= self.total_caps {
                    return Ok(Node::Backref(vec![n as usize]));
                }
                if self.unicode {
                    return err("Invalid escape");
                }
                self.pos = start;
                if c >= 0x38 {
                    self.pos += 1;
                    return Ok(Node::Char(c));
                }
                Ok(Node::Char(self.legacy_octal()))
            }
            0x78 => {
                self.pos += 1;
                match self.hex_n(2) {
                    Some(v) => Ok(Node::Char(v)),
                    None if self.unicode => err("Invalid escape"),
                    None => Ok(Node::Char(0x78)),
                }
            }
            0x75 => {
                self.pos += 1;
                match self.unicode_escape_value(false) {
                    Some(v) => Ok(Node::Char(v)),
                    None if self.unicode => err("Invalid Unicode escape"),
                    None => Ok(Node::Char(0x75)),
                }
            }
            0x6B if self.unicode || self.has_named => {
                self.pos += 1;
                if !self.eat(0x3C) {
                    return err("Invalid named reference");
                }
                let name = self.group_name()?;
                let slot = self.pending_names.len();
                self.pending_names.push((name, slot));
                // Resolved after parsing (forward references are allowed).
                Ok(Node::Backref(vec![usize::MAX - slot]))
            }
            0x70 | 0x50 if self.unicode => {
                self.pos += 1;
                let set = self.property(c == 0x50)?;
                Ok(Node::Class {
                    items: vec![ClassItem::Set(set)],
                    negated: false,
                })
            }
            _ => {
                if self.unicode && !(is_syntax_char(c) || c == 0x2F) {
                    return err("Invalid escape");
                }
                self.pos += 1;
                Ok(Node::Char(c))
            }
        }
    }

    fn class(&mut self) -> PResult<Node> {
        self.pos += 1; // [
        let negated = self.eat(0x5E);
        let mut items: Vec<ClassItem> = Vec::new();
        let mut chars = CharSet::new();
        loop {
            let Some(c) = self.peek() else {
                return err("Unterminated character class");
            };
            if c == 0x5D {
                self.pos += 1;
                break;
            }
            let a = self.class_atom()?;
            if self.peek() == Some(0x2D) && self.peek_at(1).is_some_and(|n| n != 0x5D) {
                self.pos += 1;
                let b = self.class_atom()?;
                match (&a, &b) {
                    (ClassAtom::Char(x), ClassAtom::Char(y)) => {
                        if x > y {
                            return err("Range out of order in character class");
                        }
                        chars.add_range(*x, *y);
                    }
                    _ => {
                        if self.unicode {
                            return err("Invalid character class");
                        }
                        for atom in [a, ClassAtom::Char(0x2D), b] {
                            match atom {
                                ClassAtom::Char(x) => chars.add(x),
                                ClassAtom::Escape(e) => items.push(ClassItem::Escape(e)),
                                ClassAtom::Set(s) => chars.add_set(&s),
                            }
                        }
                    }
                }
                continue;
            }
            match a {
                ClassAtom::Char(x) => chars.add(x),
                ClassAtom::Escape(e) => items.push(ClassItem::Escape(e)),
                ClassAtom::Set(s) => chars.add_set(&s),
            }
        }
        if !chars.is_empty() {
            items.push(ClassItem::Set(chars));
        }
        Ok(Node::Class { items, negated })
    }

    fn class_atom(&mut self) -> PResult<ClassAtom> {
        let c = self.peek().expect("class atom");
        self.pos += 1;
        if c != 0x5C {
            return Ok(ClassAtom::Char(c));
        }
        let Some(e) = self.peek() else {
            return err("\\ at end of pattern");
        };
        if let Some(kind) = Self::class_escape_kind(e) {
            self.pos += 1;
            return Ok(ClassAtom::Escape(kind));
        }
        if let Some(v) = Self::control_escape(e) {
            self.pos += 1;
            return Ok(ClassAtom::Char(v));
        }
        match e {
            0x62 => {
                self.pos += 1;
                Ok(ClassAtom::Char(0x08))
            }
            0x2D => {
                self.pos += 1;
                Ok(ClassAtom::Char(0x2D))
            }
            0x63 => {
                let letter = |l: u32| matches!(l, 0x41..=0x5A | 0x61..=0x7A);
                let annex = |l: u32| !self.unicode && (matches!(l, 0x30..=0x39) || l == 0x5F);
                if let Some(l) = self.peek_at(1).filter(|&l| letter(l) || annex(l)) {
                    self.pos += 2;
                    return Ok(ClassAtom::Char(l % 32));
                }
                if self.unicode {
                    return err("Invalid class escape");
                }
                // The backslash itself; `c` is the next atom.
                Ok(ClassAtom::Char(0x5C))
            }
            0x30..=0x39 => {
                if self.unicode {
                    if e == 0x30 && !is_digit(self.peek_at(1)) {
                        self.pos += 1;
                        return Ok(ClassAtom::Char(0));
                    }
                    return err("Invalid class escape");
                }
                if e >= 0x38 {
                    self.pos += 1;
                    return Ok(ClassAtom::Char(e));
                }
                Ok(ClassAtom::Char(self.legacy_octal()))
            }
            0x78 => {
                self.pos += 1;
                match self.hex_n(2) {
                    Some(v) => Ok(ClassAtom::Char(v)),
                    None if self.unicode => err("Invalid escape"),
                    None => Ok(ClassAtom::Char(0x78)),
                }
            }
            0x75 => {
                self.pos += 1;
                match self.unicode_escape_value(false) {
                    Some(v) => Ok(ClassAtom::Char(v)),
                    None if self.unicode => err("Invalid Unicode escape"),
                    None => Ok(ClassAtom::Char(0x75)),
                }
            }
            0x70 | 0x50 if self.unicode => {
                self.pos += 1;
                Ok(ClassAtom::Set(self.property(e == 0x50)?))
            }
            0x6B if self.unicode || self.has_named => err("Invalid escape"),
            _ => {
                if self.unicode && !(is_syntax_char(e) || e == 0x2F) {
                    return err("Invalid escape");
                }
                self.pos += 1;
                Ok(ClassAtom::Char(e))
            }
        }
    }
}

enum ClassAtom {
    Char(u32),
    Escape(Escape),
    Set(CharSet),
}

pub fn parse(src: &[u32], unicode: bool) -> PResult<Parsed> {
    let (total_caps, has_named) = prescan(src);
    let mut p = Parser {
        src,
        pos: 0,
        unicode,
        total_caps,
        has_named,
        ncaps: 0,
        groups: Vec::new(),
        alt_path: Vec::new(),
        next_disj: 0,
        pending_names: Vec::new(),
    };
    let mut node = p.disjunction()?;
    if p.pos < src.len() {
        return err("Unmatched ')'");
    }
    if !p.pending_names.is_empty() {
        let mut resolved = Vec::new();
        for (name, _) in &p.pending_names {
            let groups: Vec<usize> = p
                .groups
                .iter()
                .filter(|g| &g.name == name)
                .map(|g| g.index)
                .collect();
            if groups.is_empty() {
                return err("Invalid named capture referenced");
            }
            resolved.push(groups);
        }
        resolve_names(&mut node, &resolved);
    }
    let names = p.groups.iter().map(|g| (g.name.clone(), g.index)).collect();
    Ok(Parsed {
        node,
        ncaps: p.ncaps,
        names,
    })
}

fn resolve_names(node: &mut Node, resolved: &[Vec<usize>]) {
    match node {
        Node::Backref(groups) => {
            if groups.len() == 1 && groups[0] > usize::MAX - resolved.len() - 1 {
                let slot = usize::MAX - groups[0];
                *groups = resolved[slot].clone();
            }
        }
        Node::Seq(items) | Node::Alt(items) => {
            items.iter_mut().for_each(|n| resolve_names(n, resolved))
        }
        Node::Group { node, .. }
        | Node::Mods { node, .. }
        | Node::Repeat { node, .. }
        | Node::Look { node, .. } => resolve_names(node, resolved),
        _ => {}
    }
}
