//! jev-prepare.mjs: the text the safety model and the hard rules see — `stripEnvironmentSection`
//! (:48), `stripReminders` (:143, including the 2.1.337+ id-paired tags), `expandBase64` (:262)
//! and `prepareInterceptText` (:278).

use vm2_jscompat::encoding::{base64_decode_lenient, base64_encode};
use vm2_jscompat::regexp::{CodePointSet, Re};
use vm2_jscompat::string::{JsString, code_points, is_blank, join, split_str, trim, w};

use crate::document::{map_policy_document, read_policy_document};
use crate::node_consts::jev_prepare::{ENV_HEADING, ENV_META};
use vm2_jscompat::json::Object;

const REMINDER_OPEN_PREFIX: &str = "<system-reminder";
const REMINDER_CLOSE: &str = "</system-reminder>";
const REMINDER_CLOSE_PREFIX: &str = "</system-reminder";
const MIN_RUN: usize = 32;
const MAX_RUN: usize = 64 * 1024;
const MAX_DECODED: usize = 64 * 1024;
const MAX_SEGMENTS: usize = 8;
const MAX_PASSES: usize = 3;

fn lower_ascii(c: u16) -> u16 {
    if (65..=90).contains(&c) { c + 32 } else { c }
}

/// ASCII-case-insensitive `indexOf` (:23 `indexFold`).
fn index_fold(text: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.len() > text.len() {
        return None;
    }
    let first = lower_ascii(needle[0]);
    (from..=text.len() - needle.len()).find(|&i| {
        lower_ascii(text[i]) == first
            && (1..needle.len()).all(|j| lower_ascii(text[i + j]) == lower_ascii(needle[j]))
    })
}

/// :48 `stripEnvironmentSection`.
pub fn strip_environment_section(text: &[u16]) -> JsString {
    let mut out: Vec<&[u16]> = Vec::new();
    let mut dropping = false;
    for line in split_str(text, &w("\n")) {
        if !dropping {
            if ENV_HEADING.test(line) {
                dropping = true;
            } else {
                out.push(line);
            }
            continue;
        }
        if is_blank(line) {
            dropping = false;
            out.push(line);
            continue;
        }
        if !ENV_META.test(line) {
            dropping = false;
            out.push(line);
        }
    }
    trim(&join(&out, &w("\n"))).to_vec()
}

fn is_ascii_ws(c: u16) -> bool {
    matches!(c, 32 | 9 | 10 | 13)
}

fn is_ascii_hex(c: u16) -> bool {
    matches!(c, 48..=57 | 65..=70 | 97..=102)
}

/// (opener length, lowercased hex id) of a reminder opener at `open` (:82).
fn parse_reminder_open_tag(text: &[u16], open: usize) -> Option<(usize, Option<JsString>)> {
    let after = open + REMINDER_OPEN_PREFIX.len();
    if after >= text.len() {
        return None;
    }
    if text[after] == 62 {
        return Some((REMINDER_OPEN_PREFIX.len() + 1, None));
    }
    if !is_ascii_ws(text[after]) {
        return None;
    }
    let mut i = after;
    while i < text.len() && is_ascii_ws(text[i]) {
        i += 1;
    }
    if i + 3 >= text.len()
        || lower_ascii(text[i]) != 105
        || lower_ascii(text[i + 1]) != 100
        || text[i + 2] != 61
        || text[i + 3] != 34
    {
        return None;
    }
    let hex_start = i + 4;
    let mut hex_end = hex_start;
    while hex_end < text.len() && is_ascii_hex(text[hex_end]) && hex_end - hex_start <= 32 {
        hex_end += 1;
    }
    let hex_len = hex_end - hex_start;
    if !(16..=32).contains(&hex_len) {
        return None;
    }
    if hex_end + 1 >= text.len() || text[hex_end] != 34 || text[hex_end + 1] != 62 {
        return None;
    }
    let id = text[hex_start..hex_end]
        .iter()
        .map(|&c| lower_ascii(c))
        .collect();
    Some((hex_end + 2 - open, Some(id)))
}

/// (close index, close length) of the matching `</system-reminder id="…">` (:113).
fn find_matching_id_close(after: &[u16], id: &[u16]) -> Option<(usize, usize)> {
    let prefix = w(REMINDER_CLOSE_PREFIX);
    let mut from = 0;
    loop {
        let pos = index_fold(after, &prefix, from)?;
        let mut i = pos + prefix.len();
        if i < after.len() && is_ascii_ws(after[i]) {
            while i < after.len() && is_ascii_ws(after[i]) {
                i += 1;
            }
            if i + 3 + id.len() + 2 <= after.len()
                && lower_ascii(after[i]) == 105
                && lower_ascii(after[i + 1]) == 100
                && after[i + 2] == 61
                && after[i + 3] == 34
            {
                let id_start = i + 4;
                let id_end = id_start + id.len();
                // Node reads `charCodeAt(idEnd + 1)` past the end as NaN (no match); the bounds
                // check above already guarantees both indices exist.
                if after[id_end] == 34
                    && after[id_end + 1] == 62
                    && after[id_start..id_end]
                        .iter()
                        .map(|&c| to_lower_unit(c))
                        .eq(id.iter().copied())
                {
                    return Some((pos, id_end + 2 - pos));
                }
            }
        }
        from = pos + prefix.len();
    }
}

/// One unit of `slice(...).toLowerCase()` compared with a lowercase ASCII hex id: only ASCII can
/// equal ASCII hex after lowering (non-ASCII letters never lower into `[0-9a-f]`, except
/// U+0130 'İ' → "i̇", two units, which cannot equal a hex digit either).
fn to_lower_unit(c: u16) -> u16 {
    if c < 128 { lower_ascii(c) } else { 0xFFFF }
}

/// :143 `stripReminders`.
pub fn strip_reminders(text: &[u16]) -> JsString {
    let open_prefix = w(REMINDER_OPEN_PREFIX);
    let close = w(REMINDER_CLOSE);
    let mut rest: &[u16] = text;
    if index_fold(rest, &open_prefix, 0).is_none() {
        return rest.to_vec();
    }
    let mut out: JsString = Vec::new();
    let mut saw_valid_open = false;
    loop {
        let Some(open) = index_fold(rest, &open_prefix, 0) else {
            out.extend_from_slice(rest);
            break;
        };
        let Some((open_len, hex_id)) = parse_reminder_open_tag(rest, open) else {
            out.extend_from_slice(&rest[..open + open_prefix.len()]);
            rest = &rest[open + open_prefix.len()..];
            continue;
        };
        saw_valid_open = true;
        let after = &rest[open + open_len..];
        match hex_id {
            None => match index_fold(after, &close, 0) {
                None => {
                    out.extend_from_slice(&rest[..open + open_len]);
                    rest = after;
                }
                Some(c) => {
                    out.extend_from_slice(&rest[..open]);
                    rest = &after[c + close.len()..];
                }
            },
            Some(id) => match find_matching_id_close(after, &id) {
                None => {
                    out.extend_from_slice(&rest[..open + open_len]);
                    rest = after;
                }
                Some((c, len)) => {
                    out.extend_from_slice(&rest[..open]);
                    rest = &after[c + len..];
                }
            },
        }
    }
    if saw_valid_open {
        trim(&out).to_vec()
    } else {
        out
    }
}

fn is_b64_unit(c: u16) -> bool {
    matches!(c, 65..=90 | 97..=122 | 48..=57 | 43 | 47 | 61)
}

static LETTER: std::sync::LazyLock<CodePointSet> = std::sync::LazyLock::new(|| {
    CodePointSet::unicode_property("L").expect("\\p{L} is a known property")
});

/// :197 `looksLikeText` over code points.
fn looks_like_text(value: &[u16]) -> bool {
    let chars = code_points(value);
    if chars.is_empty() {
        return false;
    }
    let mut printable = 0usize;
    let mut letters = 0usize;
    for &c in &chars {
        if c == 10 || c == 13 || c == 9 {
            printable += 1;
            continue;
        }
        let print = c == 32 || (c > 32 && c != 127);
        if !print {
            continue;
        }
        printable += 1;
        // `/^\p{L}$/u` on one code point; a lone surrogate is not a letter.
        if !(0xD800..=0xDFFF).contains(&c) && LETTER.contains(c) {
            letters += 1;
        }
    }
    letters > 0 && printable * 10 >= chars.len() * 9
}

/// :216 `decodeText`: the run decoded when it is canonical base64 of valid UTF-8 text.
fn decode_text(run: &[u16]) -> Option<JsString> {
    let slice = if run.len() > MAX_RUN {
        &run[..MAX_RUN - (MAX_RUN % 4)]
    } else {
        run
    };
    if slice.len() % 4 != 0 {
        return None;
    }
    let raw = base64_decode_lenient(slice);
    if raw.is_empty() {
        return None;
    }
    // `raw.toString('utf8')` must round-trip: only valid UTF-8 does.
    let text = std::str::from_utf8(&raw).ok()?;
    // `Buffer.from(text).toString('base64') !== slice`: canonical encoding only.
    if !base64_encode(&raw).encode_utf16().eq(slice.iter().copied()) {
        return None;
    }
    let units: JsString = text.encode_utf16().collect();
    looks_like_text(&units).then_some(units)
}

/// :232 `expandOnce`.
fn expand_once(text: &[u16]) -> Option<JsString> {
    let mut out: JsString = Vec::new();
    let mut last = 0;
    let mut decoded = 0;
    let mut segments = 0;
    let mut changed = false;
    let mut i = 0;
    while i < text.len() {
        if !is_b64_unit(text[i]) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < text.len() && is_b64_unit(text[j]) {
            j += 1;
        }
        let run = &text[i..j];
        if run.len() >= MIN_RUN && segments < MAX_SEGMENTS && decoded < MAX_DECODED {
            if let Some(plain) = decode_text(run) {
                out.extend_from_slice(&text[last..i]);
                decoded += plain.len();
                out.extend(plain);
                last = j;
                segments += 1;
                changed = true;
            }
        }
        i = j;
    }
    if !changed {
        return None;
    }
    out.extend_from_slice(&text[last..]);
    Some(out)
}

static WRAPPED_BASE64: Re = Re::new(
    r"^[A-Za-z0-9+/]{16,}={0,2}(?:\r?\n[A-Za-z0-9+/]{16,}={0,2})+",
    "gm",
);
static CRLF: Re = Re::new(r"\r?\n", "g");

/// Whether `expandBase64` could change `text` (a conservative prefilter; `false` means the
/// result is `text` unchanged):
/// - `expandOnce` only tries runs of at least `MIN_RUN` units of `[A-Za-z0-9+/=]`;
/// - the wrapped pass (`/^[A-Za-z0-9+/]{16,}={0,2}(?:\r?\n[A-Za-z0-9+/]{16,}={0,2})+/gm`) needs a
///   maximal run of at least 16 `[A-Za-z0-9+/]` followed by at most two `=` and a `\r` or `\n`.
fn may_expand_base64(text: &[u16]) -> bool {
    let core = |c: u16| matches!(c, 65..=90 | 97..=122 | 48..=57 | 43 | 47);
    let eq = u16::from(b'=');
    let mut i = 0;
    while i < text.len() {
        if !is_b64_unit(text[i]) {
            i += 1;
            continue;
        }
        let mut j = i;
        while j < text.len() && is_b64_unit(text[j]) {
            j += 1;
        }
        if j - i >= MIN_RUN {
            return true;
        }
        // Inside [i, j): runs of core units, each possibly followed by '='.
        let mut k = i;
        while k < j {
            let start = k;
            while k < j && core(text[k]) {
                k += 1;
            }
            let run = k - start;
            let mut e = k;
            while e < j && text[e] == eq {
                e += 1;
            }
            if run >= 16 && e - k <= 2 && e == j && text.get(j).is_some_and(|&c| c == 13 || c == 10)
            {
                return true;
            }
            k = e.max(k + 1);
        }
        i = j;
    }
    false
}

/// :262 `expandBase64`.
pub fn expand_base64(text: &[u16]) -> JsString {
    if !may_expand_base64(text) {
        return text.to_vec();
    }
    let mut current = WRAPPED_BASE64.replace_with(text, |m| {
        let run = m.text(text);
        decode_text(&CRLF.replace(run, &[])).unwrap_or_else(|| run.to_vec())
    });
    for _ in 0..MAX_PASSES {
        match expand_once(&current) {
            Some(next) if next != current => current = next,
            _ => break,
        }
    }
    current
}

/// `prepareInterceptText` options (`{ stripReminders, expandBase64 }`, both default on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrepareOptions {
    pub strip_reminders: bool,
    pub expand_base64: bool,
}

/// `prepareInterceptText(text, opts)` already computed by the caller for the text it hands to the
/// judge (the review gate prepares the same policy document for its hard-rule stage). The judge
/// uses it only when its own options are `opts`; otherwise it prepares the text itself.
#[derive(Clone, Debug)]
pub struct PreparedText {
    pub opts: PrepareOptions,
    pub text: JsString,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        Self {
            strip_reminders: true,
            expand_base64: true,
        }
    }
}

static REMINDER_TAG: Re = Re::new(r#"<\/?system-reminder(?:\s+id="[0-9a-f]{16,32}")?>"#, "gi");

fn prepare_one(value: &[u16], keep_reminder_content: bool, opts: PrepareOptions) -> JsString {
    let mut out = value.to_vec();
    if opts.strip_reminders {
        out = if keep_reminder_content {
            // Every match contains `system-reminder` (ASCII, matched case-insensitively; with the
            // non-unicode `i` flag no non-ASCII unit folds to an ASCII letter), so without it the
            // replace is the identity.
            if index_fold(&out, &w("system-reminder"), 0).is_some() {
                REMINDER_TAG.replace(&out, &[])
            } else {
                out
            }
        } else {
            strip_reminders(&out)
        };
    }
    if opts.expand_base64 {
        out = expand_base64(&out);
    }
    trim(&out).to_vec()
}

/// :278 `prepareInterceptText(text, opts)`: a policy document keeps its JSON structure and
/// labels and only its text fields are prepared (reminder tags dropped, content kept); plain
/// text has whole reminder blocks removed.
pub fn prepare_intercept_text(text: &[u16], opts: PrepareOptions) -> JsString {
    match read_policy_document(text) {
        Some(doc) => prepare_policy_document(&doc, opts),
        None => prepare_one(text, false, opts),
    }
}

/// `prepareInterceptText(JSON.stringify(doc))` for a document object the caller already holds
/// (`policy_document_v2_object`, or a document `read_policy_document` accepted): skips the JSON
/// round-trip. `doc` must be what `readPolicyDocument` returns for that text; for a
/// `policy_document_v2_object` that is the object itself, except that a missing or empty
/// `adopted_reference` reads back as `""` (always present in v2).
pub fn prepare_policy_document(doc: &Object, opts: PrepareOptions) -> JsString {
    map_policy_document(doc, |v| prepare_one(v, true, opts))
}
