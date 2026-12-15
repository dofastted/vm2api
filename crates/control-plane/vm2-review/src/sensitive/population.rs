//! core/sensitive-population.mjs (+ population-egress.mjs gate): the local population-data
//! outbound check — `isValidChineseId18` (:112), `isChineseId15` (:120), `scanPopulationText`
//! (:174), `scanPopulationRequest` (:233) and `populationBlockMessage` (:343).
//! population-egress.mjs keeps this switched off (`populationGuardEnabled = false`, 2026-10-22);
//! [`population_egress_scan`] takes the switch as an argument.

use std::collections::HashSet;
use std::sync::LazyLock;

use vm2_jscompat::encoding::{base64_decode_lenient, utf8_decode_strict};
use vm2_jscompat::json::{self, Value};
use vm2_jscompat::number::number_to_string;
use vm2_jscompat::regexp::{Re, Regex};
use vm2_jscompat::string::{JsString, concat, is_blank, join, trim, w};
use vm2_jscompat::time::now_millis;

use crate::node_consts::sensitive_population::{
    ASCII_ONLY, BINARY_TYPE, BRACKET, BUSINESS_NAME, CN_ADDRESS_KEY, CN_NAME_KEY, CODE_VALUE,
    CODE_VALUE_BODY, CREDENTIAL_ASSIGNMENT, CREDENTIAL_KEY, DESCRIPTION_TEXT, DESCRIPTION_WORD,
    EN_ADDRESS_KEY, EN_NAME_KEY, FIELD_LABEL, HAN, ID_KEY, ID18, MEMBER_ACCESS, PLACEHOLDER_VALUE,
    POP_ID_KEY, POPULATION_CONTEXT, SCHEMA_VALUE, SENSITIVE_POPULATION_BLOCK_MESSAGE,
    SENSITIVE_POPULATION_TRUNCATED_MESSAGE, STRONG_CONTEXT, SYNTHETIC_VALUE, TEXT_MEDIA,
    VALIDATION_TEXT,
};

pub use crate::node_consts::sensitive_population::SENSITIVE_POPULATION_BLOCK_CODE;

const ID_WEIGHTS: [u32; 17] = [7, 9, 10, 5, 8, 4, 2, 1, 6, 3, 7, 9, 10, 5, 8, 4, 2];
const ID_CHECK_CODES: &[u8; 11] = b"10X98765432";
const MAX_CHARS: usize = 8 * 1024 * 1024;
const MAX_NODES: usize = 500_000;
const MAX_DEPTH: usize = 100;
const MAX_DECODE_DEPTH: usize = 4;

fn digits_value(s: &[u16]) -> u32 {
    s.iter().fold(0, |acc, &c| acc * 10 + u32::from(c - 48))
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        2 if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// :98 `validDate`: a real calendar day from 1800 on, not in the future.
fn valid_date(yyyymmdd: &[u16]) -> bool {
    let (year, month, day) = (
        digits_value(&yyyymmdd[..4]),
        digits_value(&yyyymmdd[4..6]),
        digits_value(&yyyymmdd[6..8]),
    );
    if year < 1800
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || day > days_in_month(year, month)
    {
        return false;
    }
    let ms =
        days_from_civil(i64::from(year), i64::from(month), i64::from(day)) as f64 * 86_400_000.0;
    ms <= now_millis()
}

fn is_digit(c: u16) -> bool {
    (48..=57).contains(&c)
}

/// :112 `isValidChineseId18`.
pub fn is_valid_chinese_id18(value: &[u16]) -> bool {
    let id = trim(value);
    let shape = id.len() == 18
        && (49..=56).contains(&id[0])
        && id[1..17].iter().all(|&c| is_digit(c))
        && (is_digit(id[17]) || id[17] == 88 || id[17] == 120);
    if !shape || id[14..17] == w("000")[..] || !valid_date(&id[6..14]) {
        return false;
    }
    let sum: u32 = (0..17).map(|i| u32::from(id[i] - 48) * ID_WEIGHTS[i]).sum();
    let check = id[17];
    let upper = if check == 120 { 88 } else { check };
    u16::from(ID_CHECK_CODES[(sum % 11) as usize]) == upper
}

/// :120 `isChineseId15`.
pub fn is_chinese_id15(value: &[u16]) -> bool {
    let id = trim(value);
    if id.len() != 15
        || !(49..=56).contains(&id[0])
        || !id.iter().all(|&c| is_digit(c))
        || id[12..] == w("000")[..]
    {
        return false;
    }
    valid_date(&concat(&[&w("19"), &id[6..12]]))
}

static NOT_VALUE_PREFIX: Re = Re::new(
    r"^(?:不能为空|不能为null|必填|选填|可空|字符串|字段说明|长度限制)",
    "i",
);
static PLACEHOLDER_SHAPE: Re = Re::new(
    r"^(?:<.*>|\[.*\]|\?+|%s|x{2,}|\*+|-+|\$\{.*\}|@[\w]+)$",
    "i",
);
static MASKED: Re = Re::new(r"\*|\[REDACTED\]|\[MASKED\]", "i");
static IDENT: Re = Re::new(r"^[A-Za-z_$][\w$]*$", "");
static CONSTANT: Re = Re::new(r"^[A-Z][A-Z0-9_]*$", "");
static CAMEL: Re = Re::new(r"^[a-z]+[A-Z]", "");
static LATIN_NAME: Re = Re::new(
    r"^[A-Za-zÀ-ɏ][A-Za-zÀ-ɏ.'-]*(?:\s+[A-Za-zÀ-ɏ][A-Za-zÀ-ɏ.'-]*){0,3}$",
    "",
);
static LOWER_LATIN: Re = Re::new(r"[a-zà-ÿ]", "");
static LOOKS_ADDRESS: Re = Re::new(
    r"(?:省|市|区|县|镇|乡|村|街|路|道|巷|号|栋|幢|楼|室|社区|小区|学院|学校|大学|中学|小学|高中|初中|宿舍|厂)",
    "",
);
static CODE_EXPR: Re = Re::new(r"=>|\/\*|\/\/|`|[A-Za-z_$][\w$]*\s*\(", "");
static OPENS_BRACKET: Re = Re::new(r"^[\[{(<]", "");
static ANY_DIGIT: Re = Re::new(r"\d", "");
static ANY_LATIN: Re = Re::new(r"[A-Za-z]", "");
static ANY_SPACE: Re = Re::new(r"\s", "");
static ID_IN_VALUE: Re = Re::new(r"(?:身份证|户籍地址|暂住地址|居住证号)", "");
static PRIVATE_KEY: Re = Re::new(
    r"-----BEGIN (?:[A-Z]+ )?PRIVATE KEY-----[\s\S]*?-----END (?:[A-Z]+ )?PRIVATE KEY-----",
    "g",
);
static GROUPED_ID: Re = Re::new(
    r"(?<![\p{L}\p{N}_])(?:\d[ \t-]?){17}[\dXx](?![\p{L}\p{N}_])",
    "gu",
);
static POP_ID_SHAPE: Re = Re::new(r"^[\p{L}\p{N}/-]{3,64}$", "u");
static RECORD_KEYS: Re = Re::new(
    r#""(?:name|address|household|residence|hukou|zanzhu)"\s*:"#,
    "",
);
static BASE64_TEXT: Re = Re::new(r"^[A-Za-z0-9+/\s]*={0,2}$", "");
static CONTROL: Re = Re::new(r"[\u0000-\u0008\u000e-\u001f]", "");
static JSONISH_OR_DATA: Re = Re::new(r#"^\s*(?:[\[{"]|data:)"#, "");
static ENCODED_KEY: Re = Re::new(
    r"^(?:base64|encoded[_-]?(?:text|content)|text[_-]?base64)$",
    "i",
);
static JSONISH: Re = Re::new(r#"^\s*[\[{"]"#, "");
static DATA_URI: Re = Re::new(r"^data:([^;,]+)(?:;charset=[^;,]+)?;base64,([\s\S]+)$", "i");
static DATA_MEDIA: Re = Re::new(r"^data:([^;,]+)", "i");
static UNICODE_ESCAPE: Re = Re::new(r"\\u([0-9a-f]{4})", "gi");
static ESCAPED_QUOTE: Re = Re::new(r#"\\(["'])"#, "g");

fn han_count(v: &[u16]) -> usize {
    HAN.find_all(v).len()
}

fn is_description(v: &[u16]) -> bool {
    DESCRIPTION_TEXT.test(v) && !ANY_DIGIT.test(v) && DESCRIPTION_WORD.test(v)
}

fn is_code_value(v: &[u16]) -> bool {
    if CODE_VALUE.test(v) || BRACKET.test(v) || MEMBER_ACCESS.test(v) {
        return true;
    }
    if !IDENT.test(v) {
        return false;
    }
    CONSTANT.test(v) || CAMEL.test(v)
}

fn synthetic_value(v: &[u16]) -> bool {
    SYNTHETIC_VALUE.test(v)
}

/// :125 `dataValue`.
fn data_value(value: &[u16]) -> bool {
    let text = trim(value);
    !text.is_empty()
        && !SCHEMA_VALUE.test(text)
        && !NOT_VALUE_PREFIX.test(text)
        && !PLACEHOLDER_SHAPE.test(text)
        && !MASKED.test(text)
        && !CODE_VALUE_BODY.test(text)
        && !MEMBER_ACCESS.test(text)
        && !FIELD_LABEL.test(text)
}

fn person_value(v: &[u16], cn: bool) -> bool {
    if !data_value(v) || synthetic_value(v) || is_code_value(v) || is_description(v) {
        return false;
    }
    if PLACEHOLDER_VALUE.test(v) || VALIDATION_TEXT.test(v) {
        return false;
    }
    if cn && ASCII_ONLY.test(v) {
        return false;
    }
    if han_count(v) >= 2 {
        return !BUSINESS_NAME.test(v);
    }
    if cn || han_count(v) > 0 {
        return false;
    }
    LATIN_NAME.test(v) && LOWER_LATIN.test(v)
}

fn address_value(v: &[u16], cn: bool) -> bool {
    if !data_value(v) || synthetic_value(v) {
        return false;
    }
    if PLACEHOLDER_VALUE.test(v) || VALIDATION_TEXT.test(v) {
        return false;
    }
    let looks_address = LOOKS_ADDRESS.test(v);
    if MEMBER_ACCESS.test(v) || CODE_EXPR.test(v) {
        return false;
    }
    if OPENS_BRACKET.test(v) && !looks_address {
        return false;
    }
    if v.contains(&0x2F) && !ANY_DIGIT.test(v) {
        return false;
    }
    if BRACKET.test(v) && !looks_address {
        return false;
    }
    if is_description(v) && !looks_address {
        return false;
    }
    if han_count(v) >= 2 {
        return true;
    }
    if cn {
        return false;
    }
    ANY_LATIN.test(v) && ANY_DIGIT.test(v) && ANY_SPACE.test(v)
}

/// The compiled `fieldMatches` regex for one key source.
fn field_regex(key: &str) -> Regex {
    let pattern = format!(
        r#"(?<![\p{{L}}\p{{N}}_]){key}["'\]]?\s*[:：=]\s*(?:"([^"\n]*)"|'([^'\n]*)'|([^\s,，;；}}\]\n]+))"#
    );
    Regex::new(&pattern, "giu").expect("field pattern compiles")
}

struct FieldRegexes {
    id: Regex,
    pop_id: Regex,
    cn_name: Regex,
    en_name: Regex,
    cn_address: Regex,
    en_address: Regex,
}

static FIELDS: LazyLock<FieldRegexes> = LazyLock::new(|| FieldRegexes {
    id: field_regex(ID_KEY),
    pop_id: field_regex(POP_ID_KEY),
    cn_name: field_regex(CN_NAME_KEY),
    en_name: field_regex(EN_NAME_KEY),
    cn_address: field_regex(CN_ADDRESS_KEY),
    en_address: field_regex(EN_ADDRESS_KEY),
});

/// :139 `fieldMatches` values (all of them, trimmed).
fn field_values(re: &Regex, text: &[u16]) -> Vec<JsString> {
    re.iter(text)
        .map(|m| {
            trim(
                m.get(text, 1)
                    .or_else(|| m.get(text, 2))
                    .or_else(|| m.get(text, 3))
                    .unwrap_or(&[]),
            )
            .to_vec()
        })
        .collect()
}

#[derive(Clone, Copy)]
enum FieldKind {
    Name { cn: bool },
    Address { cn: bool },
}

fn field_is_data(re: &Regex, text: &[u16], kind: FieldKind) -> bool {
    field_values(re, text).iter().any(|v| match kind {
        FieldKind::Name { cn } => person_value(v, cn),
        FieldKind::Address { cn } => address_value(v, cn),
    })
}

/// :154 `credentialView`: scalar credential values out of the view (never out of the request).
fn credential_view(text: &[u16]) -> JsString {
    let replaced = CREDENTIAL_ASSIGNMENT.replace_with(text, |m| {
        let full = m.text(text);
        let key = m.get(text, 1).unwrap_or(&[]);
        let value = m
            .get(text, 2)
            .or_else(|| m.get(text, 3))
            .or_else(|| m.get(text, 4))
            .unwrap_or(&[]);
        if !CREDENTIAL_KEY.test(key) || POPULATION_CONTEXT.test(value) || ID_IN_VALUE.test(value) {
            return full.to_vec();
        }
        concat(&[key, &w("=[OPERATIONAL_CREDENTIAL]")])
    });
    PRIVATE_KEY.replace(&replaced, &w("[OPERATIONAL_PRIVATE_KEY]"))
}

/// `{ hit, reasons }` of the text scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PopulationTextScan {
    pub hit: bool,
    pub reasons: Vec<&'static str>,
}

/// :174 `scanPopulationText`.
pub fn scan_population_text(text: &[u16]) -> PopulationTextScan {
    let body = credential_view(text);
    let mut reasons: Vec<&'static str> = Vec::new();
    if is_blank(&body) {
        return PopulationTextScan::default();
    }
    if ID18
        .iter(&body)
        .any(|m| is_valid_chinese_id18(m.text(&body)))
    {
        reasons.push("id18");
    }
    if !reasons.contains(&"id18") {
        let grouped = GROUPED_ID.iter(&body).any(|m| {
            let compact: JsString = m
                .text(&body)
                .iter()
                .copied()
                .filter(|&c| !matches!(c, 32 | 9 | 45))
                .collect();
            compact.len() == 18 && is_valid_chinese_id18(&compact)
        });
        if grouped {
            reasons.push("id18");
        }
    }
    let f = &*FIELDS;
    let id_data = field_values(&f.id, &body)
        .iter()
        .any(|v| is_valid_chinese_id18(v) || is_chinese_id15(v));
    if id_data {
        reasons.push("id_field");
    }
    let pop_id = field_values(&f.pop_id, &body)
        .iter()
        .any(|v| data_value(v) && !synthetic_value(v) && POP_ID_SHAPE.test(v) && ANY_DIGIT.test(v));
    if pop_id {
        reasons.push("population_id_field");
    }
    let explicit_name = field_is_data(&f.cn_name, &body, FieldKind::Name { cn: true });
    let explicit_address = field_is_data(&f.cn_address, &body, FieldKind::Address { cn: true });
    let name = explicit_name || field_is_data(&f.en_name, &body, FieldKind::Name { cn: false });
    let address =
        explicit_address || field_is_data(&f.en_address, &body, FieldKind::Address { cn: false });
    if POPULATION_CONTEXT.test(&body) {
        let strong = STRONG_CONTEXT.test(&body);
        if name && ((explicit_name && strong) || address || id_data || pop_id) {
            reasons.push("name_record");
        }
        if address && ((explicit_address && strong) || name || id_data || pop_id) {
            reasons.push("address_record");
        }
        if [name, address, id_data, pop_id]
            .iter()
            .filter(|b| **b)
            .count()
            >= 2
        {
            reasons.push("population_record");
        }
        if name && address && RECORD_KEYS.test(&body) {
            reasons.push("record_keys");
        }
    }
    let mut seen = HashSet::new();
    reasons.retain(|r| seen.insert(*r));
    PopulationTextScan {
        hit: !reasons.is_empty(),
        reasons,
    }
}

/// :216 `decodedText`.
fn decoded_text(data: &[u16]) -> Option<JsString> {
    if data.is_empty() || data.len() > MAX_CHARS * 2 || !BASE64_TEXT.test(data) {
        return None;
    }
    let text = utf8_decode_strict(&base64_decode_lenient(data), true)?;
    if CONTROL.test(&text) {
        None
    } else {
        Some(text)
    }
}

/// One request part to scan. `List` is a JS array literal built by the caller
/// (`policyBody: [policyBody, policyDocumentOverride]`); its elements keep their identity.
pub enum ScanSource<'a> {
    One(&'a Value),
    List(Vec<Option<&'a Value>>),
}

enum Node<'a> {
    Borrowed(&'a Value),
    Owned(Box<Value>),
    Text(JsString),
    List(Vec<Option<&'a Value>>),
}

struct Item<'a> {
    node: Node<'a>,
    depth: usize,
    decode_depth: usize,
    key: JsString,
}

struct Walk {
    chunks: Vec<JsString>,
    chars: usize,
    nodes: usize,
    truncated: bool,
    seen: HashSet<usize>,
}

impl Walk {
    fn add(&mut self, text: JsString) {
        self.chars += text.len();
        if self.chars > MAX_CHARS {
            self.truncated = true;
            return;
        }
        self.chunks.push(text);
    }

    fn keyed(key: &[u16], text: &[u16]) -> JsString {
        if key.is_empty() {
            text.to_vec()
        } else {
            concat(&[key, &w(": "), text])
        }
    }

    /// Process one stack item; children go onto `stack` (DFS order as Node's single stack).
    fn step<'a>(&mut self, item: Item<'a>, stack: &mut Vec<Item<'a>>) -> Result<(), ()> {
        self.nodes += 1;
        if self.nodes > MAX_NODES || item.depth > MAX_DEPTH {
            self.truncated = true;
            return Err(());
        }
        let Item {
            node,
            depth,
            decode_depth,
            key,
        } = item;
        let value: &Value = match &node {
            Node::Text(t) => return self.scalar(t, true, &key, depth, decode_depth, stack),
            Node::List(items) => {
                if items.len() + self.nodes > MAX_NODES {
                    self.truncated = true;
                    return Err(());
                }
                for v in items.iter().rev() {
                    // A missing element is still a node (`value == null → continue` after counting).
                    let node = match v {
                        Some(v) => Node::Borrowed(v),
                        None => Node::Owned(Box::new(Value::Null)),
                    };
                    stack.push(Item {
                        node,
                        depth: depth + 1,
                        decode_depth,
                        key: Vec::new(),
                    });
                }
                return Ok(());
            }
            Node::Borrowed(v) => v,
            Node::Owned(v) => v,
        };
        match value {
            Value::Null | Value::Bool(_) => Ok(()),
            Value::String(s) => self.scalar(s, true, &key, depth, decode_depth, stack),
            Value::Number(n) => self.scalar(
                &w(&number_to_string(*n)),
                false,
                &key,
                depth,
                decode_depth,
                stack,
            ),
            Value::Array(_) | Value::Object(_) => {
                if let Node::Borrowed(v) = node {
                    if !self.seen.insert(std::ptr::from_ref(v) as usize) {
                        return Ok(());
                    }
                    self.container(v, depth, decode_depth, stack, Node::Borrowed)
                } else if let Node::Owned(v) = node {
                    // Parsed/decoded values are fresh objects: never seen before. Their children
                    // are cloned out so the stack owns them (same order, same counts).
                    self.container(&v, depth, decode_depth, stack, |c| {
                        Node::Owned(Box::new(c.clone()))
                    })
                } else {
                    Ok(())
                }
            }
        }
    }

    fn container<'a, 'v>(
        &mut self,
        value: &'v Value,
        depth: usize,
        decode_depth: usize,
        stack: &mut Vec<Item<'a>>,
        wrap: impl Fn(&'v Value) -> Node<'a>,
    ) -> Result<(), ()> {
        match value {
            Value::Array(items) => {
                if items.len() + self.nodes > MAX_NODES {
                    self.truncated = true;
                    return Err(());
                }
                for child in items.iter().rev() {
                    stack.push(Item {
                        node: wrap(child),
                        depth: depth + 1,
                        decode_depth,
                        key: Vec::new(),
                    });
                }
                Ok(())
            }
            Value::Object(obj) => {
                let truthy_str = |k: &str| match value.get(k) {
                    Some(v) if v.truthy() => json::to_js_string(v),
                    _ => Vec::new(),
                };
                let inline_media = match value.get_str("file_data") {
                    Some(fd) => DATA_MEDIA
                        .find(fd)
                        .and_then(|m| m.get(fd, 1).map(<[u16]>::to_vec))
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                let mut media = truthy_str("media_type");
                for k in ["mime_type", "mimeType"] {
                    if media.is_empty() {
                        media = truthy_str(k);
                    }
                }
                if media.is_empty() {
                    media = inline_media;
                }
                let encoded_source =
                    crate::js::is(Some(value), "type", "base64") && value.get_str("data").is_some();
                let source_media = match value.get("source").and_then(|s| s.get("media_type")) {
                    Some(v) if v.truthy() => json::to_js_string(v),
                    _ => media.clone(),
                };
                let binary = (BINARY_TYPE.test(&truthy_str("type"))
                    && !TEXT_MEDIA.test(&source_media))
                    || (encoded_source && !TEXT_MEDIA.test(&media));
                if encoded_source && TEXT_MEDIA.test(&media) {
                    if let Some(decoded) = decoded_text(value.get_str("data").unwrap_or(&[])) {
                        stack.push(Item {
                            node: Node::Text(decoded),
                            depth: depth + 1,
                            decode_depth: decode_depth + 1,
                            key: Vec::new(),
                        });
                    }
                }
                let skip_binary = ["data", "file_data", "image_url", "url", "audio", "video"];
                let structural = ["input_schema", "parameters"]
                    .iter()
                    .any(|k| crate::js::truthy(value.get(k)))
                    || crate::js::is(Some(value), "type", "tool_use")
                    || crate::js::is(Some(value), "type", "function")
                    || crate::js::truthy(value.get("role"));
                for (child_key, child) in obj.iter() {
                    let is_key = |k: &str| vm2_jscompat::string::eq_str(child_key, k);
                    if (encoded_source && is_key("data"))
                        || (binary && skip_binary.iter().any(|k| is_key(k)))
                    {
                        continue;
                    }
                    self.add(child_key.clone());
                    if self.truncated {
                        break;
                    }
                    let key = if is_key("name") && structural {
                        Vec::new()
                    } else {
                        child_key.clone()
                    };
                    stack.push(Item {
                        node: wrap(child),
                        depth: depth + 1,
                        decode_depth,
                        key,
                    });
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn scalar<'a>(
        &mut self,
        text: &[u16],
        is_string: bool,
        key: &[u16],
        depth: usize,
        decode_depth: usize,
        stack: &mut Vec<Item<'a>>,
    ) -> Result<(), ()> {
        if CREDENTIAL_KEY.test(key) && !POPULATION_CONTEXT.test(text) && !ID_IN_VALUE.test(text) {
            return Ok(());
        }
        self.add(Self::keyed(key, text));
        if self.truncated || !is_string {
            return Ok(());
        }
        if decode_depth >= MAX_DECODE_DEPTH {
            if JSONISH_OR_DATA.test(text) || ENCODED_KEY.test(key) {
                self.truncated = true;
            }
            return Ok(());
        }
        if JSONISH.test(text) {
            if let Ok(parsed) = json::parse_units(text) {
                if !parsed.is_nullish()
                    && !matches!(&parsed, Value::String(s) if s.as_slice() == text)
                {
                    stack.push(Item {
                        node: Node::Owned(Box::new(parsed)),
                        depth: depth + 1,
                        decode_depth: decode_depth + 1,
                        key: Vec::new(),
                    });
                }
            }
        }
        let uri = DATA_URI.find(text);
        let text_uri = uri
            .as_ref()
            .is_some_and(|m| TEXT_MEDIA.test(m.get(text, 1).unwrap_or(&[])));
        if text_uri || ENCODED_KEY.test(key) {
            let data = match &uri {
                Some(m) => m.get(text, 2).unwrap_or(&[]),
                None => text,
            };
            if let Some(decoded) = decoded_text(data) {
                stack.push(Item {
                    node: Node::Text(decoded),
                    depth: depth + 1,
                    decode_depth: decode_depth + 1,
                    key: Vec::new(),
                });
            }
        }
        Ok(())
    }
}

/// `{ hit, reasons, truncated }`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PopulationScan {
    pub hit: bool,
    pub reasons: Vec<&'static str>,
    pub truncated: bool,
}

/// :233 `scanPopulationRequest({ inbound, body, policyBody })`: pass the parts in that order.
pub fn scan_population_request(sources: &[Option<ScanSource>]) -> PopulationScan {
    let mut stack: Vec<Item> = Vec::new();
    for s in sources.iter().flatten() {
        let node = match s {
            ScanSource::One(v) if v.is_nullish() => continue,
            ScanSource::One(v) => Node::Borrowed(v),
            ScanSource::List(items) => Node::List(items.clone()),
        };
        stack.push(Item {
            node,
            depth: 0,
            decode_depth: 0,
            key: Vec::new(),
        });
    }
    let mut walk = Walk {
        chunks: Vec::new(),
        chars: 0,
        nodes: 0,
        truncated: false,
        seen: HashSet::new(),
    };
    while !walk.truncated {
        let Some(item) = stack.pop() else { break };
        if walk.step(item, &mut stack).is_err() {
            break;
        }
    }
    let view = join(&walk.chunks, &w("\n"));
    let unescaped = UNICODE_ESCAPE.replace_with(&view, |m| {
        let hex = m.get(&view, 1).unwrap_or(&[]);
        let code = hex.iter().fold(0u32, |acc, &c| {
            acc * 16
                + char::from_u32(u32::from(c))
                    .and_then(|ch| ch.to_digit(16))
                    .unwrap_or(0)
        });
        vec![code as u16]
    });
    let normalized = ESCAPED_QUOTE.replace(&unescaped, &w("$1"));
    let mut result = scan_population_text(&normalized);
    if walk.truncated {
        result.reasons.push("scan_truncated");
    }
    let mut seen = HashSet::new();
    result.reasons.retain(|r| seen.insert(*r));
    PopulationScan {
        hit: !result.reasons.is_empty(),
        reasons: result.reasons,
        truncated: walk.truncated,
    }
}

/// population-egress.mjs:17 `populationEgressError`'s decision: `None` when the guard is off or
/// nothing was found, else the scan (the caller builds the 403 `sensitive_population_blocked`).
pub fn population_egress_scan(
    enabled: bool,
    sources: &[Option<ScanSource>],
) -> Option<PopulationScan> {
    if !enabled {
        return None;
    }
    let scan = scan_population_request(sources);
    scan.hit.then_some(scan)
}

/// :343 `populationBlockMessage`.
pub fn population_block_message(scan: &PopulationScan) -> &'static str {
    if scan.reasons.contains(&"scan_truncated") {
        SENSITIVE_POPULATION_TRUNCATED_MESSAGE
    } else {
        SENSITIVE_POPULATION_BLOCK_MESSAGE
    }
}
