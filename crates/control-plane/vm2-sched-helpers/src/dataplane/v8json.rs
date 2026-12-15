//! The exact `SyntaxError` message V8 (Node 22/24) gives for `JSON.parse(text)`; Node puts it in the
//! `invalid_json` error body (respond.mjs:276). Only run on the failure path: a separate validator that
//! follows V8's `JsonParser` (json-parser.cc: `ParseJsonValue`, `ScanJsonString`, `ParseJsonNumber`,
//! `ScanLiteral`, `ReportUnexpectedToken`, `CalculateFileLocation`) over UTF-16 code units.

const MAX_CONTEXT: usize = 10;
const MIN_LEN_FOR_CONTEXT: usize = MAX_CONTEXT * 2 + 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tok {
    Str,
    Num,
    LBrace,
    RBrace,
    LBrack,
    RBrack,
    True,
    False,
    Null,
    Ws,
    Colon,
    Comma,
    Illegal,
    Eos,
}

/// `one_char_json_tokens` (Latin-1 table; anything above is ILLEGAL).
fn tok_of(c: Option<u16>) -> Tok {
    let Some(c) = c else { return Tok::Eos };
    if c > 0xFF {
        return Tok::Illegal;
    }
    match c as u8 {
        b'"' => Tok::Str,
        b'-' | b'0'..=b'9' => Tok::Num,
        b'{' => Tok::LBrace,
        b'}' => Tok::RBrace,
        b'[' => Tok::LBrack,
        b']' => Tok::RBrack,
        b't' => Tok::True,
        b'f' => Tok::False,
        b'n' => Tok::Null,
        b' ' | b'\t' | b'\r' | b'\n' => Tok::Ws,
        b':' => Tok::Colon,
        b',' => Tok::Comma,
        _ => Tok::Illegal,
    }
}

const PROP_OR_RBRACE: &str = "Expected property name or '}'";
const DQ_PROP: &str = "Expected double-quoted property name";
const COLON: &str = "Expected ':' after property name";
const COMMA_OR_RBRACE: &str = "Expected ',' or '}' after property value";
const COMMA_OR_RBRACK: &str = "Expected ',' or ']' after array element";
const NON_WS: &str = "Unexpected non-whitespace character after JSON";
const UNTERMINATED: &str = "Unterminated string";
const BAD_ESCAPE: &str = "Bad escaped character";
const BAD_CONTROL: &str = "Bad control character in string literal";
const BAD_UNICODE: &str = "Bad Unicode escape";
const NO_NUMBER_AFTER_MINUS: &str = "No number after minus sign";
const EXPONENT_MISSING: &str = "Exponent part is missing a number";
const UNTERMINATED_FRACTION: &str = "Unterminated fractional number";

struct P<'a> {
    s: &'a [u16],
    i: usize,
}

type R = Result<(), String>;

fn is_digit(c: Option<u16>) -> bool {
    matches!(c, Some(c) if (u16::from(b'0')..=u16::from(b'9')).contains(&c))
}

fn is_hex(c: Option<u16>) -> bool {
    matches!(c, Some(c) if c < 0x80 && (c as u8).is_ascii_hexdigit())
}

impl P<'_> {
    fn cur(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn peek(&self) -> Tok {
        tok_of(self.cur())
    }

    fn skip_ws(&mut self) {
        while matches!(self.cur(), Some(0x20 | 0x09 | 0x0A | 0x0D)) {
            self.i += 1;
        }
    }

    /// `CalculateFileLocation`: `\r\n`, `\r` and `\n` end a line.
    fn location(&self) -> (usize, usize) {
        let mut line = 1;
        let mut last_break = 0;
        let mut k = 0;
        while k < self.i {
            if self.s[k] == 0x0D && k + 1 < self.i && self.s[k + 1] == 0x0A {
                k += 1;
            }
            if self.s[k] == 0x0D || self.s[k] == 0x0A {
                line += 1;
                last_break = k + 1;
            }
            k += 1;
        }
        (line, self.i - last_break + 1)
    }

    fn positioned(&self, what: &str) -> String {
        let (line, col) = self.location();
        // kJsonParseUnexpectedNonWhiteSpaceCharacter already ends in "after JSON".
        let sep = if what == NON_WS { "" } else { " in JSON" };
        format!(
            "{what}{sep} at position {} (line {line} column {col})",
            self.i
        )
    }

    fn special_source(&self) -> Option<String> {
        let src = String::from_utf16_lossy(self.s);
        matches!(
            src.as_str(),
            "[object Object]" | "undefined" | "Infinity" | "NaN"
        )
        .then_some(src)
    }

    /// `ReportUnexpectedToken(token, errorMessage)`.
    fn report(&self, tok: Tok, explicit: Option<&str>) -> String {
        if let Some(m) = explicit {
            return self.positioned(m);
        }
        match tok {
            Tok::Eos => "Unexpected end of JSON input".to_owned(),
            Tok::Num => self.positioned("Unexpected number"),
            Tok::Str => self.positioned("Unexpected string"),
            _ => {
                if let Some(src) = self.special_source() {
                    return format!("\"{src}\" is not valid JSON");
                }
                let ch = String::from_utf16_lossy(&self.s[self.i..self.i + 1]);
                let len = self.s.len();
                let pos = self.i;
                let text = |a: usize, b: usize| String::from_utf16_lossy(&self.s[a..b.min(len)]);
                if len < MIN_LEN_FOR_CONTEXT {
                    format!(
                        "Unexpected token '{ch}', \"{}\" is not valid JSON",
                        text(0, len)
                    )
                } else if pos < MAX_CONTEXT {
                    format!(
                        "Unexpected token '{ch}', \"{}\"... is not valid JSON",
                        text(0, pos + MAX_CONTEXT)
                    )
                } else if pos < len - MAX_CONTEXT {
                    format!(
                        "Unexpected token '{ch}', ...\"{}\"... is not valid JSON",
                        text(pos - MAX_CONTEXT, pos + MAX_CONTEXT)
                    )
                } else {
                    format!(
                        "Unexpected token '{ch}', ...\"{}\" is not valid JSON",
                        text(pos - MAX_CONTEXT, len)
                    )
                }
            }
        }
    }

    /// `ReportUnexpectedCharacter(CurrentCharacter())`.
    fn report_char(&self) -> String {
        self.report(self.peek(), None)
    }

    fn check(&mut self, t: Tok) -> bool {
        self.skip_ws();
        if self.peek() == t {
            self.i += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: Tok, msg: &str) -> R {
        if self.peek() == t {
            self.i += 1;
            Ok(())
        } else {
            Err(self.report(self.peek(), Some(msg)))
        }
    }

    fn expect_next(&mut self, t: Tok, msg: &str) -> R {
        self.skip_ws();
        self.expect(t, msg)
    }

    /// `ScanJsonString` after the opening quote.
    fn string(&mut self) -> R {
        loop {
            let Some(c) = self.cur() else {
                return Err(self.report(Tok::Eos, Some(UNTERMINATED)));
            };
            if c == u16::from(b'"') {
                self.i += 1;
                return Ok(());
            }
            if c == u16::from(b'\\') {
                self.i += 1;
                let Some(e) = self.cur() else {
                    return Err(self.report(Tok::Eos, None));
                };
                match e {
                    0x22 | 0x5C | 0x2F | 0x62 | 0x66 | 0x6E | 0x72 | 0x74 => self.i += 1,
                    0x75 => {
                        self.i += 1;
                        for _ in 0..4 {
                            if !is_hex(self.cur()) {
                                return Err(self.report(Tok::Illegal, Some(BAD_UNICODE)));
                            }
                            self.i += 1;
                        }
                    }
                    _ => return Err(self.report(Tok::Illegal, Some(BAD_ESCAPE))),
                }
                continue;
            }
            if c < 0x20 {
                return Err(self.report(Tok::Illegal, Some(BAD_CONTROL)));
            }
            self.i += 1;
        }
    }

    /// `ParseJsonNumber`.
    fn number(&mut self) -> R {
        if self.cur() == Some(u16::from(b'-')) {
            self.i += 1;
        }
        if self.cur() == Some(u16::from(b'0')) {
            self.i += 1;
            if is_digit(self.cur()) {
                return Err(self.report(Tok::Num, None));
            }
        } else {
            if !is_digit(self.cur()) {
                return Err(self.report(Tok::Illegal, Some(NO_NUMBER_AFTER_MINUS)));
            }
            while is_digit(self.cur()) {
                self.i += 1;
            }
        }
        if self.cur() == Some(u16::from(b'.')) {
            self.i += 1;
            if !is_digit(self.cur()) {
                return Err(self.report(Tok::Illegal, Some(UNTERMINATED_FRACTION)));
            }
            while is_digit(self.cur()) {
                self.i += 1;
            }
        }
        if matches!(self.cur(), Some(0x65 | 0x45)) {
            self.i += 1;
            if matches!(self.cur(), Some(0x2B | 0x2D)) {
                self.i += 1;
            }
            if !is_digit(self.cur()) {
                return Err(self.report(Tok::Illegal, Some(EXPONENT_MISSING)));
            }
            while is_digit(self.cur()) {
                self.i += 1;
            }
        }
        Ok(())
    }

    /// `ScanLiteral(word)`: the first character already matched.
    fn literal(&mut self, word: &str) -> R {
        let w: Vec<u16> = word.encode_utf16().collect();
        let remaining = self.s.len() - self.i;
        if remaining >= w.len() && self.s[self.i + 1..self.i + w.len()] == w[1..] {
            self.i += w.len();
            return Ok(());
        }
        self.i += 1;
        for k in 0..(w.len() - 1).min(remaining - 1) {
            if w[1 + k] != self.s[self.i] {
                return Err(self.report_char());
            }
            self.i += 1;
        }
        Err(self.report(Tok::Eos, None))
    }

    fn run(&mut self) -> R {
        #[derive(Clone, Copy)]
        enum Cont {
            Obj,
            Arr,
        }
        let mut stack: Vec<Cont> = Vec::new();
        'produce: loop {
            loop {
                self.skip_ws();
                match self.peek() {
                    Tok::Str => {
                        self.i += 1;
                        self.string()?;
                        break;
                    }
                    Tok::Num => {
                        self.number()?;
                        break;
                    }
                    Tok::LBrace => {
                        self.i += 1;
                        if self.check(Tok::RBrace) {
                            break;
                        }
                        stack.push(Cont::Obj);
                        self.expect_next(Tok::Str, PROP_OR_RBRACE)?;
                        self.string()?;
                        self.expect_next(Tok::Colon, COLON)?;
                    }
                    Tok::LBrack => {
                        self.i += 1;
                        if self.check(Tok::RBrack) {
                            break;
                        }
                        stack.push(Cont::Arr);
                    }
                    Tok::True => {
                        self.literal("true")?;
                        break;
                    }
                    Tok::False => {
                        self.literal("false")?;
                        break;
                    }
                    Tok::Null => {
                        self.literal("null")?;
                        break;
                    }
                    _ => return Err(self.report_char()),
                }
            }
            loop {
                match stack.last().copied() {
                    None => {
                        self.skip_ws();
                        if self.peek() != Tok::Eos {
                            return Err(self.report(self.peek(), Some(NON_WS)));
                        }
                        return Ok(());
                    }
                    Some(Cont::Obj) => {
                        if self.check(Tok::Comma) {
                            self.expect_next(Tok::Str, DQ_PROP)?;
                            self.string()?;
                            self.expect_next(Tok::Colon, COLON)?;
                            continue 'produce;
                        }
                        self.expect(Tok::RBrace, COMMA_OR_RBRACE)?;
                        stack.pop();
                    }
                    Some(Cont::Arr) => {
                        if self.check(Tok::Comma) {
                            continue 'produce;
                        }
                        self.expect(Tok::RBrack, COMMA_OR_RBRACK)?;
                        stack.pop();
                    }
                }
            }
        }
    }
}

/// The message of the `SyntaxError` `JSON.parse(text)` throws, or `None` when V8 accepts `text`.
pub fn json_parse_error_message(text: &str) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut p = P { s: &units, i: 0 };
    p.run().err()
}
