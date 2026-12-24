//! Number / quantity fidelity check for a translated prompt. Ported line by line from upstream
//! PR #4058 `src/lib/translation/quantities.mjs` (`compareQuantities`): every counted number in
//! the source turn must come back with the same value, sign, unit, bound and range, and the
//! uncouted ("strict") tokens must stay identical and in the same number. Text is UTF-16 code
//! units and every regex keeps its JavaScript semantics through [`vm2_jscompat`], as in Node.

use std::collections::HashMap;
use std::sync::OnceLock;

use vm2_jscompat::number::{number_to_string, string_to_number};
use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{
    JsString, concat, eq_str, last_index_of, slice, to_lower, trim, trim_start, w,
};

/// `small` (`zero` … `nineteen`).
const SMALL: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
/// `tens` (`twenty` … `ninety`).
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
/// `han` (one code unit per digit).
const HAN: &str = "零一二三四五六七八九";
/// `['ms', 'second', 'minute', 'hour', 'percent'].includes(unit)` of `scan`.
const COUNTED_UNITS: [&str; 5] = ["ms", "second", "minute", "hour", "percent"];

/// `cardinal`: the Han and English cardinals `零`/`zero` … `九十九`/`ninety nine` (and `两`) →
/// value.
fn cardinal() -> &'static HashMap<JsString, u32> {
    static CARDINAL: OnceLock<HashMap<JsString, u32>> = OnceLock::new();
    CARDINAL.get_or_init(|| {
        let mut cardinal = HashMap::from([(w("两"), 2)]);
        let han = w(HAN);
        let shi = w("十");
        let digit = |d: u32| &han[d as usize..d as usize + 1];
        for i in 0..100u32 {
            let t = i / 10;
            let u = i % 10;
            let han_key = if t == 0 {
                digit(u).to_vec()
            } else {
                concat(&[
                    if t == 1 { &[] } else { digit(t) },
                    &shi,
                    if u != 0 { digit(u) } else { &[] },
                ])
            };
            let english_key = if i < 20 {
                w(SMALL[i as usize])
            } else if u == 0 {
                w(TENS[(t - 2) as usize])
            } else {
                w(&format!("{} {}", TENS[(t - 2) as usize], SMALL[u as usize]))
            };
            cardinal.insert(han_key, i);
            cardinal.insert(english_key, i);
        }
        cardinal
    })
}

/// `token.source`: the number token pattern, assembled from `tens` and `small` like the source.
fn token_source() -> String {
    format!(
        "[0-9０-９]+(?:[.,][0-9０-９]+)*(?:[eE][+-]?[0-9]+)?|[零〇一二两三四五六七八九十百千万亿]+|\\b(?:{})(?:[ -](?:{}))?\\b|\\b(?:{})\\b",
        TENS.join("|"),
        SMALL[1..10].join("|"),
        SMALL.join("|"),
    )
}

/// `token` = `new RegExp(…, 'gi')`; assembled, so it is compiled on first use instead of being a
/// `static Re`.
fn token() -> &'static Regex {
    static TOKEN: OnceLock<Regex> = OnceLock::new();
    TOKEN.get_or_init(|| Regex::new(&token_source(), "gi").expect("token pattern compiles"))
}

/// `new RegExp('^(?:' + token.source + ')', 'i')` of `scan`. The source is constant, so the
/// pattern is compiled once rather than per token.
fn token_head() -> &'static Regex {
    static TOKEN_HEAD: OnceLock<Regex> = OnceLock::new();
    TOKEN_HEAD.get_or_init(|| {
        Regex::new(&format!("^(?:{})", token_source()), "i").expect("token head pattern compiles")
    })
}

type Unit = (&'static str, Re);

/// `units` (`[name, /^(?:…)/]`), in the order `units.find` tries them.
static UNITS: [Unit; 10] = [
    ("percent", Re::new(r"^(?:[%％]|percent\b)", "")),
    ("row", Re::new(r"^(?:行|(?:row|line)s?\b)", "")),
    (
        "time",
        Re::new(r"^(?:次(?!性)|(?:time|attempt|retr(?:y|ies))s?\b)", ""),
    ),
    ("second", Re::new(r"^(?:秒|(?:s|secs?|seconds?)\b)", "")),
    ("ms", Re::new(r"^(?:毫秒|(?:ms|milliseconds?)\b)", "")),
    ("minute", Re::new(r"^(?:分钟|(?:mins?|minutes?)\b)", "")),
    ("hour", Re::new(r"^(?:小时|(?:hrs?|hours?)\b)", "")),
    ("file", Re::new(r"^(?:个?\s*文件|files?\b)", "")),
    (
        "item",
        Re::new(
            r"^(?:个|(?:item|object|entry|entries|record|order)s?\b)",
            "",
        ),
    ),
    ("size", Re::new(r"^(?:[kmgt]i?b)\b", "")),
];

static MAX_LEFT: Re = Re::new(
    r"(?:最多|不超过|不要超过|至多|上限|at most|up to|no more than|not exceed|maximum(?: of)?|<=|≤)\s*(?:重试|retry|为|是)?\s*$",
    "",
);
static MAX_RIGHT: Re = Re::new(r"^(?:以内|以下)", "");
static MIN_LEFT: Re = Re::new(
    r"(?:至少|不少于|不低于|下限|at least|no fewer than|no less than|minimum(?: of)?|>=|≥)\s*(?:重试|retry|为|是)?\s*$",
    "",
);
static MIN_RIGHT: Re = Re::new(r"^以上", "");
static GT_LEFT: Re = Re::new(r"(?:超过|大于|more than|greater than|>)\s*$", "");
static LT_LEFT: Re = Re::new(r"(?:小于|少于|less than|<)\s*$", "");

static UPPER: Re = Re::new("[A-Z]", "g");
static NUMERIC_HEAD: Re = Re::new("^[0-9０-９]", "");
static RANGE_LEFT: Re = Re::new(r"^\s*(?:到|至|to|through|[-–—~～])\s*$", "");
static ENDPOINT: Re = Re::new(r"^(?:到|至|to\b|through\b|[-–—~～])\s*", "");
static FULLWIDTH_DIGIT: Re = Re::new("[０-９]", "g");
static SMALL_LITERAL: Re = Re::new(r"^(?:0|[1-9]\d?)$", "");
static IDENTIFIER_LEFT: Re = Re::new("[a-z0-9_.$]$", "");
static IDENTIFIER_RIGHT: Re = Re::new("^[a-z_]", "");
static COMPOSITE: Re = Re::new(
    r"(?:\b(?:hundred|thousand|million|point)(?: and)?|[点第])\s*$",
    "",
);
static NON_COUNT_UNIT: Re = Re::new(r"^(?:percent|ms|second|minute|hour|[kmgt]i?b)$", "");
static SIGN: Re = Re::new(
    r"(?:[+\-−负正]|\bminus|\bplus|\bnegative|\bpositive)\s*$",
    "",
);
static EMPTY_ONLY: Re = Re::new("^$", "");
static RETRY_LEFT: Re = Re::new(r"(?:重试|retr(?:y|ies|ied|ying))", "");
static RETRY_RIGHT: Re = Re::new(r"^retr(?:y|ies)\b", "");
static SIGN_MINUS: Re = Re::new("负|−|minus|negative", "");
static SIGN_PLUS: Re = Re::new("正|plus|positive", "");

/// `bound(left, right)`: the limit wording around a token → `'max' | 'min' | 'gt' | 'lt' | ''`.
fn bound(left: &[u16], right: &[u16]) -> &'static str {
    if MAX_LEFT.test(left) || MAX_RIGHT.test(right) {
        return "max";
    }
    if MIN_LEFT.test(left) || MIN_RIGHT.test(right) {
        return "min";
    }
    if GT_LEFT.test(left) {
        return "gt";
    }
    if LT_LEFT.test(left) {
        return "lt";
    }
    ""
}

/// `s.replace(from, to)` with single-unit string patterns (the first occurrence only).
fn replace_unit(s: &[u16], from: u16, to: u16) -> JsString {
    match s.iter().position(|&c| c == from) {
        Some(i) => concat(&[&s[..i], &[to], &s[i + 1..]]),
        None => s.to_vec(),
    }
}

/// One entry of the list `scan` returns.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    value: JsString,
    sign: JsString,
    unit: JsString,
    bound: &'static str,
    range: bool,
    strict: bool,
}

/// `scan(text)`: the quantity tokens of one (source or translated) turn, in order.
fn scan(original: &[u16]) -> Vec<Record> {
    let mut records: Vec<Record> = Vec::new();
    let text = UPPER.replace_with(original, |m| to_lower(m.text(original)));
    let mut previous_end = 0;
    for m in token().iter(&text) {
        let raw = m.text(&text);
        let end = m.end();
        let left = slice(
            &text,
            (m.start() as i64 - 54).max(previous_end as i64),
            Some(m.start() as i64),
        );
        let right = trim_start(slice(&text, end as i64, Some((end + 48) as i64)));
        let numeric = NUMERIC_HEAD.test(raw);
        let range = !records.is_empty() && RANGE_LEFT.test(left);
        // The first endpoint may share the second endpoint's unit (二到三行).
        let next = ENDPOINT
            .find(right)
            .map(|endpoint| &right[endpoint.end()..]);
        let mut second = false;
        let mut suffix = right;
        if let Some(next) = next.filter(|next| !next.is_empty()) {
            if let Some(head) = token_head().find(next) {
                second = true;
                suffix = trim_start(&next[head.end()..]);
            }
        }
        let unit_match = UNITS
            .iter()
            .find(|(_, regex)| regex.test(suffix))
            .map(|(name, regex)| (*name, regex));
        let mut unit: JsString = unit_match.map_or(Vec::new(), |(name, _)| w(name));
        if eq_str(&unit, "size") {
            let (_, regex) = unit_match.expect("`size` only comes from a matched unit");
            // `suffix.match(unitMatch[1])[0]`: the regex has just matched, so this cannot fail.
            unit = regex
                .find(suffix)
                .map(|m| m.text(suffix))
                .unwrap_or_default()
                .to_vec();
        }
        let normalized =
            FULLWIDTH_DIGIT.replace_with(raw, |m| vec![m.text(raw)[0] - 0xFF10 + 0x30]);
        let key = replace_unit(raw, b'-' as u16, b' ' as u16);
        let literal = if numeric {
            SMALL_LITERAL.test(&normalized)
        } else {
            cardinal().contains_key(&key)
        };
        let identifier = IDENTIFIER_LEFT.test(left)
            || (IDENTIFIER_RIGHT.test(slice(&text, end as i64, Some((end + 1) as i64)))
                && unit.is_empty());
        let composite = COMPOSITE.test(left);
        let count =
            !composite && literal && !unit.is_empty() && !identifier && !NON_COUNT_UNIT.test(&unit);
        if !numeric && !count && !(literal && COUNTED_UNITS.iter().any(|u| eq_str(&unit, u))) {
            continue;
        }
        let sign_match = if range {
            None
        } else {
            SIGN.find(left)
                .map(|m| trim(m.text(left)))
                .filter(|sign| !sign.is_empty())
        };
        let left_end = match sign_match {
            Some(sign) => last_index_of(left, sign, left.len()).expect("sign is a slice of left"),
            None => left.len(),
        };
        let stripped = match unit_match {
            Some((_, regex)) => regex.replace(right, &[]),
            None => EMPTY_ONLY.replace(right, &[]),
        };
        let limit = bound(slice(left, 0, Some(left_end as i64)), trim_start(&stripped));
        let retry = eq_str(&unit, "time") && (RETRY_LEFT.test(left) || RETRY_RIGHT.test(right));
        let value = if count {
            if numeric {
                w(&number_to_string(string_to_number(&normalized)))
            } else {
                w(&cardinal().get(&key).map_or_else(
                    || String::from("undefined"),
                    |n| number_to_string(f64::from(*n)),
                ))
            }
        } else {
            original[m.start()..end].to_vec()
        };
        let sign = SIGN_PLUS.replace(
            &SIGN_MINUS.replace(sign_match.unwrap_or(&[]), &w("-")),
            &w("+"),
        );
        records.push(Record {
            value,
            sign,
            unit: if retry { w("retry") } else { unit },
            bound: limit,
            range: range || second,
            strict: !count,
        });
        previous_end = end;
    }
    records
}

/// `compareQuantities` result: `{ count }`, or `{ count, reason: 'translation_number_<field>',
/// index }` for the first token that differs (or for a token the translation dropped / added).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuantityComparison {
    pub count: usize,
    /// `translation_number_value | range | sign | unit | bound | format | missing | added`.
    pub reason: Option<&'static str>,
    /// Index of the first differing token (the JS object has no `index` on success; `0` here).
    pub index: usize,
}

/// `compareQuantities(before, after)`.
pub fn compare_quantities(before: &[u16], after: &[u16]) -> QuantityComparison {
    let a = scan(before);
    let b = scan(after);
    let mismatch = |reason: &'static str, index: usize| QuantityComparison {
        count: a.len(),
        reason: Some(reason),
        index,
    };
    for (i, (x, y)) in a.iter().zip(&b).enumerate() {
        for (reason, differs) in [
            ("translation_number_value", x.value != y.value),
            ("translation_number_range", x.range != y.range),
            ("translation_number_sign", x.sign != y.sign),
            ("translation_number_unit", x.unit != y.unit),
            ("translation_number_bound", x.bound != y.bound),
            ("translation_number_format", x.strict != y.strict),
        ] {
            if differs {
                return mismatch(reason, i);
            }
        }
    }
    if a.len() != b.len() {
        return mismatch(
            if a.len() > b.len() {
                "translation_number_missing"
            } else {
                "translation_number_added"
            },
            a.len().min(b.len()),
        );
    }
    QuantityComparison {
        count: a.len(),
        reason: None,
        index: 0,
    }
}

/// The digit runs of `text`, thousands separators removed.
fn literals(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if !chars[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len()
            && (chars[i].is_ascii_digit()
                || (matches!(chars[i], '.' | ',')
                    && chars.get(i + 1).is_some_and(char::is_ascii_digit)))
        {
            i += 1;
        }
        let run: String = chars[start..i].iter().collect();
        let groups: Vec<&str> = run.split(',').collect();
        let grouped = groups.len() > 1
            && !run.contains('.')
            && (1..=3).contains(&groups[0].len())
            && groups[1..].iter().all(|group| group.len() == 3);
        out.push(if grouped { groups.concat() } else { run });
    }
    out
}

/// The numbers `text` spells in Han characters, as digits.
fn spelled(text: &str) -> Vec<String> {
    let digit = |c: char| match c {
        '〇' => Some(0),
        '两' => Some(2),
        _ => HAN.chars().position(|h| h == c).map(|d| d as u64),
    };
    let unit = |c: char| match c {
        '十' => Some(10),
        '百' => Some(100),
        '千' => Some(1_000),
        '万' => Some(10_000),
        '亿' => Some(100_000_000),
        _ => None,
    };
    let mut out = Vec::new();
    for run in text.split(|c| digit(c).is_none() && unit(c).is_none()) {
        if run.is_empty() || run.chars().count() > 20 {
            continue;
        }
        if run.chars().all(|c| digit(c).is_some()) {
            // A year or a code read digit by digit, or separate numbers side by side.
            let digits: Vec<String> = run
                .chars()
                .filter_map(digit)
                .map(|d| d.to_string())
                .collect();
            if digits.len() > 1 {
                out.push(digits.concat());
            }
            out.extend(digits);
            continue;
        }
        let (mut total, mut section, mut pending) = (0u64, 0u64, None);
        for c in run.chars() {
            if let Some(d) = digit(c) {
                pending = Some(d);
            } else if let Some(u) = unit(c) {
                if u >= 10_000 {
                    let left = section + pending.take().unwrap_or(0);
                    total = (total + left.max(1)).saturating_mul(u);
                    section = 0;
                } else {
                    section += pending.take().unwrap_or(1).max(1) * u;
                }
            }
        }
        out.push(
            total
                .saturating_add(section + pending.unwrap_or(0))
                .to_string(),
        );
    }
    out
}

/// Whether every digit run of `after` comes from `before`: the literals of `before` in their
/// order, and beyond them only numbers `before` spells in Han characters, each used once.
pub fn digits_accounted_for(before: &[u16], after: &[u16]) -> bool {
    let (before, after) = (
        vm2_jscompat::string::lossy(before),
        vm2_jscompat::string::lossy(after),
    );
    let mut words = spelled(&before);
    let mut expected = literals(&before).into_iter().peekable();
    for number in literals(&after) {
        if expected.next_if_eq(&number).is_some() {
            continue;
        }
        let Some(at) = words.iter().position(|word| *word == number) else {
            return false;
        };
        words.swap_remove(at);
    }
    expected.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_jscompat::string::lossy;

    fn compare(input: &str, output: &str) -> QuantityComparison {
        compare_quantities(&w(input), &w(output))
    }

    fn record(value: &str, unit: &str, bound: &'static str, range: bool, strict: bool) -> Record {
        Record {
            value: w(value),
            sign: Vec::new(),
            unit: w(unit),
            bound,
            range,
            strict,
        }
    }

    /// The cases of `claude-translation.test.mjs` "count validator compares the same candidate
    /// under both policies, including strict tokens", as `[input, output, reason]`: `reason` is
    /// the `translation_number_` suffix the `v2` validator reports, or none when it accepts.
    const CASES: &[(&str, &str, Option<&str>)] = &[
        (
            "请导出三行订单数据，不要改动源文件。",
            "Export 3 rows of order data. Do not modify the source file.",
            None,
        ),
        ("导出3行", "Export three lines", None),
        ("导出３行", "Export 3 rows", None),
        ("导出三行", "Export three lines", None),
        ("导出3行", "Export 3 rows", None),
        ("最多重试二十三次", "Retry at most twenty-three times", None),
        ("导出九十九行", "Export 99 lines", None),
        ("保留零个文件", "Keep zero files", None),
        ("导出三行", "Export five rows", Some("value")),
        ("导出三行", "Export rows", Some("missing")),
        (
            "导出三行",
            "Export three rows twice and one line",
            Some("added"),
        ),
        ("导出3行", "Export 5 lines", Some("value")),
        ("保留-3", "Keep 3", Some("sign")),
        (
            "导出三行",
            "Export one hundred and three rows",
            Some("missing"),
        ),
        ("导出三行", "Export negative three rows", Some("sign")),
        ("保留3%", "Keep 3", Some("unit")),
        ("最多重试3次", "Retry at least 3 times", Some("bound")),
        (
            "重试三次，超时五秒",
            "Retry five times, timeout three seconds",
            Some("value"),
        ),
        (
            "重试3次，超时3秒",
            "Timeout 3 seconds, retry 3 times",
            Some("unit"),
        ),
        ("导出2到3行", "Export 3 to 2 rows", Some("value")),
        ("导出二到三行", "Export five to three rows", Some("value")),
        ("导出二到三行", "Export 2 to 3 rows", None),
        ("导出2到3行", "Export 2 and 3 rows", Some("range")),
        ("导出两行和两行", "Export two rows", Some("missing")),
        ("编号001", "ID 1", Some("value")),
        ("保留1e3", "Keep 1000", Some("value")),
        ("保留3,000", "Keep 3000", Some("value")),
        ("导出100行", "Export one hundred lines", Some("missing")),
        (
            "使用一次性密码，三方确认第一版",
            "Use a one-time password, one of the parties confirms the first release",
            None,
        ),
    ];

    #[test]
    fn js_cases_report_the_expected_reason() {
        for (input, output, reason) in CASES {
            let got = compare(input, output);
            let expected = reason.map(|field| format!("translation_number_{field}"));
            assert_eq!(
                got.reason.map(str::to_string),
                expected,
                "{input} / {output}"
            );
            assert!(got.index <= got.count, "{input} / {output}");
        }
    }

    #[test]
    fn accepted_turn_counts_its_tokens_and_resets_the_index() {
        assert_eq!(
            compare("导出3行", "Export 3 rows"),
            QuantityComparison {
                count: 1,
                reason: None,
                index: 0,
            }
        );
        // Two counted tokens (the range endpoints), both accepted.
        assert_eq!(
            compare("导出2到3行", "Export 2 to 3 rows"),
            QuantityComparison {
                count: 2,
                reason: None,
                index: 0,
            }
        );
        assert_eq!(
            compare("没有数字", "No number at all"),
            QuantityComparison {
                count: 0,
                reason: None,
                index: 0,
            }
        );
    }

    #[test]
    fn mismatches_point_at_the_first_differing_token() {
        // Dropped token: the translation has no token at all, so the index is `Math.min(1, 0)`.
        assert_eq!(
            compare("导出三行", "Export rows"),
            QuantityComparison {
                count: 1,
                reason: Some("translation_number_missing"),
                index: 0,
            }
        );
        // A token dropped after a shared one: the index is the common length.
        assert_eq!(
            compare("导出三行和两行", "Export three rows"),
            QuantityComparison {
                count: 2,
                reason: Some("translation_number_missing"),
                index: 1,
            }
        );
        // Added tokens: the shared prefix matches, so the index is the common length again.
        assert_eq!(
            compare("导出三行", "Export three rows twice and one line"),
            QuantityComparison {
                count: 1,
                reason: Some("translation_number_added"),
                index: 1,
            }
        );
        // The second token differs, the first one does not.
        assert_eq!(
            compare("导出2到3行", "导出2到4行"),
            QuantityComparison {
                count: 2,
                reason: Some("translation_number_value"),
                index: 1,
            }
        );
    }

    #[test]
    fn assembled_token_patterns_compile() {
        // `token` and `token.source`: the pattern is built from `tens` / `small` like the source.
        assert_eq!(token().source(), w(&token_source()).as_slice());
        assert_eq!(
            token_source(),
            "[0-9０-９]+(?:[.,][0-9０-９]+)*(?:[eE][+-]?[0-9]+)?|[零〇一二两三四五六七八九十百千万亿]+|\\b(?:twenty|thirty|forty|fifty|sixty|seventy|eighty|ninety)(?:[ -](?:one|two|three|four|five|six|seven|eight|nine))?\\b|\\b(?:zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|thirteen|fourteen|fifteen|sixteen|seventeen|eighteen|nineteen)\\b"
        );
        let text = w("Retry at most twenty-three times, 3.5 ｖ１０ 二十 K");
        let tokens: Vec<String> = token().iter(&text).map(|m| lossy(m.text(&text))).collect();
        assert_eq!(tokens, ["twenty-three", "3.5", "１０", "二十"]);
        // `new RegExp('^(?:' + token.source + ')', 'i')`: anchored head of the second endpoint.
        assert!(token_head().test(&w("three rows")));
        assert!(token_head().test(&w("Twenty")));
        assert!(!token_head().test(&w(" rows")));
    }

    #[test]
    fn scan_classifies_counted_retry_and_strict_tokens() {
        // A counted number: value normalized, unit resolved, nothing strict.
        assert_eq!(scan(&w("导出3行")), [record("3", "row", "", false, false)]);
        // `重试` + `次` → unit `retry`, and `最多` before it → bound `max`.
        assert_eq!(
            scan(&w("最多重试3次")),
            [record("3", "retry", "max", false, false)]
        );
        // A percent is never counted: strict token keeping its literal text.
        assert_eq!(
            scan(&w("保留3%")),
            [record("3", "percent", "", false, true)]
        );
        // A zero-padded identifier is strict and keeps its literal text; the Han text around it
        // produces no token.
        assert_eq!(scan(&w("编号001")), [record("001", "", "", false, true)]);
        // A range: the first endpoint shares the second endpoint's unit, both flagged `range`.
        assert_eq!(
            scan(&w("导出2到3行")),
            [
                record("2", "row", "", true, false),
                record("3", "row", "", true, false),
            ]
        );
        // Nothing numeric at all.
        assert!(scan(&w("请导出订单数据")).is_empty());
    }

    #[test]
    fn bound_reads_the_limit_wording() {
        let (max, min, gt, lt) = ("max", "min", "gt", "lt");
        assert_eq!(bound(&w("retry at most "), &w("times")), max);
        assert_eq!(bound(&w("不超过 "), &w("")), max);
        assert_eq!(bound(&w("keep "), &w("以内")), max);
        assert_eq!(bound(&w("at least "), &w("3")), min);
        assert_eq!(bound(&w("keep "), &w("以上文件")), min);
        assert_eq!(bound(&w("more than "), &w("")), gt);
        assert_eq!(bound(&w("less than "), &w("")), lt);
        assert_eq!(bound(&w("retry "), &w("times")), "");
        assert_eq!(bound(&w("retry "), &w("3 times")), "");
        // `max` is checked before `gt`: a phrase that contains "more than" still reads as `max`.
        assert_eq!(bound(&w("no more than "), &w("")), "max");
    }
}
