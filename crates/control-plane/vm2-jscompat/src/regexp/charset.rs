//! Character sets over UTF-16 code units (non-unicode patterns) or code points (`u` flag), with the
//! two ECMAScript case-insensitive canonicalizations.

use std::collections::HashMap;
use std::sync::LazyLock;

use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, HirKind};

/// Sorted, merged, inclusive ranges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CharSet {
    ranges: Vec<(u32, u32)>,
}

impl CharSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn single(c: u32) -> Self {
        Self {
            ranges: vec![(c, c)],
        }
    }

    pub fn from_ranges(ranges: &[(u32, u32)]) -> Self {
        let mut s = Self::new();
        for &(a, b) in ranges {
            s.add_range(a, b);
        }
        s
    }

    pub fn ranges(&self) -> &[(u32, u32)] {
        &self.ranges
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn add(&mut self, c: u32) {
        self.add_range(c, c);
    }

    pub fn add_range(&mut self, a: u32, b: u32) {
        debug_assert!(a <= b);
        let idx = self
            .ranges
            .partition_point(|&(_, hi)| hi.saturating_add(1) < a);
        let mut lo = a;
        let mut hi = b;
        let mut end = idx;
        while end < self.ranges.len() && self.ranges[end].0 <= hi.saturating_add(1) {
            lo = lo.min(self.ranges[end].0);
            hi = hi.max(self.ranges[end].1);
            end += 1;
        }
        self.ranges.splice(idx..end, [(lo, hi)]);
    }

    pub fn add_set(&mut self, other: &CharSet) {
        if other.ranges.len() <= 4 {
            for &(a, b) in &other.ranges {
                self.add_range(a, b);
            }
            return;
        }
        // Linear merge of two sorted range lists (large Unicode classes).
        let mut out: Vec<(u32, u32)> = Vec::with_capacity(self.ranges.len() + other.ranges.len());
        let (mut i, mut j) = (0, 0);
        while i < self.ranges.len() || j < other.ranges.len() {
            let next = if j >= other.ranges.len()
                || (i < self.ranges.len() && self.ranges[i].0 <= other.ranges[j].0)
            {
                i += 1;
                self.ranges[i - 1]
            } else {
                j += 1;
                other.ranges[j - 1]
            };
            match out.last_mut() {
                Some(last) if next.0 <= last.1.saturating_add(1) => last.1 = last.1.max(next.1),
                _ => out.push(next),
            }
        }
        self.ranges = out;
    }

    pub fn contains(&self, c: u32) -> bool {
        let idx = self.ranges.partition_point(|&(_, hi)| hi < c);
        idx < self.ranges.len() && self.ranges[idx].0 <= c
    }

    /// Complement within `0..=max`.
    pub fn negate(&self, max: u32) -> CharSet {
        let mut out = Vec::new();
        let mut next = 0u32;
        for &(a, b) in &self.ranges {
            if a > max {
                break;
            }
            if a > next {
                out.push((next, a - 1));
            }
            next = b.saturating_add(1);
        }
        if next <= max {
            out.push((next, max));
        }
        CharSet { ranges: out }
    }
}

pub const DIGIT: &[(u32, u32)] = &[(0x30, 0x39)];
pub const WORD: &[(u32, u32)] = &[(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)];
pub const SPACE: &[(u32, u32)] = &[
    (0x09, 0x0D),
    (0x20, 0x20),
    (0xA0, 0xA0),
    (0x1680, 0x1680),
    (0x2000, 0x200A),
    (0x2028, 0x2029),
    (0x202F, 0x202F),
    (0x205F, 0x205F),
    (0x3000, 0x3000),
    (0xFEFF, 0xFEFF),
];
pub const LINE_TERMINATORS: &[(u32, u32)] = &[(0x0A, 0x0A), (0x0D, 0x0D), (0x2028, 0x2029)];

/// Non-unicode `Canonicalize`: `toUpperCase` of the single unit, unless that is not one unit or
/// maps a non-ASCII unit into ASCII.
fn canon_nonu_compute(c: u32) -> u32 {
    let Some(ch) = char::from_u32(c) else {
        return c;
    };
    let mut up = ch.to_uppercase();
    let (Some(first), None) = (up.next(), up.next()) else {
        return c;
    };
    let u = first as u32;
    if u > 0xFFFF || (c >= 128 && u < 128) {
        c
    } else {
        u
    }
}

struct NonUnicodeFold {
    canon: Vec<u16>,
    /// Units whose equivalence class has more than one member, sorted.
    cased: Vec<u16>,
    classes: HashMap<u16, Vec<u16>>,
}

static NONU_FOLD: LazyLock<NonUnicodeFold> = LazyLock::new(|| {
    let canon: Vec<u16> = (0u32..=0xFFFF)
        .map(|c| canon_nonu_compute(c) as u16)
        .collect();
    let mut classes: HashMap<u16, Vec<u16>> = HashMap::new();
    for (c, &k) in canon.iter().enumerate() {
        classes.entry(k).or_default().push(c as u16);
    }
    classes.retain(|_, v| v.len() > 1);
    let mut cased: Vec<u16> = classes.values().flatten().copied().collect();
    cased.sort_unstable();
    NonUnicodeFold {
        canon,
        cased,
        classes,
    }
});

/// Non-unicode canonical form of a code unit.
pub fn canon_nonu(c: u32) -> u32 {
    if c > 0xFFFF {
        c
    } else {
        NONU_FOLD.canon[c as usize] as u32
    }
}

/// Unicode-mode canonical form: simple case folding.
pub fn canon_unicode(c: u32) -> u32 {
    let Some(ch) = char::from_u32(c) else {
        return c;
    };
    let mut cls = ClassUnicode::new([ClassUnicodeRange::new(ch, ch)]);
    cls.case_fold_simple();
    // The simple case folding of ch is the member of its orbit that CaseFolding.txt maps to;
    // every member of the orbit folds to the same code point, so the smallest lowercase-like
    // representative is stable. Use the minimum as the canonical key.
    cls.iter().map(|r| r.start() as u32).min().unwrap_or(c)
}

/// Close `set` under the case-insensitive equivalence of the pattern mode.
pub fn case_close(set: &CharSet, unicode: bool) -> CharSet {
    if unicode {
        let mut out = set.clone();
        let mut ranges = Vec::new();
        for &(a, b) in set.ranges() {
            // ClassUnicodeRange needs chars: skip the surrogate block.
            if a < 0xD800 {
                ranges.push(ClassUnicodeRange::new(
                    char::from_u32(a).expect("below surrogates"),
                    char::from_u32(b.min(0xD7FF)).expect("below surrogates"),
                ));
            }
            if b > 0xDFFF {
                let lo = a.max(0xE000);
                ranges.push(ClassUnicodeRange::new(
                    char::from_u32(lo).expect("above surrogates"),
                    char::from_u32(b).expect("valid scalar"),
                ));
            }
        }
        let mut cls = ClassUnicode::new(ranges);
        cls.case_fold_simple();
        for r in cls.iter() {
            out.add_range(r.start() as u32, r.end() as u32);
        }
        out
    } else {
        let fold = &*NONU_FOLD;
        let mut out = set.clone();
        let size: u64 = set
            .ranges()
            .iter()
            .map(|&(a, b)| u64::from(b.min(0xFFFF)).saturating_sub(u64::from(a)) + 1)
            .sum();
        if size <= 512 {
            // Small sets (single characters, short classes): look up each member's class.
            for &(a, b) in set.ranges() {
                for c in a..=b.min(0xFFFF) {
                    if let Some(members) = fold.classes.get(&fold.canon[c as usize]) {
                        for &m in members {
                            out.add(u32::from(m));
                        }
                    }
                }
            }
            return out;
        }
        for &u in &fold.cased {
            if !set.contains(u as u32) {
                continue;
            }
            if let Some(members) = fold.classes.get(&fold.canon[u as usize]) {
                for &m in members {
                    out.add(m as u32);
                }
            }
        }
        out
    }
}

/// `\p{...}` for unicode-mode patterns, resolved through regex-syntax's Unicode tables.
pub fn unicode_property(name: &str, negated: bool) -> Option<CharSet> {
    let pattern = format!("\\p{{{name}}}");
    let hir = regex_syntax::ParserBuilder::new()
        .build()
        .parse(&pattern)
        .ok()?;
    let HirKind::Class(Class::Unicode(cls)) = hir.kind() else {
        return None;
    };
    let mut set = CharSet::new();
    for r in cls.iter() {
        set.add_range(r.start() as u32, r.end() as u32);
    }
    Some(if negated { set.negate(0x10FFFF) } else { set })
}

/// Fast membership: ASCII bitmap plus binary search.
#[derive(Clone, Debug)]
pub struct Matcher {
    ascii: [u64; 2],
    ranges: Box<[(u32, u32)]>,
    /// Highest member (0 for the empty set): most sets are ASCII-only, most text is not.
    max: u32,
}

impl Matcher {
    pub fn new(set: &CharSet) -> Self {
        let mut ascii = [0u64; 2];
        for &(a, b) in set.ranges() {
            for c in a..=b.min(127) {
                ascii[(c >> 6) as usize] |= 1 << (c & 63);
            }
        }
        Self {
            ascii,
            ranges: set.ranges().into(),
            max: set.ranges().last().map_or(0, |r| r.1),
        }
    }

    #[inline]
    pub fn contains(&self, c: u32) -> bool {
        if c < 128 {
            return self.ascii[(c >> 6) as usize] & (1 << (c & 63)) != 0;
        }
        if c > self.max {
            return false;
        }
        let idx = self.ranges.partition_point(|&(_, hi)| hi < c);
        idx < self.ranges.len() && self.ranges[idx].0 <= c
    }
}

/// A character set with an O(1) lookup for every BMP character (an 8 KiB bitmap), for the search
/// prefilter where every input position is tested; characters above U+FFFF fall back to ranges.
pub struct DenseSet {
    bmp: Box<[u64; 1024]>,
    astral: Box<[(u32, u32)]>,
}

impl DenseSet {
    pub fn new(set: &CharSet) -> Self {
        let mut bmp = Box::new([0u64; 1024]);
        let mut astral = Vec::new();
        for &(a, b) in set.ranges() {
            if a <= 0xFFFF {
                let hi = b.min(0xFFFF);
                let (mut c, end) = (a, hi);
                while c <= end {
                    let word = (c >> 6) as usize;
                    let bit = c & 63;
                    if bit == 0 && end - c >= 63 {
                        bmp[word] = u64::MAX;
                        c += 64;
                    } else {
                        bmp[word] |= 1 << bit;
                        c += 1;
                    }
                }
            }
            if b > 0xFFFF {
                astral.push((a.max(0x10000), b));
            }
        }
        Self {
            bmp,
            astral: astral.into(),
        }
    }

    #[inline(always)]
    pub fn contains(&self, c: u32) -> bool {
        if c <= 0xFFFF {
            return self.bmp[(c >> 6) as usize] >> (c & 63) & 1 != 0;
        }
        let idx = self.astral.partition_point(|&(_, hi)| hi < c);
        idx < self.astral.len() && self.astral[idx].0 <= c
    }
}
