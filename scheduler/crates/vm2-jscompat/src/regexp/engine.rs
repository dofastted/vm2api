//! Compiler from the parsed pattern to a small instruction program, and a backtracking executor
//! with an explicit stack that follows the ECMAScript matcher semantics (leftmost-first, greedy /
//! lazy order, capture reset per iteration, the empty-iteration check, atomic lookarounds whose
//! captures survive, lookbehind matched right-to-left, case-insensitive backreferences).

use super::charset::{
    CharSet, DIGIT, DenseSet, LINE_TERMINATORS, Matcher, SPACE, WORD, canon_nonu, canon_unicode,
    case_close,
};
use super::parse::{ClassItem, Escape, FLAG_I, FLAG_M, FLAG_S, Node};

const INF: u32 = u32::MAX;
pub const NONE: usize = usize::MAX;

#[derive(Clone, Debug)]
pub enum Inst {
    Char {
        c: u32,
        back: bool,
    },
    Set {
        id: usize,
        back: bool,
    },
    /// Single-character repetition (no captures, width 1).
    Rep1 {
        id: usize,
        min: u32,
        max: u32,
        greedy: bool,
        back: bool,
    },
    Split {
        a: usize,
        b: usize,
    },
    /// `Split` whose first branch can only match when the next character is in `sets[set]`
    /// (forward alternation with a known, non-nullable first set): otherwise go straight to `b`
    /// without a choice point. Same result as trying `a`, failing and backtracking.
    SplitIf {
        a: usize,
        b: usize,
        set: usize,
        /// The branch also starts with `^`: 1 = at a line start (`m`), 2 = at input start.
        bol: u8,
    },
    Jmp(usize),
    Save(usize),
    Start {
        multiline: bool,
    },
    End {
        multiline: bool,
    },
    WordB {
        negated: bool,
        extra: bool,
    },
    Backref {
        groups: Vec<usize>,
        back: bool,
        icase: bool,
    },
    Look {
        body: usize,
        next: usize,
        negated: bool,
    },
    /// Repetition of a capture-free, fixed-width (≥ 1) body: every way the body can match one
    /// iteration ends at the same place, so iterations are atomic.
    Fixed {
        body: usize,
        next: usize,
        width: u32,
        min: u32,
        max: u32,
        greedy: bool,
        back: bool,
    },
    RepStart {
        reg: usize,
    },
    RepLoop {
        reg: usize,
        min: u32,
        max: u32,
        greedy: bool,
        body: usize,
        exit: usize,
    },
    RepBody {
        reg: usize,
        lo: usize,
        hi: usize,
    },
    RepEnd {
        reg: usize,
        min: u32,
        head: usize,
    },
    Succeed,
    Match,
}

pub struct Program {
    pub insts: Vec<Inst>,
    pub sets: Vec<Matcher>,
    pub nregs: usize,
    pub ncaps: usize,
    pub unicode: bool,
    /// Every match must start at index 0 (pattern begins with `^` without `m`).
    pub anchored: bool,
    pub first: Option<Matcher>,
    /// Every match starts at a line start (pattern begins with `^` under `m`).
    pub line_start: bool,
    /// Necessary condition on the first characters of every match (search prefilter).
    pub prefilter: Option<Prefilter>,
}

struct Compiler {
    insts: Vec<Inst>,
    sets: Vec<Matcher>,
    nregs: usize,
    unicode: bool,
}

fn word_set(unicode: bool, icase: bool) -> CharSet {
    let mut s = CharSet::from_ranges(WORD);
    if unicode && icase {
        s.add(0x017F);
        s.add(0x212A);
    }
    s
}

impl Compiler {
    fn max_char(&self) -> u32 {
        if self.unicode { 0x10FFFF } else { 0xFFFF }
    }

    fn emit(&mut self, inst: Inst) -> usize {
        self.insts.push(inst);
        self.insts.len() - 1
    }

    fn here(&self) -> usize {
        self.insts.len()
    }

    fn add_set(&mut self, set: &CharSet) -> usize {
        self.sets.push(Matcher::new(set));
        self.sets.len() - 1
    }

    fn escape_set(&self, e: Escape, flags: u8) -> CharSet {
        let max = self.max_char();
        let icase = flags & FLAG_I != 0;
        match e {
            Escape::Digit => CharSet::from_ranges(DIGIT),
            Escape::NotDigit => CharSet::from_ranges(DIGIT).negate(max),
            Escape::Space => CharSet::from_ranges(SPACE),
            Escape::NotSpace => CharSet::from_ranges(SPACE).negate(max),
            Escape::Word => word_set(self.unicode, icase),
            Escape::NotWord => word_set(self.unicode, icase).negate(max),
        }
    }

    /// The set a one-character node matches under `flags`, if the node is one.
    fn single_set(&self, node: &Node, flags: u8) -> Option<CharSet> {
        let icase = flags & FLAG_I != 0;
        match node {
            Node::Char(c) => {
                let s = CharSet::single(*c);
                Some(if icase {
                    case_close(&s, self.unicode)
                } else {
                    s
                })
            }
            Node::Dot => {
                let all = CharSet::from_ranges(&[(0, self.max_char())]);
                Some(if flags & FLAG_S != 0 {
                    all
                } else {
                    CharSet::from_ranges(LINE_TERMINATORS).negate(self.max_char())
                })
            }
            Node::Class { items, negated } => {
                let mut s = CharSet::new();
                for item in items {
                    match item {
                        ClassItem::Set(set) => s.add_set(set),
                        ClassItem::Escape(e) => s.add_set(&self.escape_set(*e, flags)),
                    }
                }
                if icase {
                    s = case_close(&s, self.unicode);
                }
                Some(if *negated {
                    s.negate(self.max_char())
                } else {
                    s
                })
            }
            Node::Group { cap: None, node } => self.single_set(node, flags),
            Node::Mods { add, remove, node } => self.single_set(node, (flags | add) & !remove),
            _ => None,
        }
    }

    fn node(&mut self, node: &Node, flags: u8, back: bool) {
        match node {
            Node::Empty => {}
            Node::Char(c) if flags & FLAG_I == 0 => {
                self.emit(Inst::Char { c: *c, back });
            }
            Node::Char(_) | Node::Dot | Node::Class { .. } => {
                let set = self.single_set(node, flags).expect("single-character node");
                let r = set.ranges();
                if r.len() == 1 && r[0].0 == r[0].1 {
                    self.emit(Inst::Char { c: r[0].0, back });
                } else {
                    let id = self.add_set(&set);
                    self.emit(Inst::Set { id, back });
                }
            }
            Node::Seq(items) => {
                if back {
                    for item in items.iter().rev() {
                        self.node(item, flags, back);
                    }
                } else {
                    for item in items {
                        self.node(item, flags, back);
                    }
                }
            }
            Node::Alt(alts) => {
                let mut jumps = Vec::new();
                for (i, alt) in alts.iter().enumerate() {
                    if i + 1 < alts.len() {
                        // Only forward: in a lookbehind the branch reads characters before `pos`.
                        let guard = if back {
                            None
                        } else {
                            match self.first(alt, flags) {
                                (set, false, true) => {
                                    let bol = if starts_anchored(alt, flags) {
                                        2
                                    } else if starts_at_line(alt, flags) {
                                        1
                                    } else {
                                        0
                                    };
                                    Some((self.add_set(&set), bol))
                                }
                                _ => None,
                            }
                        };
                        let split = self.emit(Inst::Split { a: 0, b: 0 });
                        let a = self.here();
                        self.node(alt, flags, back);
                        jumps.push(self.emit(Inst::Jmp(0)));
                        let b = self.here();
                        self.insts[split] = match guard {
                            Some((set, bol)) => Inst::SplitIf { a, b, set, bol },
                            None => Inst::Split { a, b },
                        };
                    } else {
                        self.node(alt, flags, back);
                    }
                }
                let end = self.here();
                for j in jumps {
                    self.insts[j] = Inst::Jmp(end);
                }
            }
            Node::Group { cap: None, node } => self.node(node, flags, back),
            Node::Group { cap: Some(k), node } => {
                let (open, close) = if back {
                    (2 * k + 1, 2 * k)
                } else {
                    (2 * k, 2 * k + 1)
                };
                self.emit(Inst::Save(open));
                self.node(node, flags, back);
                self.emit(Inst::Save(close));
            }
            Node::Mods { add, remove, node } => self.node(node, (flags | add) & !remove, back),
            Node::Backref(groups) => {
                self.emit(Inst::Backref {
                    groups: groups.clone(),
                    back,
                    icase: flags & FLAG_I != 0,
                });
            }
            Node::Start => {
                self.emit(Inst::Start {
                    multiline: flags & FLAG_M != 0,
                });
            }
            Node::End => {
                self.emit(Inst::End {
                    multiline: flags & FLAG_M != 0,
                });
            }
            Node::WordBoundary { negated } => {
                let extra = self.unicode && flags & FLAG_I != 0;
                self.emit(Inst::WordB {
                    negated: *negated,
                    extra,
                });
            }
            Node::Look {
                behind,
                negated,
                node,
            } => {
                let at = self.emit(Inst::Look {
                    body: 0,
                    next: 0,
                    negated: *negated,
                });
                let body = self.here();
                self.node(node, flags, *behind);
                self.emit(Inst::Succeed);
                let next = self.here();
                self.insts[at] = Inst::Look {
                    body,
                    next,
                    negated: *negated,
                };
            }
            Node::Repeat {
                node: inner,
                min,
                max,
                greedy,
                cap_lo,
                cap_hi,
            } => {
                let max = max.unwrap_or(INF);
                if max == 0 {
                    return;
                }
                let (min, greedy) = (*min, *greedy);
                if let Some(set) = self.single_set(inner, flags) {
                    let id = self.add_set(&set);
                    self.emit(Inst::Rep1 {
                        id,
                        min,
                        max,
                        greedy,
                        back,
                    });
                    return;
                }
                if let Some(width) = simple_width(inner).filter(|w| *w >= 1) {
                    let at = self.emit(Inst::Fixed {
                        body: 0,
                        next: 0,
                        width,
                        min,
                        max,
                        greedy,
                        back,
                    });
                    let body = self.here();
                    self.node(inner, flags, back);
                    self.emit(Inst::Succeed);
                    let next = self.here();
                    self.insts[at] = Inst::Fixed {
                        body,
                        next,
                        width,
                        min,
                        max,
                        greedy,
                        back,
                    };
                    return;
                }
                let reg = self.nregs;
                self.nregs += 1;
                self.emit(Inst::RepStart { reg });
                let head = self.emit(Inst::RepLoop {
                    reg,
                    min,
                    max,
                    greedy,
                    body: 0,
                    exit: 0,
                });
                let body = self.here();
                self.emit(Inst::RepBody {
                    reg,
                    lo: *cap_lo,
                    hi: *cap_hi,
                });
                self.node(inner, flags, back);
                self.emit(Inst::RepEnd { reg, min, head });
                let exit = self.here();
                self.insts[head] = Inst::RepLoop {
                    reg,
                    min,
                    max,
                    greedy,
                    body,
                    exit,
                };
            }
        }
    }

    /// Possible first characters of a forward match: (set, nullable, known).
    fn first(&self, node: &Node, flags: u8) -> (CharSet, bool, bool) {
        match node {
            Node::Empty
            | Node::Start
            | Node::End
            | Node::WordBoundary { .. }
            | Node::Look { .. } => (CharSet::new(), true, true),
            Node::Char(_) | Node::Dot | Node::Class { .. } => {
                (self.single_set(node, flags).expect("single"), false, true)
            }
            Node::Seq(items) => {
                let mut acc = CharSet::new();
                for item in items {
                    let (s, nullable, known) = self.first(item, flags);
                    if !known {
                        return (acc, true, false);
                    }
                    acc.add_set(&s);
                    if !nullable {
                        return (acc, false, true);
                    }
                }
                (acc, true, true)
            }
            Node::Alt(alts) => {
                let mut acc = CharSet::new();
                let mut nullable = false;
                for alt in alts {
                    let (s, n, k) = self.first(alt, flags);
                    if !k {
                        return (acc, true, false);
                    }
                    acc.add_set(&s);
                    nullable |= n;
                }
                (acc, nullable, true)
            }
            Node::Group { node, .. } => self.first(node, flags),
            Node::Mods { add, remove, node } => self.first(node, (flags | add) & !remove),
            Node::Repeat { node, min, max, .. } => {
                if *max == Some(0) {
                    return (CharSet::new(), true, true);
                }
                let (s, n, k) = self.first(node, flags);
                (s, n || *min == 0, k)
            }
            Node::Backref(_) => (CharSet::new(), true, false),
        }
    }
}

/// Width of a capture- and backreference-free node with one fixed length.
fn simple_width(node: &Node) -> Option<u32> {
    match node {
        Node::Empty | Node::Start | Node::End | Node::WordBoundary { .. } => Some(0),
        Node::Char(_) | Node::Dot | Node::Class { .. } => Some(1),
        Node::Seq(items) => items
            .iter()
            .try_fold(0u32, |acc, n| acc.checked_add(simple_width(n)?)),
        Node::Alt(alts) => {
            let first = simple_width(&alts[0])?;
            alts[1..]
                .iter()
                .all(|a| simple_width(a) == Some(first))
                .then_some(first)
        }
        Node::Group { cap: None, node } | Node::Mods { node, .. } => simple_width(node),
        Node::Group { cap: Some(_), .. } | Node::Backref(_) => None,
        Node::Look { node, .. } => simple_width_any(node).then_some(0),
        Node::Repeat { node, min, max, .. } => {
            if *max != Some(*min) {
                return None;
            }
            simple_width(node)?.checked_mul(*min)
        }
    }
}

/// Capture/backreference free (any width): a lookaround body that is safe to treat as opaque.
fn simple_width_any(node: &Node) -> bool {
    match node {
        Node::Group { cap: Some(_), .. } | Node::Backref(_) => false,
        Node::Seq(items) | Node::Alt(items) => items.iter().all(simple_width_any),
        Node::Group { node, .. }
        | Node::Mods { node, .. }
        | Node::Repeat { node, .. }
        | Node::Look { node, .. } => simple_width_any(node),
        _ => true,
    }
}

fn starts_anchored(node: &Node, flags: u8) -> bool {
    match node {
        Node::Start => flags & FLAG_M == 0,
        Node::Seq(items) => items.first().is_some_and(|n| starts_anchored(n, flags)),
        Node::Alt(alts) => alts.iter().all(|a| starts_anchored(a, flags)),
        Node::Group { node, .. } => starts_anchored(node, flags),
        Node::Mods { add, remove, node } => starts_anchored(node, (flags | add) & !remove),
        _ => false,
    }
}

fn starts_at_line(node: &Node, flags: u8) -> bool {
    match node {
        Node::Start => flags & FLAG_M != 0,
        Node::Seq(items) => items.first().is_some_and(|n| starts_at_line(n, flags)),
        Node::Alt(alts) => alts.iter().all(|a| starts_at_line(a, flags)),
        Node::Group { node, .. } => starts_at_line(node, flags),
        Node::Mods { add, remove, node } => starts_at_line(node, (flags | add) & !remove),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------
// prefix prefilter

/// Offsets analysed by the prefilter.
const PREFIX_K: usize = 8;

/// The characters a node can consume first, by offset, grouped by how many characters the node
/// consumes: `buckets[l]` (l < K) holds the per-offset sets of paths of exactly `l` characters,
/// `buckets[K]` those of K or more (truncated to K). Zero-width assertions are ignored, which
/// only widens the sets, so the result is a necessary condition for a match.
#[derive(Clone)]
struct Prefix {
    buckets: Vec<Option<Vec<CharSet>>>,
}

impl Prefix {
    fn none() -> Self {
        Self {
            buckets: vec![None; PREFIX_K + 1],
        }
    }

    fn empty() -> Self {
        let mut p = Self::none();
        p.buckets[0] = Some(Vec::new());
        p
    }

    fn one(set: CharSet) -> Self {
        let mut p = Self::none();
        p.buckets[1] = Some(vec![set]);
        p
    }

    /// Anything (a backreference): empty, or any characters.
    fn any(max_char: u32) -> Self {
        let mut p = Self::empty();
        p.buckets[PREFIX_K] = Some(vec![CharSet::from_ranges(&[(0, max_char)]); PREFIX_K]);
        p
    }

    fn add(&mut self, len: usize, sets: &[CharSet]) {
        match &mut self.buckets[len] {
            Some(existing) => {
                for (e, s) in existing.iter_mut().zip(sets) {
                    e.add_set(s);
                }
            }
            slot => *slot = Some(sets.to_vec()),
        }
    }

    fn union(mut self, other: &Prefix) -> Self {
        for (len, sets) in other.buckets.iter().enumerate() {
            if let Some(sets) = sets {
                self.add(len, sets);
            }
        }
        self
    }

    fn concat(&self, other: &Prefix) -> Self {
        let mut out = Self::none();
        for (la, sa) in self.buckets.iter().enumerate() {
            let Some(sa) = sa else { continue };
            if la == PREFIX_K {
                out.add(la, sa);
                continue;
            }
            for (lb, sb) in other.buckets.iter().enumerate() {
                let Some(sb) = sb else { continue };
                let mut seq = sa.clone();
                seq.extend(sb.iter().take(PREFIX_K - la).cloned());
                out.add((la + lb).min(PREFIX_K), &seq);
            }
        }
        out
    }
}

impl Compiler {
    fn prefix(&self, node: &Node, flags: u8) -> Prefix {
        match node {
            Node::Empty
            | Node::Start
            | Node::End
            | Node::WordBoundary { .. }
            | Node::Look { .. } => Prefix::empty(),
            Node::Char(_) | Node::Dot | Node::Class { .. } => {
                Prefix::one(self.single_set(node, flags).expect("single"))
            }
            Node::Seq(items) => items
                .iter()
                .fold(Prefix::empty(), |acc, n| acc.concat(&self.prefix(n, flags))),
            Node::Alt(alts) => alts
                .iter()
                .fold(Prefix::none(), |acc, n| acc.union(&self.prefix(n, flags))),
            Node::Group { node, .. } => self.prefix(node, flags),
            Node::Mods { add, remove, node } => self.prefix(node, (flags | add) & !remove),
            Node::Backref(_) => Prefix::any(self.max_char()),
            Node::Repeat { node, min, max, .. } => {
                let max = max.unwrap_or(INF);
                if max == 0 {
                    return Prefix::empty();
                }
                let x = self.prefix(node, flags);
                // Repetitions past K + 1 add nothing (lengths are capped at K).
                let cap = PREFIX_K as u32 + 1;
                let mut acc = Prefix::empty();
                for _ in 0..(*min).min(cap) {
                    acc = acc.concat(&x);
                }
                let mut result = acc.clone();
                let mut cur = acc;
                for _ in 0..(max - min).min(cap) {
                    cur = cur.concat(&x);
                    result = result.union(&cur);
                }
                result
            }
        }
    }
}

/// A code unit (non-`u` search) or code point (`u` search) the executor runs over.
pub trait Unit: Copy + Into<u32> {}

impl Unit for u16 {}
impl Unit for u32 {}

/// Positional prefilter: every match of at least `m` characters starts with characters from
/// `sets[0..m]`. The scan is V8's Boyer-Moore lookahead: probe the character at offset `hi` of
/// the window; when it is in none of `sets[lo..=hi]`, no window starting at `s..=s + hi - lo`
/// can match (each would need it at an offset in `lo..=hi`), so skip `hi - lo + 1` positions.
/// Otherwise check the window at `s` and move by one. The skip distance is constant, so the
/// loop runs on branch prediction instead of waiting for each load. `lo..=hi` is chosen for the
/// cheapest expected scan of code / chat text. Skipped windows cannot match, so the leftmost
/// match is unchanged.
pub struct Prefilter {
    sets: Vec<DenseSet>,
    hi: usize,
    skip: usize,
    /// Union of `sets[lo..=hi]`.
    skip_set: DenseSet,
}

/// Rough frequency (per 100 characters) of a character in mixed code / chat text; only used to
/// choose the lookahead range.
fn text_weight(c: u32) -> f64 {
    match c {
        0x20 => 15.0,
        0x0A => 5.0,
        0x09 => 2.0,
        0x0D => 1.0,
        0x65 => 10.0,
        0x74 => 7.0,
        0x61 | 0x6F | 0x69 | 0x6E | 0x73 | 0x72 => 6.0,
        0x68 | 0x6C | 0x64 | 0x63 | 0x75 | 0x6D => 3.5,
        0x66 | 0x70 | 0x67 | 0x77 | 0x79 | 0x62 => 2.0,
        0x76 | 0x6B => 1.0,
        0x78 | 0x6A | 0x71 | 0x7A => 0.3,
        0x41..=0x5A => 0.8,
        0x30..=0x39 => 1.5,
        0x2E | 0x2C | 0x22 | 0x28 | 0x29 | 0x3D | 0x5F | 0x2F | 0x2D | 0x3A | 0x3B | 0x7B
        | 0x7D => 1.5,
        0x21..=0x7E => 0.6,
        _ => 0.0,
    }
}

/// Weight of non-ASCII text (CJK, emoji, …), spread evenly over U+0080..U+FFFF.
const OTHER_WEIGHT: f64 = 12.0;

/// Probability that a character of code / chat text is in `set`.
fn hit_rate(set: &CharSet) -> f64 {
    let ascii_total: f64 = (0..128).map(text_weight).sum();
    let mut hit: f64 = (0..128u32)
        .filter(|&c| set.contains(c))
        .map(text_weight)
        .sum();
    let wide: u64 = set
        .ranges()
        .iter()
        .filter(|r| r.1 >= 0x80)
        .map(|&(a, b)| u64::from(b.min(0xFFFF).saturating_sub(a.max(0x80)) + 1))
        .sum();
    hit += OTHER_WEIGHT * (wide as f64 / 65_408.0).min(1.0) * 40.0;
    (hit / (ascii_total + OTHER_WEIGHT)).min(1.0)
}

impl Prefilter {
    fn new(prefix: &Prefix) -> Option<Self> {
        let m = prefix.buckets.iter().position(Option::is_some)?;
        if m == 0 {
            return None;
        }
        let mut sets: Vec<CharSet> = vec![CharSet::new(); m];
        for bucket in prefix.buckets.iter().flatten() {
            for (acc, s) in sets.iter_mut().zip(bucket) {
                acc.add_set(s);
            }
        }
        // Cost per input character of probing with `lo..=hi`: each probe costs 1 and, when it
        // hits, a window check (about 2) and an advance of only one.
        let mut best: Option<(f64, usize, usize, CharSet)> = None;
        for hi in 0..m {
            let mut union = CharSet::new();
            for lo in (0..=hi).rev() {
                union.add_set(&sets[lo]);
                let p = hit_rate(&union);
                let skip = (hi - lo + 1) as f64;
                let cost = (1.0 + 2.0 * p) / ((1.0 - p) * skip + p);
                if best.as_ref().is_none_or(|b| cost < b.0) {
                    best = Some((cost, lo, hi, union.clone()));
                }
            }
        }
        let (_, lo, hi, union) = best?;
        Some(Self {
            sets: sets.iter().map(DenseSet::new).collect(),
            hi,
            skip: hi - lo + 1,
            skip_set: DenseSet::new(&union),
        })
    }

    #[inline]
    fn window<T: Unit>(&self, input: &[T], s: usize) -> bool {
        self.sets
            .iter()
            .enumerate()
            .all(|(j, set)| set.contains(input[s + j].into()))
    }

    /// The first `s' >= s` whose window can start a match, `None` when there is none.
    #[inline]
    pub fn next<T: Unit>(&self, input: &[T], mut s: usize) -> Option<usize> {
        let m = self.sets.len();
        let len = input.len();
        if s + m > len {
            return None;
        }
        let (hi, skip) = (self.hi, self.skip);
        let last = len - m;
        while s <= last {
            if !self.skip_set.contains(input[s + hi].into()) {
                s += skip;
                continue;
            }
            if self.window(input, s) {
                return Some(s);
            }
            s += 1;
        }
        None
    }

    /// Whether a match can start at `s` (sticky / line-start candidates).
    #[inline]
    pub fn admits<T: Unit>(&self, input: &[T], s: usize) -> bool {
        s + self.sets.len() <= input.len() && self.window(input, s)
    }
}

pub fn compile(node: &Node, flags: u8, unicode: bool, ncaps: usize) -> Program {
    let mut c = Compiler {
        insts: Vec::new(),
        sets: Vec::new(),
        nregs: 0,
        unicode,
    };
    c.node(node, flags, false);
    c.emit(Inst::Match);
    let (first_set, nullable, known) = c.first(node, flags);
    let first = (known && !nullable).then(|| Matcher::new(&first_set));
    let prefilter = Prefilter::new(&c.prefix(node, flags));
    Program {
        insts: c.insts,
        sets: c.sets,
        nregs: c.nregs,
        ncaps,
        unicode,
        anchored: starts_anchored(node, flags),
        first,
        line_start: starts_at_line(node, flags),
        prefilter,
    }
}

// ---------------------------------------------------------------------------------------------
// executor

enum Frame {
    Choice {
        pc: usize,
        pos: usize,
    },
    Cap {
        slot: usize,
        old: usize,
    },
    Reg {
        reg: usize,
        count: u32,
        start: usize,
    },
    Rep1G {
        pc: usize,
        base: usize,
        count: u32,
        min: u32,
        back: bool,
    },
    Rep1L {
        pc: usize,
        id: usize,
        base: usize,
        count: u32,
        max: u32,
        back: bool,
    },
    FixedG {
        pc: usize,
        base: usize,
        count: u32,
        min: u32,
        width: u32,
        back: bool,
    },
    FixedL {
        pc: usize,
        body: usize,
        base: usize,
        count: u32,
        max: u32,
        width: u32,
        back: bool,
    },
    Barrier,
}

fn is_word(c: u32, extra: bool) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A)
        || (extra && (c == 0x017F || c == 0x212A))
}

pub(crate) fn is_lt(c: u32) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

/// Reusable executor buffers (a match iterator keeps one across matches).
#[derive(Default)]
pub struct Scratch {
    caps: Vec<usize>,
    regs: Vec<(u32, usize)>,
    stack: Vec<Frame>,
}

pub struct Vm<'a, T> {
    prog: &'a Program,
    input: &'a [T],
    pub caps: Vec<usize>,
    regs: Vec<(u32, usize)>,
    stack: Vec<Frame>,
    /// Executed instructions plus characters scanned by single-character loops.
    pub steps: u64,
    budget: u64,
    /// The step budget ran out; every result after that is a failure.
    pub exceeded: bool,
}

impl<'a, T: Copy + Into<u32>> Vm<'a, T> {
    pub fn with_scratch(prog: &'a Program, input: &'a [T], s: Scratch, budget: u64) -> Self {
        let Scratch {
            mut caps,
            mut regs,
            mut stack,
        } = s;
        caps.clear();
        caps.resize((prog.ncaps + 1) * 2, NONE);
        regs.clear();
        regs.resize(prog.nregs, (0, NONE));
        stack.clear();
        Self {
            prog,
            input,
            caps,
            regs,
            stack,
            steps: 0,
            budget,
            exceeded: false,
        }
    }

    pub fn into_scratch(self) -> Scratch {
        Scratch {
            caps: self.caps,
            regs: self.regs,
            stack: self.stack,
        }
    }

    #[inline]
    fn at(&self, i: usize) -> u32 {
        self.input[i].into()
    }

    fn canon(&self, c: u32) -> u32 {
        if self.prog.unicode {
            canon_unicode(c)
        } else {
            canon_nonu(c)
        }
    }

    /// Try a match starting exactly at `start`; returns the end.
    pub fn match_at(&mut self, start: usize) -> Option<usize> {
        self.caps.fill(NONE);
        self.regs.fill((0, NONE));
        self.stack.clear();
        let end = self.run(0, start)?;
        self.caps[0] = start;
        self.caps[1] = end;
        Some(end)
    }

    /// Pop frames down to `depth` (exclusive), restoring captures and registers.
    fn unwind(&mut self, depth: usize) {
        while self.stack.len() > depth {
            match self.stack.pop() {
                Some(Frame::Cap { slot, old }) => self.caps[slot] = old,
                Some(Frame::Reg { reg, count, start }) => self.regs[reg] = (count, start),
                _ => {}
            }
        }
    }

    /// Drop the choice points above the barrier at `depth`, keeping the undo records.
    fn commit(&mut self, depth: usize) {
        let tail = self.stack.split_off(depth);
        for f in tail.into_iter().skip(1) {
            if matches!(f, Frame::Cap { .. } | Frame::Reg { .. }) {
                self.stack.push(f);
            }
        }
    }

    /// Run a sub-program (lookaround or fixed-repeat body) atomically.
    fn sub(&mut self, body: usize, pos: usize) -> Option<usize> {
        let depth = self.stack.len();
        self.stack.push(Frame::Barrier);
        let end = self.run(body, pos)?;
        self.unwind(depth);
        Some(end)
    }

    fn backtrack(&mut self) -> Option<(usize, usize)> {
        let len = self.input.len();
        loop {
            match self.stack.pop()? {
                Frame::Barrier => return None,
                Frame::Choice { pc, pos } => return Some((pc, pos)),
                Frame::Cap { slot, old } => self.caps[slot] = old,
                Frame::Reg { reg, count, start } => self.regs[reg] = (count, start),
                Frame::Rep1G {
                    pc,
                    base,
                    count,
                    min,
                    back,
                } => {
                    let c = count - 1;
                    if c > min {
                        self.stack.push(Frame::Rep1G {
                            pc,
                            base,
                            count: c,
                            min,
                            back,
                        });
                    }
                    return Some((
                        pc,
                        if back {
                            base - c as usize
                        } else {
                            base + c as usize
                        },
                    ));
                }
                Frame::Rep1L {
                    pc,
                    id,
                    base,
                    count,
                    max,
                    back,
                } => {
                    let p = if back {
                        base - count as usize
                    } else {
                        base + count as usize
                    };
                    let set = &self.prog.sets[id];
                    let ok = if back {
                        p > 0 && set.contains(self.at(p - 1))
                    } else {
                        p < len && set.contains(self.at(p))
                    };
                    if ok {
                        let c = count + 1;
                        if c < max {
                            self.stack.push(Frame::Rep1L {
                                pc,
                                id,
                                base,
                                count: c,
                                max,
                                back,
                            });
                        }
                        return Some((pc, if back { p - 1 } else { p + 1 }));
                    }
                }
                Frame::FixedG {
                    pc,
                    base,
                    count,
                    min,
                    width,
                    back,
                } => {
                    let c = count - 1;
                    if c > min {
                        self.stack.push(Frame::FixedG {
                            pc,
                            base,
                            count: c,
                            min,
                            width,
                            back,
                        });
                    }
                    let off = c as usize * width as usize;
                    return Some((pc, if back { base - off } else { base + off }));
                }
                Frame::FixedL {
                    pc,
                    body,
                    base,
                    count,
                    max,
                    width,
                    back,
                } => {
                    let off = count as usize * width as usize;
                    let p = if back { base - off } else { base + off };
                    if let Some(q) = self.sub(body, p) {
                        let c = count + 1;
                        if c < max {
                            self.stack.push(Frame::FixedL {
                                pc,
                                body,
                                base,
                                count: c,
                                max,
                                width,
                                back,
                            });
                        }
                        return Some((pc, q));
                    }
                }
            }
        }
    }

    fn run(&mut self, mut pc: usize, mut pos: usize) -> Option<usize> {
        let len = self.input.len();
        let prog = self.prog;
        loop {
            self.steps += 1;
            if self.steps > self.budget {
                // Out of budget: fail this and every enclosing attempt (no choice points left).
                self.exceeded = true;
                self.stack.clear();
                return None;
            }
            let ok = match &prog.insts[pc] {
                Inst::Char { c, back } => {
                    if *back {
                        if pos > 0 && self.at(pos - 1) == *c {
                            pos -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if pos < len && self.at(pos) == *c {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Set { id, back } => {
                    let set = &prog.sets[*id];
                    if *back {
                        if pos > 0 && set.contains(self.at(pos - 1)) {
                            pos -= 1;
                            pc += 1;
                            true
                        } else {
                            false
                        }
                    } else if pos < len && set.contains(self.at(pos)) {
                        pos += 1;
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Rep1 {
                    id,
                    min,
                    max,
                    greedy,
                    back,
                } => {
                    let set = &prog.sets[*id];
                    let (min, max, back) = (*min, *max, *back);
                    if *greedy {
                        let mut n: u32 = 0;
                        if back {
                            while n < max
                                && pos > n as usize
                                && set.contains(self.at(pos - n as usize - 1))
                            {
                                n += 1;
                            }
                        } else {
                            while n < max
                                && pos + (n as usize) < len
                                && set.contains(self.at(pos + n as usize))
                            {
                                n += 1;
                            }
                        }
                        self.steps += u64::from(n);
                        if n < min {
                            false
                        } else {
                            if n > min {
                                self.stack.push(Frame::Rep1G {
                                    pc: pc + 1,
                                    base: pos,
                                    count: n,
                                    min,
                                    back,
                                });
                            }
                            pos = if back {
                                pos - n as usize
                            } else {
                                pos + n as usize
                            };
                            pc += 1;
                            true
                        }
                    } else {
                        let mut n: u32 = 0;
                        let mut good = true;
                        while n < min {
                            let fits = if back {
                                pos > n as usize && set.contains(self.at(pos - n as usize - 1))
                            } else {
                                pos + (n as usize) < len && set.contains(self.at(pos + n as usize))
                            };
                            if !fits {
                                good = false;
                                break;
                            }
                            n += 1;
                        }
                        if good {
                            if max > min {
                                self.stack.push(Frame::Rep1L {
                                    pc: pc + 1,
                                    id: *id,
                                    base: pos,
                                    count: min,
                                    max,
                                    back,
                                });
                            }
                            pos = if back {
                                pos - min as usize
                            } else {
                                pos + min as usize
                            };
                            pc += 1;
                        }
                        good
                    }
                }
                Inst::Split { a, b } => {
                    self.stack.push(Frame::Choice { pc: *b, pos });
                    pc = *a;
                    true
                }
                Inst::SplitIf { a, b, set, bol } => {
                    let at_bol = match bol {
                        0 => true,
                        1 => pos == 0 || is_lt(self.at(pos - 1)),
                        _ => pos == 0,
                    };
                    if at_bol && pos < len && prog.sets[*set].contains(self.at(pos)) {
                        self.stack.push(Frame::Choice { pc: *b, pos });
                        pc = *a;
                    } else {
                        pc = *b;
                    }
                    true
                }
                Inst::Jmp(t) => {
                    pc = *t;
                    true
                }
                Inst::Save(slot) => {
                    self.stack.push(Frame::Cap {
                        slot: *slot,
                        old: self.caps[*slot],
                    });
                    self.caps[*slot] = pos;
                    pc += 1;
                    true
                }
                Inst::Start { multiline } => {
                    if pos == 0 || (*multiline && is_lt(self.at(pos - 1))) {
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::End { multiline } => {
                    if pos == len || (*multiline && is_lt(self.at(pos))) {
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::WordB { negated, extra } => {
                    let a = pos > 0 && is_word(self.at(pos - 1), *extra);
                    let b = pos < len && is_word(self.at(pos), *extra);
                    if (a != b) != *negated {
                        pc += 1;
                        true
                    } else {
                        false
                    }
                }
                Inst::Backref {
                    groups,
                    back,
                    icase,
                } => {
                    let found = groups
                        .iter()
                        .find(|&&g| self.caps[2 * g] != NONE && self.caps[2 * g + 1] != NONE);
                    match found {
                        None => {
                            pc += 1;
                            true
                        }
                        Some(&g) => {
                            let (s, e) = (self.caps[2 * g], self.caps[2 * g + 1]);
                            let n = e - s;
                            let from = if *back {
                                if pos < n { None } else { Some(pos - n) }
                            } else if pos + n > len {
                                None
                            } else {
                                Some(pos)
                            };
                            match from {
                                None => false,
                                Some(from) => {
                                    let same = (0..n).all(|i| {
                                        let (x, y) = (self.at(s + i), self.at(from + i));
                                        x == y || (*icase && self.canon(x) == self.canon(y))
                                    });
                                    if same {
                                        pos = if *back { from } else { pos + n };
                                        pc += 1;
                                    }
                                    same
                                }
                            }
                        }
                    }
                }
                Inst::Look {
                    body,
                    next,
                    negated,
                } => {
                    let depth = self.stack.len();
                    self.stack.push(Frame::Barrier);
                    let matched = self.run(*body, pos).is_some();
                    match (matched, *negated) {
                        (true, false) => {
                            self.commit(depth);
                            pc = *next;
                            true
                        }
                        (true, true) => {
                            self.unwind(depth);
                            false
                        }
                        (false, false) => false,
                        (false, true) => {
                            pc = *next;
                            true
                        }
                    }
                }
                Inst::Fixed {
                    body,
                    next,
                    width,
                    min,
                    max,
                    greedy,
                    back,
                } => {
                    let (min, max) = (*min, *max);
                    if *greedy {
                        let mut n: u32 = 0;
                        let mut p = pos;
                        while n < max {
                            match self.sub(*body, p) {
                                Some(q) => {
                                    p = q;
                                    n += 1;
                                }
                                None => break,
                            }
                        }
                        if n < min {
                            false
                        } else {
                            if n > min {
                                self.stack.push(Frame::FixedG {
                                    pc: *next,
                                    base: pos,
                                    count: n,
                                    min,
                                    width: *width,
                                    back: *back,
                                });
                            }
                            pos = p;
                            pc = *next;
                            true
                        }
                    } else {
                        let mut p = pos;
                        let mut good = true;
                        for _ in 0..min {
                            match self.sub(*body, p) {
                                Some(q) => p = q,
                                None => {
                                    good = false;
                                    break;
                                }
                            }
                        }
                        if good {
                            if max > min {
                                self.stack.push(Frame::FixedL {
                                    pc: *next,
                                    body: *body,
                                    base: pos,
                                    count: min,
                                    max,
                                    width: *width,
                                    back: *back,
                                });
                            }
                            pos = p;
                            pc = *next;
                        }
                        good
                    }
                }
                Inst::RepStart { reg } => {
                    let (count, start) = self.regs[*reg];
                    self.stack.push(Frame::Reg {
                        reg: *reg,
                        count,
                        start,
                    });
                    self.regs[*reg] = (0, NONE);
                    pc += 1;
                    true
                }
                Inst::RepLoop {
                    reg,
                    min,
                    max,
                    greedy,
                    body,
                    exit,
                } => {
                    let cnt = self.regs[*reg].0;
                    if cnt < *min {
                        pc = *body;
                    } else if cnt >= *max {
                        pc = *exit;
                    } else if *greedy {
                        self.stack.push(Frame::Choice { pc: *exit, pos });
                        pc = *body;
                    } else {
                        self.stack.push(Frame::Choice { pc: *body, pos });
                        pc = *exit;
                    }
                    true
                }
                Inst::RepBody { reg, lo, hi } => {
                    let (count, start) = self.regs[*reg];
                    self.stack.push(Frame::Reg {
                        reg: *reg,
                        count,
                        start,
                    });
                    self.regs[*reg].1 = pos;
                    for g in *lo..*hi {
                        for slot in [2 * g, 2 * g + 1] {
                            if self.caps[slot] != NONE {
                                self.stack.push(Frame::Cap {
                                    slot,
                                    old: self.caps[slot],
                                });
                                self.caps[slot] = NONE;
                            }
                        }
                    }
                    pc += 1;
                    true
                }
                Inst::RepEnd { reg, min, head } => {
                    let (cnt, start) = self.regs[*reg];
                    if cnt >= *min && pos == start {
                        false
                    } else {
                        self.stack.push(Frame::Reg {
                            reg: *reg,
                            count: cnt,
                            start,
                        });
                        self.regs[*reg].0 = cnt + 1;
                        pc = *head;
                        true
                    }
                }
                Inst::Succeed | Inst::Match => return Some(pos),
            };
            if !ok {
                let (p, q) = self.backtrack()?;
                pc = p;
                pos = q;
            }
        }
    }
}
