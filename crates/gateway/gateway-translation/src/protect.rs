//! Literal protection for the text sent to the translation provider.
//!
//! Ported from upstream PR #4058 `current-prompt.mjs` (`patterns`, `maskText`, `digits`,
//! `mostlyChinese`, `doubled` and the language tests of `preparePrompt`).
//!
//! Code, paths, credentials, calls, identifiers, quoted spans, list and heading prefixes, fenced
//! lines and Claude Code's internal envelopes must survive translation byte-for-byte, so each one
//! is replaced by a marker (`⟦…⟧`) the caller hands out. The provider is told to copy every marker
//! verbatim and the restoration expands them again.

use std::sync::OnceLock;

use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{self, JsString};

/// Everything a prompt must keep, as one pattern: a single pass in which a later alternative can
/// never consume what an earlier one already took. Inline code, links and URLs; Windows and POSIX
/// paths; common credentials and `password: …` style assignments; calls; hashes, dotted and
/// snake_case identifiers; table pipes.
const PROTECTED: &str = concat!(
    r#"`[^`\n]+`|\]\([^) \n]+\)|https?://[^\s)>\]，。！？；]+"#,
    // A path-like span, except a reminder's closing tag: `</system-reminder…>` would otherwise
    // be taken whole as a literal, hiding the tag from the outgoing-prose check while the
    // reminder's inner content ahead of it still leaks (review #4905). The exclusion sits
    // on the `/` start: only a closing tag's slash is followed by `system-reminder`, so
    // `/docs` and `</div>` keep their protection.
    r#"|(?!system-reminder)(?:[A-Za-z]:\\|(?:~|\.\.?)?/)[^\s，。；！？、："'`<>⟦⟧]+"#,
    r#"|(?:sk-|ghp_|github_pat_|AKIA)[a-zA-Z0-9_-]{8,}"#,
    r#"|(?:Bearer\s+|(?<![\w-])[\w-]{0,64}(?:password|secret|token|api[_-]?key)\s*[:=]\s*)[^\s,;，。]+"#,
    r#"|(?<![\w$.])[\w$]+(?:\.[\w$]+)*\([^()\n]*\)"#,
    r#"|(?<![\w.-])(?:[a-f0-9]{7,64}\b|[a-z0-9_-]+(?:\.[a-z0-9_-]+)+\b|[\w]+_[\w]+\b)"#,
    r"|\|",
);
/// Quoted spans: protected, because a quote is usually a literal. A prompt that is one quote
/// wants its content translated instead (see [`mask_text`]).
const QUOTED: &str = r#"“[^”\n]*”|「[^」\n]*」|『[^』\n]*』|‘[^’\n]*’|"[^"\n]*"|'[^'\n]*'"#;

/// `patterns(true)`: [`PROTECTED`] without quoted spans, for a prompt that is one quote.
static UNQUOTED_PATTERNS: Re = Re::new(PROTECTED, "gi");

/// `patterns(false)`: [`PROTECTED`] plus quoted spans.
fn input_patterns() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(&format!("{PROTECTED}|{QUOTED}"), "gi")
            .unwrap_or_else(|e| panic!("built-in pattern must compile: {e}"))
    })
}

/// `^(quoted)$`: the whole prompt is one quoted span.
fn whole_quoted() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(&format!("^({QUOTED})$"), "")
            .unwrap_or_else(|e| panic!("built-in pattern must compile: {e}"))
    })
}

/// Claude Code serialises internal context as envelopes; they are never translated, multi-line
/// bodies included. `<system-reminder>` also carries CC `2.1.337+` pairing ids: the closing
/// tag repeats the opening tag's id, and a stray closing tag of another id inside the body
/// must not end the envelope early. A reminder wedged into the middle or tail of user text is
/// kept whole the same way.
static ENVELOPE: Re = Re::new(
    r#"(?:(?:<system-reminder id="([0-9a-f]{16,32})">)[\s\S]*?(?:<\/system-reminder id="\1">)|<(system-reminder|task-notification|ide_selection|ide_opened_file|local-command-stdout|local-command-stderr|command-name|command-message|command-args|user-prompt-submit-hook)>[\s\S]*?<\/\2>)"#,
    "gi",
);

/// Whether the part of `masked` that actually goes to the provider — everything outside the
/// `marker` placeholders — carries a reminder tag. `masked` is `mask_text`'s own output, so
/// whatever `mask_text` judged as code, a well-formed envelope, or another protected span
/// already sits inside a marker: the scan no longer re-derives those judgments and cannot
/// drift from them (review 6.1, closing the inline-code-bridging, raw-`⟦⟧`, quote-eating and
/// cross-line-tag shapes). A reminder tag left standing in the prose is a broken half of an
/// envelope; masking it whole is impossible, so the block stays home.
pub fn stray_reminder_outside_markers(masked: &[u16], marker: &Regex, saved: &[JsString]) -> bool {
    // Markers stand where protected spans were taken out; the prose around them is what
    // goes to the provider. A marker itself never breaks a tag in two — but the span it
    // replaced might sit inside one (`PROTECTED`'s hex rule takes an id), so the check runs
    // over the whole text with markers blanked: the surrounding prose keeps its shape and
    // a tag skeleton split by a marker still reads as a tag.
    let blanked = marker.replace_with(masked, |_| string::w(" "));
    if OPEN_REMINDER.test(&blanked) || CLOSE_REMINDER.test(&blanked) {
        return true;
    }
    // The path rule still takes a closing tag's `/system-reminder` part as a literal
    // (review #4905): the tag then never shows in the blanked prose. The saved span is
    // where it lives instead. A span that *starts with* the closing-tag stem was taken by
    // that rule — a code span merely *containing* the tag starts with a backtick, a
    // quote, or `<`, and stays exempt.
    saved.iter().any(|span| CLOSE_STEM.test(span))
}

/// A closing-tag stem: `/system-reminder` at the very start of a saved span, exactly what
/// the path rule takes out of `</system-reminder…>`.
static CLOSE_STEM: Re = Re::new(r"^/system-reminder", "");

/// Any `<system-reminder…>` opening tag in the outgoing prose: with the well-formed
/// envelopes already inside markers, one left here has no closing partner.
static OPEN_REMINDER: Re = Re::new(r#"<system-reminder(?:\s[^>]*)?>"#, "i");
/// Any `</system-reminder…>` closing tag in the outgoing prose: a stray close, or one whose
/// body `mask_text` never held together.
static CLOSE_REMINDER: Re = Re::new(r#"<\/system-reminder(?:\s[^>]*)?>"#, "i");
/// A slash command (`/review …`) or a bang command (`!echo …`) stays as typed.
static COMMAND: Re = Re::new(r"^(?:!|/[a-z][\w:-]*(?:\s|$))", "i");
/// Bullets, task items, numbered items, headings and quote markers at the start of a line.
static LINE_PREFIX: Re = Re::new(
    r"^(?:\s*(?:[-*+]\s+\[[ xX]\]\s+|[-*+]\s+|\d+[.)]\s+|#{1,6}\s+|>\s?))*",
    "",
);
static FENCE_OPEN: Re = Re::new(r"^\s*(`{3,}|~{3,})", "");
static LINE_BREAK: Re = Re::new(r"(\r?\n)", "");
static ANY_MARKER: Re = Re::new(r"(⟦[^⟧]+⟧)", "");
/// The same marker without the capture, global: for removing every marker at once.
static EVERY_MARKER: Re = Re::new(r"⟦[^⟧]+⟧", "g");
static RAW_BRACKET: Re = Re::new(r"[⟦⟧]", "g");
static EDGE_SPACE: Re = Re::new(r"^\s+|(?<!\s)\s+$", "g");
static NON_ASCII: Re = Re::new(r"[^\p{ASCII}]", "u");
static FOREIGN_LETTER: Re = Re::new(r"(?=[^\x00-\x7f])\p{L}", "u");
static LETTER: Re = Re::new(r"\p{L}", "gu");
static HAN: Re = Re::new(r"\p{Script=Han}", "gu");
static ASCII_LETTER: Re = Re::new(r"[a-z]", "i");
static DIGITS: Re = Re::new(r"\d+(?:[.,]\d+)*", "g");
static SENTENCE_END: Re = Re::new(r"[.!?。！？]$", "");
static ANY_SPACE: Re = Re::new(r"\s", "");

/// `maskText(text, keep, translateQuotes)`: every protected span is replaced by `keep(span)`.
/// `keep` sees whole lines, prefixes, line breaks, edge whitespace and envelopes as well as inline
/// literals. Quoted spans are literals too, unless `translate_quotes` is set: a prompt that is one
/// quote wants its content translated.
pub fn mask_text(
    text: &[u16],
    keep: &mut dyn FnMut(&[u16]) -> JsString,
    translate_quotes: bool,
) -> JsString {
    let protected = if translate_quotes {
        &UNQUOTED_PATTERNS
    } else {
        input_patterns()
    };
    if string::is_blank(text) || COMMAND.test(text) {
        return keep(text);
    }
    // A raw bracket in the input would collide with the marker syntax.
    let bracketed = RAW_BRACKET.replace_with(text, |m| keep(m.text(text)));
    let units = ENVELOPE.replace_with(&bracketed, |m| keep(m.text(&bracketed)));
    let lines = LINE_BREAK.split(&units);
    let mut out: JsString = Vec::with_capacity(units.len());
    let mut fence: &[u16] = &[];
    for (i, piece) in lines.iter().enumerate() {
        let line = piece.as_deref().unwrap_or(&[]);
        if i % 2 == 1 {
            out.extend(keep(line));
            continue;
        }
        let marker = FENCE_OPEN.find(line).and_then(|m| m.get(line, 1));
        if !fence.is_empty() {
            if marker.is_some_and(|m| m.starts_with(fence)) {
                fence = &[];
            }
            out.extend(keep(line));
            continue;
        }
        if let Some(open) = marker {
            fence = open;
            out.extend(keep(line));
            continue;
        }
        let start = LINE_PREFIX.find(line).map_or(0, |m| m.end());
        let mut rest: JsString = Vec::new();
        for (index, piece) in ANY_MARKER.split(&line[start..]).iter().enumerate() {
            let part = piece.as_deref().unwrap_or(&[]);
            if index % 2 == 1 {
                rest.extend_from_slice(part);
            } else {
                rest.extend(protected.replace_with(part, |m| keep(m.text(part))));
            }
        }
        let rest = EDGE_SPACE.replace_with(&rest, |m| keep(m.text(&rest)));
        if start > 0 {
            out.extend(keep(&line[..start]));
        }
        out.extend(rest);
    }
    out
}

/// `digits(s)`: every digit run joined with `|`; empty when there is none.
pub fn digits(text: &[u16]) -> JsString {
    let mut out = Vec::new();
    for (i, m) in DIGITS.iter(text).enumerate() {
        if i > 0 {
            out.push(b'|' as u16);
        }
        out.extend(m.text(text));
    }
    out
}

/// `mostlyChinese(prose)`: at least half of the letters are Han characters.
pub fn mostly_chinese(prose: &[u16]) -> bool {
    let letters = LETTER.iter(prose).count();
    letters > 0 && HAN.iter(prose).count() * 2 >= letters
}

/// `doubled(value)`: the same sentence appears twice in a row — the provider echoed its output.
pub fn doubled(value: &[u16]) -> bool {
    let text = string::trim(value);
    let half = text.len() / 2;
    if half < 3 || (text.len() % 2 == 1 && !ANY_SPACE.test(&text[half..half + 1])) {
        return false;
    }
    let first = string::trim_end(&text[..half]);
    let tail = &text[text.len() - half..];
    first == string::trim_start(tail) && SENTENCE_END.test(first)
}

/// `nonAscii.test(text)`: anything outside ASCII.
pub fn has_non_ascii(text: &[u16]) -> bool {
    NON_ASCII.test(text)
}

/// `foreignLetter.test(text)`: a letter outside ASCII.
pub fn has_foreign_letter(text: &[u16]) -> bool {
    FOREIGN_LETTER.test(text)
}

/// `/[a-z]/i.test(text)`.
pub fn has_ascii_letter(text: &[u16]) -> bool {
    ASCII_LETTER.test(text)
}

/// `/\p{Script=Han}/u.test(text)`.
pub fn has_han(text: &[u16]) -> bool {
    HAN.test(text)
}

/// `new RegExp('^(' + quoted.source + ')$').test(text.trim())`: the whole prompt is one quoted
/// span. Its content is what the user wants translated, so the quotes are not protected.
pub fn is_whole_quoted(text: &[u16]) -> bool {
    whole_quoted().test(string::trim(text))
}

/// `(s.match(/⟦[^⟧]+⟧/g) || []).join('')`: every marker of `text`, in order.
pub fn markers(text: &[u16]) -> JsString {
    let mut out = Vec::new();
    for m in EVERY_MARKER.iter(text) {
        out.extend(m.text(text));
    }
    out
}

/// Markers removed: what the provider is allowed to translate.
pub fn without_markers(text: &[u16]) -> JsString {
    EVERY_MARKER.replace(text, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> JsString {
        string::w(s)
    }

    fn lossy(s: &[u16]) -> String {
        string::lossy(s)
    }

    /// `keep` as `preparePrompt` builds it: every protected span is stored and numbered.
    #[derive(Default)]
    struct Keeper {
        saved: Vec<JsString>,
    }

    impl Keeper {
        /// `keep` as `preparePrompt` builds it: the span is stored with its inner markers already
        /// expanded, so a stored span never contains a marker.
        fn keep(&mut self, span: &[u16]) -> JsString {
            let plain = self.expand(span);
            let n = self.saved.len();
            self.saved.push(w(&plain));
            w(&format!("\u{27E6}{n}\u{27E7}"))
        }

        fn expand(&self, text: &[u16]) -> String {
            lossy(&EVERY_MARKER.replace_with(text, |m| {
                let inner = &m.text(text)[1..m.text(text).len() - 1];
                self.saved[lossy(inner).parse::<usize>().unwrap()].clone()
            }))
        }
    }

    fn masked(text: &str) -> (JsString, Keeper) {
        let mut keeper = Keeper::default();
        let out = mask_text(&w(text), &mut |span| keeper.keep(span), false);
        (out, keeper)
    }

    #[test]
    fn prose_excludes_code_paths_credentials_formatting_and_line_breaks() {
        // #4058 "reject dropped prohibitions and malformed markers; protect links, credentials,
        // formatting and CRLF".
        let s = "## 修改 C:\\项目\\main.ts\r\n> - [x] 修改 [docs](https://example.com/中文)\r\n| 修改 | api_key=secret123 |\r\n~~~js\r\nconst msg=\"⟦literal⟧\"\r\n~~~";
        let (masked_text, keeper) = masked(s);
        let prose = lossy(&without_markers(&masked_text));
        assert!(!prose.is_empty(), "{prose}");
        for hidden in ["项目", "main.ts", "example", "secret123", "literal"] {
            assert!(!prose.contains(hidden), "{hidden} leaked into: {prose}");
        }
        assert!(!prose.contains(['\r', '\n']), "{prose:?}");
        assert_eq!(prose.matches('修').count(), 3, "{prose}");
        // Markers come back out byte-exact.
        assert_eq!(keeper.expand(&masked_text), s);
    }

    #[test]
    fn inline_code_paths_and_quotes_in_a_plain_prompt_are_protected() {
        // #4058 "only the new request reaches DeepSeek; history, code and literals stay exact".
        let text = "不要修改 `login()` /tmp/登录.ts\n- 保留“账号已锁定” 30";
        let (masked_text, keeper) = masked(text);
        let prose = lossy(&without_markers(&masked_text));
        for hidden in ["login", "账号", "登录"] {
            assert!(!prose.contains(hidden), "{hidden} leaked into: {prose}");
        }
        assert!(
            prose.contains("不要修改") && prose.contains("保留") && prose.contains(' '),
            "{prose}"
        );
        assert_eq!(keeper.expand(&masked_text), text);
        // A quote in a prompt is usually a literal.
        let (quoted, _) = masked("保留“账号已锁定”");
        assert!(!lossy(&without_markers(&quoted)).contains("账号已锁定"));
    }

    #[test]
    fn envelopes_are_kept_whole_and_the_text_after_them_still_translates() {
        // #4058 "mixed blocks in one call, including the user text after system reminders".
        let (masked_text, keeper) = masked("<system-reminder>不要外发</system-reminder>继续");
        assert_eq!(lossy(&without_markers(&masked_text)), "继续");
        assert_eq!(
            keeper.expand(&masked_text),
            "<system-reminder>不要外发</system-reminder>继续"
        );
    }

    #[test]
    fn an_id_pairing_reminder_wedged_into_text_is_kept_whole() {
        // CC `2.1.337+` pairs the tags with the same hex id; the wire parser only splits
        // leading reminders, so one can sit in the middle or tail of user text (review 2.3).
        let whole = concat!(
            "请继续优化\n",
            r#"<system-reminder id="abcd0123ef567890">"#,
            "\n内部上下文\n",
            r#"</system-reminder id="abcd0123ef567890">"#,
            "\n马上开始"
        );
        let (masked_text, keeper) = masked(whole);
        // The edge spaces around the kept span fold away; the envelope itself never moves.
        assert_eq!(lossy(&without_markers(&masked_text)), "请继续优化马上开始");
        assert_eq!(keeper.expand(&masked_text), whole);
        // A closing tag alone is not an envelope: it does not swallow the rest of the text.
        let (masked_text, _) = masked("只有开头</system-reminder id=\"abcd0123ef567890\">然后继续");
        let left = lossy(&without_markers(&masked_text));
        assert!(
            left.contains("只有开头") && left.contains("然后继续"),
            "{left:?}"
        );
    }

    #[test]
    fn stray_reminder_outside_markers_judges_exactly_what_leaves() {
        // Review 6.1: the check runs on `mask_text`'s own output, outside the markers —
        // whatever `mask_text` judged as code or a whole envelope is inside one and never
        // trips it; a broken half left in the prose does.
        let stray = |text: &str| {
            let (masked_text, keeper) = masked(text);
            stray_reminder_outside_markers(&masked_text, &EVERY_MARKER, &keeper.saved)
        };
        // Half envelopes in translatable prose: the turn stays home.
        assert!(stray("继续 <system-reminder>没有闭标签"));
        // A stray closing tag is not a path (review #4905): it stays in the outgoing prose
        // where the check sees it — the text before it may be a reminder's inner content.
        assert!(stray("继续 </system-reminder id=\"abcd0123ef567890\">收尾"));
        // Line-leading code blocks and inline code are inside markers: prose about the
        // protocol, never rejected.
        assert!(!stray("```\n<system-reminder>例子\n```\n继续"));
        assert!(!stray("看看 `<system-reminder>` 标签怎么写"));
        // Well-formed envelopes, wherever they sit, are kept whole inside a marker.
        assert!(!stray(
            "正文\n<system-reminder id=\"abcd0123ef567890\">内部</system-reminder id=\"abcd0123ef567890\">\n结尾"
        ));
        // The shape review 6.1 called out: an inline-code span whose backticks bridge a
        // complete reminder. `mask_text` does not treat the whole span as one literal here,
        // so the broken second half lands in the outgoing prose — exactly what the review
        // meant by "judged as code when checked, unprotected when masked". Checking the
        // real outgoing text catches it: the turn stays home.
        assert!(stray(
            "继续 `<system-reminder>完整</system-reminder><system-reminder>内部`"
        ));
    }

    #[test]
    fn nothing_translatable_in_commands_empty_code_only_or_english_inputs() {
        // #4058 "no translation for continuations, commands, english, empty or code-only inputs".
        for text in [
            "",
            "123",
            "Continue",
            "/review 中文",
            "!echo 中文",
            "`中文`",
            "```\n中文\n```",
            "https://a.com/中文",
            "<system-reminder>系统中文</system-reminder>",
            "~~~js\r\nconst 中文=\"x\"\r\n~~~\r\n",
        ] {
            let (masked_text, _) = masked(text);
            let prose = without_markers(&masked_text);
            assert!(
                !has_foreign_letter(&prose),
                "{text:?} left {}",
                lossy(&prose)
            );
        }
    }

    #[test]
    fn language_tests_and_the_whole_quote_rule() {
        assert!(has_non_ascii(&w("中文")));
        assert!(!has_non_ascii(&w("abc 123")));
        assert!(has_foreign_letter(&w("café")));
        assert!(!has_foreign_letter(&w("！？。")));
        assert!(has_ascii_letter(&w("ABC")));
        assert!(has_han(&w("中文")));
        assert!(!has_han(&w("かな")));
        // 9 Han letters against 2 Latin ones, then the other way round.
        assert!(mostly_chinese(&w("请继续优化登录接口 ok")));
        assert!(!mostly_chinese(&w("continue 继续")));
        assert!(!mostly_chinese(&w("")));
        assert_eq!(lossy(&digits(&w("30 只, 1.5 和 7"))), "30|1.5|7");
        assert!(is_whole_quoted(&w("  “修改登录接口” ")));
        assert!(!is_whole_quoted(&w("“修改”登录接口")));
    }

    #[test]
    fn doubled_detects_an_echoed_sentence_only() {
        assert!(doubled(&w("Delete the records. Delete the records.")));
        assert!(doubled(&w("删除记录。删除记录。")));
        assert!(!doubled(&w("Delete the records. Keep the log.")));
        assert!(!doubled(&w("中文中文")));
        // An odd length must split on whitespace.
        assert!(doubled(&w("ab cde. ab cde.")));
        assert!(!doubled(&w("abcdef. abcdefg.")));
    }
}
