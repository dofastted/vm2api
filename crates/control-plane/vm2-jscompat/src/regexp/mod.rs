//! A JavaScript (V8 / ECMAScript 2025) regular-expression engine over UTF-16 code units.
//!
//! Why not the `regex` / `fancy-regex` crates: the review code and the operator's hard rules are
//! JavaScript regexes evaluated by V8, and the verdicts must not move. Without the `u` flag a JS
//! regex works on UTF-16 code units (an emoji is two "characters" for `.`/`[^x]{n}`), `\s` and
//! `\b`/`\w` have JS definitions, `/i` uses the `toUpperCase` canonicalization (ſ ≠ s, K ≠ k),
//! lookbehind may be variable-length, and Annex B accepts syntax that Rust rejects (`]`, `{`,
//! `\8`, octal escapes, `\c`). This engine implements those semantics directly: a parser for the
//! Annex B grammar, case closure per the spec, and a backtracking matcher (same worst-case shape
//! as V8's irregexp, explicit stack so deep inputs cannot overflow the Rust stack).
//!
//! Search speed: a prefix prefilter (the per-offset character sets of the first up to eight
//! characters every match must start with, scanned with a constant Boyer-Moore-style skip like
//! V8's lookahead), line-start candidates for a leading `^` under `m`, alternatives guarded by
//! their first-character set, reusable executor buffers and inline captures. All of these only
//! skip start positions or branches that provably cannot match, so results equal the plain
//! backtracker's (and V8's) — checked by the regex goldens.
//!
//! Step budget: see [`limit`]. No limit unless the caller opens a [`with_step_limit`] scope or
//! passes one ([`Regex::try_exec_at`], [`Regex::try_find_all`]).

mod charset;
mod engine;
pub mod limit;
mod parse;

pub use limit::{
    RULE_STEP_LIMIT, StepLimit, StepLimitExceeded, StepStats, with_step_limit, with_step_stats,
};
pub use parse::SyntaxError;

use crate::string::JsString;
use engine::{NONE, Program, Scratch, Unit, Vm, is_lt};

/// Per-search state: reusable executor buffers and the step budget of the current search.
struct Search {
    scratch: Scratch,
    /// Steps one search may take (`u64::MAX` = unlimited).
    limit: Option<StepLimit>,
}

impl Search {
    fn new() -> Self {
        Self {
            scratch: Scratch::default(),
            limit: None,
        }
    }

    fn budget(&self, len: usize) -> u64 {
        match self.limit.or_else(limit::current) {
            Some(l) => l.for_len(len),
            None => u64::MAX,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags {
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    pub dot_all: bool,
    pub unicode: bool,
    pub sticky: bool,
    pub has_indices: bool,
}

impl Flags {
    pub fn parse(flags: &str) -> Result<Flags, SyntaxError> {
        let mut f = Flags::default();
        for c in flags.chars() {
            let slot = match c {
                'g' => &mut f.global,
                'i' => &mut f.ignore_case,
                'm' => &mut f.multiline,
                's' => &mut f.dot_all,
                'u' => &mut f.unicode,
                'y' => &mut f.sticky,
                'd' => &mut f.has_indices,
                _ => {
                    return Err(SyntaxError(format!(
                        "Invalid flags supplied to RegExp constructor '{flags}'"
                    )));
                }
            };
            if *slot {
                return Err(SyntaxError(format!(
                    "Invalid flags supplied to RegExp constructor '{flags}'"
                )));
            }
            *slot = true;
        }
        Ok(f)
    }
}

/// Capture positions, inline for up to two groups (no allocation per match for the common case).
#[derive(Clone)]
enum Caps {
    Inline { n: u8, v: [usize; 6] },
    Heap(Vec<usize>),
}

impl Caps {
    fn from_slice(caps: &[usize]) -> Self {
        if caps.len() <= 6 {
            let mut v = [NONE; 6];
            v[..caps.len()].copy_from_slice(caps);
            Caps::Inline {
                n: caps.len() as u8,
                v,
            }
        } else {
            Caps::Heap(caps.to_vec())
        }
    }

    fn from_iter(it: impl ExactSizeIterator<Item = usize>) -> Self {
        let n = it.len();
        if n <= 6 {
            let mut v = [NONE; 6];
            for (slot, c) in v.iter_mut().zip(it) {
                *slot = c;
            }
            Caps::Inline { n: n as u8, v }
        } else {
            Caps::Heap(it.collect())
        }
    }

    fn as_slice(&self) -> &[usize] {
        match self {
            Caps::Inline { n, v } => &v[..usize::from(*n)],
            Caps::Heap(v) => v,
        }
    }
}

impl std::fmt::Debug for Caps {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl PartialEq for Caps {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for Caps {}

/// One match; positions are UTF-16 indices into the searched string.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Match {
    caps: Caps,
}

impl Match {
    pub fn start(&self) -> usize {
        self.caps.as_slice()[0]
    }

    pub fn end(&self) -> usize {
        self.caps.as_slice()[1]
    }

    /// Group `i` span, `None` when the group did not participate.
    pub fn group(&self, i: usize) -> Option<(usize, usize)> {
        let caps = self.caps.as_slice();
        let (s, e) = (*caps.get(2 * i)?, *caps.get(2 * i + 1)?);
        if s == NONE || e == NONE {
            None
        } else {
            Some((s, e))
        }
    }

    pub fn get<'s>(&self, input: &'s [u16], i: usize) -> Option<&'s [u16]> {
        self.group(i).map(|(s, e)| &input[s..e])
    }

    /// `match[0]`.
    pub fn text<'s>(&self, input: &'s [u16]) -> &'s [u16] {
        &input[self.start()..self.end()]
    }

    pub fn group_count(&self) -> usize {
        self.caps.as_slice().len() / 2 - 1
    }
}

pub struct Regex {
    prog: Program,
    flags: Flags,
    names: Vec<(Vec<u32>, usize)>,
    source: JsString,
}

/// Code-point view of a UTF-16 string for `u` patterns.
struct Points {
    cps: Vec<u32>,
    /// Unit index of each code point, plus the total length at the end.
    units: Vec<usize>,
}

impl Points {
    fn new(s: &[u16]) -> Self {
        let mut cps = Vec::with_capacity(s.len());
        let mut units = Vec::with_capacity(s.len() + 1);
        let mut i = 0;
        while i < s.len() {
            units.push(i);
            let c = s[i] as u32;
            if (0xD800..=0xDBFF).contains(&c)
                && i + 1 < s.len()
                && (0xDC00..=0xDFFF).contains(&(s[i + 1] as u32))
            {
                cps.push(0x10000 + ((c - 0xD800) << 10) + (s[i + 1] as u32 - 0xDC00));
                i += 2;
            } else {
                cps.push(c);
                i += 1;
            }
        }
        units.push(s.len());
        Self { cps, units }
    }

    fn cp_index(&self, unit: usize) -> usize {
        self.units.partition_point(|&u| u < unit)
    }
}

impl Regex {
    /// `new RegExp(pattern, flags)`.
    pub fn new(pattern: &str, flags: &str) -> Result<Regex, SyntaxError> {
        let units: Vec<u16> = pattern.encode_utf16().collect();
        Self::from_units(&units, flags)
    }

    /// `new RegExp(source, flags)` where the source is a JS string (may hold lone surrogates).
    pub fn from_units(pattern: &[u16], flags: &str) -> Result<Regex, SyntaxError> {
        let flags = Flags::parse(flags)?;
        let src: Vec<u32> = if flags.unicode {
            crate::string::code_points(pattern)
        } else {
            pattern.iter().map(|&c| c as u32).collect()
        };
        let parsed = parse::parse(&src, flags.unicode)?;
        let mut bits = 0u8;
        if flags.ignore_case {
            bits |= parse::FLAG_I;
        }
        if flags.multiline {
            bits |= parse::FLAG_M;
        }
        if flags.dot_all {
            bits |= parse::FLAG_S;
        }
        let prog = engine::compile(&parsed.node, bits, flags.unicode, parsed.ncaps);
        Ok(Regex {
            prog,
            flags,
            names: parsed.names,
            source: pattern.to_vec(),
        })
    }

    pub fn flags(&self) -> Flags {
        self.flags
    }

    /// `re.source` as given (the constructor input).
    pub fn source(&self) -> &[u16] {
        &self.source
    }

    /// Where the next match attempt can start at or after `s` (`None`: no match can start in
    /// `s..=len`). Candidates are filtered by the prefix prefilter (or the first-character set)
    /// and, for a leading multiline `^`, by line starts. Skipped positions provably cannot start
    /// a match, so the leftmost match is unchanged.
    fn candidate<T: Unit>(&self, input: &[T], mut s: usize, sticky: bool) -> Option<usize> {
        let prog = &self.prog;
        let len = input.len();
        if prog.anchored && s > 0 {
            return None;
        }
        if sticky {
            let ok = match (&prog.prefilter, &prog.first) {
                (Some(pf), _) => pf.admits(input, s),
                (None, Some(first)) => s < len && first.contains(input[s].into()),
                (None, None) => true,
            };
            return ok.then_some(s);
        }
        loop {
            if prog.line_start {
                while s <= len && s > 0 && !is_lt(input[s - 1].into()) {
                    s += 1;
                }
                if s > len {
                    return None;
                }
                let ok = match (&prog.prefilter, &prog.first) {
                    (Some(pf), _) => pf.admits(input, s),
                    (None, Some(first)) => s < len && first.contains(input[s].into()),
                    (None, None) => true,
                };
                if ok {
                    return Some(s);
                }
                s += 1;
                continue;
            }
            return match (&prog.prefilter, &prog.first) {
                (Some(pf), _) => pf.next(input, s),
                (None, Some(first)) => {
                    while s < len && !first.contains(input[s].into()) {
                        s += 1;
                    }
                    (s < len).then_some(s)
                }
                (None, None) => Some(s),
            };
        }
    }

    fn search_in<T: Unit>(
        &self,
        input: &[T],
        start: usize,
        sticky: bool,
        search: &mut Search,
        budget: u64,
    ) -> Result<Option<Caps>, StepLimitExceeded> {
        let len = input.len();
        let mut vm = Vm::with_scratch(
            &self.prog,
            input,
            std::mem::take(&mut search.scratch),
            budget,
        );
        let mut s = start;
        let mut found = None;
        while s <= len {
            let Some(at) = self.candidate(input, s, sticky) else {
                break;
            };
            s = at;
            if vm.match_at(s).is_some() {
                found = Some(Caps::from_slice(&vm.caps));
                break;
            }
            if vm.exceeded || sticky || self.prog.anchored {
                break;
            }
            s += 1;
        }
        let (steps, exceeded) = (vm.steps, vm.exceeded);
        search.scratch = vm.into_scratch();
        limit::record(steps, len, exceeded, search.limit.is_none());
        if exceeded {
            return Err(StepLimitExceeded { steps });
        }
        Ok(found)
    }

    fn exec_impl(
        &self,
        s: &[u16],
        last_index: usize,
        sticky: bool,
        points: Option<&Points>,
        search: &mut Search,
    ) -> Result<Option<Match>, StepLimitExceeded> {
        if last_index > s.len() {
            return Ok(None);
        }
        if limit::tripped() {
            return Err(StepLimitExceeded { steps: 0 });
        }
        let budget = search.budget(s.len());
        match points {
            None => Ok(self
                .search_in(s, last_index, sticky, search, budget)?
                .map(|caps| Match { caps })),
            Some(p) => self.search_unicode(s, p, last_index, sticky, search, budget),
        }
    }

    /// `u` search. V8's scan loop visits every code-unit position, so a match may also start in
    /// the middle of a surrogate pair. There every character read (forward or backward) fails,
    /// `\b`/`^`/`$` are false and `\B` is true, so only a zero-width match can succeed; it is
    /// run on a two-element sentinel input that reproduces exactly that. With `g`/`y` and a
    /// `lastIndex` inside a pair, V8 first steps back to the lead surrogate
    /// (`OptionallyStepBackToLeadSurrogate`).
    fn search_unicode(
        &self,
        s: &[u16],
        p: &Points,
        last_index: usize,
        sticky: bool,
        search: &mut Search,
        budget: u64,
    ) -> Result<Option<Match>, StepLimitExceeded> {
        // V8 compiles the step-back into global and sticky `u` regexes only.
        let step_back = self.flags.global || self.flags.sticky;
        let is_mid = |u: usize| {
            u > 0
                && u < s.len()
                && (0xD800..=0xDBFF).contains(&s[u - 1])
                && (0xDC00..=0xDFFF).contains(&s[u])
        };
        // With a prefilter every match is at least one character long, so no zero-width match
        // can start inside a surrogate pair either.
        let may_be_empty =
            self.prog.first.is_none() && !self.prog.anchored && self.prog.prefilter.is_none();
        let mut vm = Vm::with_scratch(
            &self.prog,
            &p.cps,
            std::mem::take(&mut search.scratch),
            budget,
        );
        let map = |caps: &[usize]| Match {
            caps: Caps::from_iter(
                caps.iter()
                    .map(|&c| if c == NONE { NONE } else { p.units[c] }),
            ),
        };
        let try_at = |vm: &mut Vm<u32>, k: usize| -> Option<Match> {
            if self.prog.anchored && k > 0 {
                return None;
            }
            if let Some(first) = &self.prog.first {
                if k >= p.cps.len() || !first.contains(p.cps[k]) {
                    return None;
                }
            }
            vm.match_at(k).map(|_| map(&vm.caps))
        };
        let mut extra_steps = 0u64;
        let mut try_mid = |u: usize, used: u64| -> Result<Option<Match>, u64> {
            if !may_be_empty {
                return Ok(None);
            }
            const NOTHING: [u32; 2] = [0x11_0000, 0x11_0000];
            let mut mid = Vm::with_scratch(
                &self.prog,
                &NOTHING[..],
                Scratch::default(),
                budget.saturating_sub(used),
            );
            let found = mid.match_at(1);
            extra_steps += mid.steps;
            if mid.exceeded {
                return Err(mid.steps);
            }
            Ok(found.map(|_| Match {
                caps: Caps::from_iter(mid.caps.iter().map(|&c| if c == NONE { NONE } else { u })),
            }))
        };
        let mut result: Result<Option<Match>, ()> = Ok(None);
        let mut k = p.cp_index(last_index);
        'search: {
            if is_mid(last_index) {
                if step_back {
                    if let Some(m) = try_at(&mut vm, k - 1) {
                        result = Ok(Some(m));
                        break 'search;
                    }
                    if vm.exceeded {
                        result = Err(());
                        break 'search;
                    }
                    if sticky {
                        break 'search;
                    }
                }
                match try_mid(last_index, vm.steps) {
                    Ok(Some(m)) => {
                        result = Ok(Some(m));
                        break 'search;
                    }
                    Err(_) => {
                        result = Err(());
                        break 'search;
                    }
                    Ok(None) => {}
                }
                if sticky {
                    break 'search;
                }
            }
            while k <= p.cps.len() {
                if !sticky {
                    if let Some(pf) = &self.prog.prefilter {
                        match pf.next(&p.cps, k) {
                            Some(t) => k = t,
                            None => break 'search,
                        }
                    }
                }
                if let Some(m) = try_at(&mut vm, k) {
                    result = Ok(Some(m));
                    break 'search;
                }
                if vm.exceeded {
                    result = Err(());
                    break 'search;
                }
                if sticky || (self.prog.anchored && k > 0) {
                    break 'search;
                }
                if k < p.cps.len() && p.units[k + 1] - p.units[k] == 2 {
                    match try_mid(p.units[k] + 1, vm.steps) {
                        Ok(Some(m)) => {
                            result = Ok(Some(m));
                            break 'search;
                        }
                        Err(_) => {
                            result = Err(());
                            break 'search;
                        }
                        Ok(None) => {}
                    }
                }
                k += 1;
            }
        }
        let steps = vm.steps + extra_steps;
        search.scratch = vm.into_scratch();
        limit::record(steps, s.len(), result.is_err(), search.limit.is_none());
        result.map_err(|()| StepLimitExceeded { steps })
    }

    fn points(&self, s: &[u16]) -> Option<Points> {
        self.flags.unicode.then(|| Points::new(s))
    }

    /// `RegExpBuiltinExec` with `lastIndex = last_index` (sticky flag honoured). Inside
    /// [`with_step_limit`] a search that runs out of steps reports no match and poisons the
    /// scope (the scope returns [`StepLimitExceeded`]).
    pub fn exec_at(&self, s: &[u16], last_index: usize) -> Option<Match> {
        let p = self.points(s);
        self.exec_impl(
            s,
            last_index,
            self.flags.sticky,
            p.as_ref(),
            &mut Search::new(),
        )
        .ok()
        .flatten()
    }

    /// [`Regex::exec_at`] with an explicit step budget for this one search (independent of any
    /// [`with_step_limit`] scope's limit, but a poisoned scope still fails it).
    pub fn try_exec_at(
        &self,
        s: &[u16],
        last_index: usize,
        limit: StepLimit,
    ) -> Result<Option<Match>, StepLimitExceeded> {
        let p = self.points(s);
        let mut search = Search::new();
        search.limit = Some(limit);
        self.exec_impl(s, last_index, self.flags.sticky, p.as_ref(), &mut search)
    }

    /// Every match like [`Regex::iter`], each search with the step budget `limit`; stops at the
    /// first [`StepLimitExceeded`].
    pub fn try_find_all(
        &self,
        s: &[u16],
        limit: StepLimit,
    ) -> Result<Vec<Match>, StepLimitExceeded> {
        let mut it = self.iter(s);
        it.search.limit = Some(limit);
        let mut out = Vec::new();
        while let Some(m) = it.next_result()? {
            out.push(m);
        }
        Ok(out)
    }

    /// `re.test(s)` / `re.exec(s)` on a regex whose `lastIndex` is 0.
    pub fn find(&self, s: &[u16]) -> Option<Match> {
        self.exec_at(s, 0)
    }

    pub fn is_match(&self, s: &[u16]) -> bool {
        self.find(s).is_some()
    }

    /// `s.search(re)`.
    pub fn search(&self, s: &[u16]) -> Option<usize> {
        self.exec_at(s, 0).map(|m| m.start())
    }

    fn advance(&self, s: &[u16], i: usize) -> usize {
        if self.flags.unicode
            && i + 1 < s.len()
            && (0xD800..=0xDBFF).contains(&s[i])
            && (0xDC00..=0xDFFF).contains(&s[i + 1])
        {
            i + 2
        } else {
            i + 1
        }
    }

    /// Every match, as `s.matchAll(re)` / `s.match(re_g)` / a global replace iterate them.
    pub fn find_all(&self, s: &[u16]) -> Vec<Match> {
        self.iter(s).collect()
    }

    /// `re.test(s)` for a regex without `g`/`y` (or with `lastIndex` 0).
    pub fn test(&self, s: &[u16]) -> bool {
        self.find(s).is_some()
    }

    /// Lazy `s.matchAll(re)` (stop early without computing later matches).
    pub fn iter<'r, 's>(&'r self, s: &'s [u16]) -> Matches<'r, 's> {
        Matches {
            re: self,
            s,
            points: self.points(s),
            last: 0,
            done: false,
            search: Search::new(),
        }
    }

    /// `s.replace(re, fn)`: all matches when global, else the first.
    pub fn replace_with(&self, s: &[u16], mut f: impl FnMut(&Match) -> JsString) -> JsString {
        let matches = if self.flags.global {
            self.find_all(s)
        } else {
            self.find(s).into_iter().collect()
        };
        if matches.is_empty() {
            return s.to_vec();
        }
        let mut out = Vec::with_capacity(s.len());
        let mut next = 0;
        for m in &matches {
            if m.start() < next {
                continue;
            }
            out.extend_from_slice(&s[next..m.start()]);
            out.extend(f(m));
            next = m.end();
        }
        out.extend_from_slice(&s[next..]);
        out
    }

    /// `s.replace(re, replacement)` with `$` substitution patterns.
    pub fn replace(&self, s: &[u16], replacement: &[u16]) -> JsString {
        if !replacement.contains(&(b'$' as u16)) {
            return self.replace_with(s, |_| replacement.to_vec());
        }
        self.replace_with(s, |m| self.substitution(s, m, replacement))
    }

    fn substitution(&self, s: &[u16], m: &Match, rep: &[u16]) -> JsString {
        let m_count = m.group_count();
        let mut out = Vec::new();
        let mut i = 0;
        let digit = |c: u16| (48..=57).contains(&c);
        while i < rep.len() {
            let c = rep[i];
            if c != b'$' as u16 || i + 1 >= rep.len() {
                out.push(c);
                i += 1;
                continue;
            }
            let n = rep[i + 1];
            match n {
                0x24 => {
                    out.push(0x24);
                    i += 2;
                }
                0x26 => {
                    out.extend_from_slice(m.text(s));
                    i += 2;
                }
                0x60 => {
                    out.extend_from_slice(&s[..m.start()]);
                    i += 2;
                }
                0x27 => {
                    out.extend_from_slice(&s[m.end()..]);
                    i += 2;
                }
                _ if digit(n) => {
                    let one = (n - 48) as usize;
                    let two = rep
                        .get(i + 2)
                        .filter(|&&d| digit(d))
                        .map(|&d| one * 10 + (d - 48) as usize);
                    if let Some(k) = two.filter(|&k| k >= 1 && k <= m_count) {
                        out.extend_from_slice(m.get(s, k).unwrap_or(&[]));
                        i += 3;
                    } else if one >= 1 && one <= m_count {
                        out.extend_from_slice(m.get(s, one).unwrap_or(&[]));
                        i += 2;
                    } else {
                        out.push(c);
                        i += 1;
                    }
                }
                0x3C if !self.names.is_empty() => {
                    let close = rep[i + 2..].iter().position(|&x| x == b'>' as u16);
                    match close {
                        None => {
                            out.push(c);
                            i += 1;
                        }
                        Some(off) => {
                            let name: Vec<u32> =
                                crate::string::code_points(&rep[i + 2..i + 2 + off]);
                            let group = self
                                .names
                                .iter()
                                .filter(|(n, _)| *n == name)
                                .find_map(|(_, g)| m.get(s, *g));
                            out.extend_from_slice(group.unwrap_or(&[]));
                            i += 3 + off;
                        }
                    }
                }
                _ => {
                    out.push(c);
                    i += 1;
                }
            }
        }
        out
    }

    /// `s.split(re)` (no limit), as V8's fast path (`RegExpPrototypeSplitBody`) runs it: repeated
    /// non-sticky searches, an empty match at the search position advances by one code unit (one
    /// code point with `u`). Captures are spliced in; a non-participating one is `None`. For
    /// patterns V8 runs on the fast path this equals the spec's sticky loop except with `u`,
    /// where the search can also stop inside a surrogate pair.
    pub fn split(&self, s: &[u16]) -> Vec<Option<JsString>> {
        let p = self.points(s);
        let mut search = Search::new();
        let size = s.len();
        if size == 0 {
            return if self
                .exec_impl(s, 0, false, p.as_ref(), &mut search)
                .ok()
                .flatten()
                .is_some()
            {
                Vec::new()
            } else {
                vec![Some(Vec::new())]
            };
        }
        let mut out = Vec::new();
        let mut last = 0;
        let mut next = 0;
        while next < size {
            let Some(m) = self
                .exec_impl(s, next, false, p.as_ref(), &mut search)
                .ok()
                .flatten()
            else {
                break;
            };
            if m.start() == size {
                break;
            }
            if m.end() == next && m.end() == last {
                next = self.advance(s, next);
                continue;
            }
            out.push(Some(s[last..m.start()].to_vec()));
            for g in 1..=m.group_count() {
                out.push(m.get(s, g).map(<[u16]>::to_vec));
            }
            last = m.end();
            next = m.end();
        }
        out.push(Some(s[last..].to_vec()));
        out
    }

    /// `s.split(re)` for patterns without capturing groups.
    pub fn split_plain(&self, s: &[u16]) -> Vec<JsString> {
        self.split(s)
            .into_iter()
            .map(Option::unwrap_or_default)
            .collect()
    }
}

/// Iterator returned by [`Regex::iter`] (executor buffers reused across matches).
pub struct Matches<'r, 's> {
    re: &'r Regex,
    s: &'s [u16],
    points: Option<Points>,
    last: usize,
    done: bool,
    search: Search,
}

impl Matches<'_, '_> {
    fn next_result(&mut self) -> Result<Option<Match>, StepLimitExceeded> {
        if self.done || self.last > self.s.len() {
            return Ok(None);
        }
        let found = self.re.exec_impl(
            self.s,
            self.last,
            self.re.flags.sticky,
            self.points.as_ref(),
            &mut self.search,
        );
        let Some(m) = found.inspect_err(|_| self.done = true)? else {
            self.done = true;
            return Ok(None);
        };
        self.last = if m.end() == m.start() {
            self.re.advance(self.s, m.end())
        } else {
            m.end()
        };
        Ok(Some(m))
    }
}

impl Iterator for Matches<'_, '_> {
    type Item = Match;

    fn next(&mut self) -> Option<Match> {
        self.next_result().ok().flatten()
    }
}

/// A Unicode property (`\p{L}`, `\p{P}`, `\p{Script=Han}` …) as a code-point set.
pub struct CodePointSet(charset::Matcher);

impl CodePointSet {
    /// The set `\p{name}` matches in a `u` regex; `None` for an unknown property.
    pub fn unicode_property(name: &str) -> Option<Self> {
        charset::unicode_property(name, false).map(|set| Self(charset::Matcher::new(&set)))
    }

    pub fn contains(&self, cp: u32) -> bool {
        self.0.contains(cp)
    }
}

/// Lazily compiled regex constant (`static X: Re = Re::new(r"…", "gi")`).
pub struct Re {
    pattern: &'static str,
    flags: &'static str,
    cell: std::sync::OnceLock<Regex>,
}

impl Re {
    pub const fn new(pattern: &'static str, flags: &'static str) -> Self {
        Self {
            pattern,
            flags,
            cell: std::sync::OnceLock::new(),
        }
    }
}

impl std::ops::Deref for Re {
    type Target = Regex;

    fn deref(&self) -> &Regex {
        self.cell.get_or_init(|| {
            Regex::new(self.pattern, self.flags)
                .unwrap_or_else(|e| panic!("built-in pattern {:?} must compile: {e}", self.pattern))
        })
    }
}
