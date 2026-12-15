//! policy-document.mjs:262-426: `clip`, `jsonStringLength`, `clipLengths` and
//! `boundedPolicyDocument`, the document cut to the judge's window. The document length is
//! tracked incrementally like the 2.0.148.2 Node version (byte-identical to the older
//! re-serializing version).

use vm2_jscompat::json::{self, Object, Value, json_string_len, unit_cost};
use vm2_jscompat::string::{JsString, concat, is_blank, slice_head, slice_tail, w};

use super::read::read_policy_document;
use crate::node_consts::policy_document::CLIP_MARKER;

/// Newest tool results kept until the caller's and the human's text have been trimmed.
const TOOL_EVIDENCE_FLOOR: usize = 2;

fn marker() -> JsString {
    w(CLIP_MARKER)
}

/// policy-document.mjs:262 `clip(text, length)`: head + marker + tail in UTF-16 units.
pub fn clip(text: &[u16], length: i64) -> JsString {
    if length <= 0 {
        return Vec::new();
    }
    let length = length as usize;
    if text.len() <= length {
        return text.to_vec();
    }
    if length < 20 {
        return slice_tail(text, length).to_vec();
    }
    let marker = marker();
    let keep = length - marker.len();
    let head = keep.div_ceil(2);
    concat(&[
        slice_head(text, head),
        &marker,
        slice_tail(text, keep - head),
    ])
}

/// `JSON.stringify(clip(text, length)).length` for any `length`, from one pass (policy-document.mjs:303).
struct ClipLengths<'a> {
    text: &'a [u16],
    pre: Vec<usize>,
    marker_cost: usize,
    marker_len: usize,
}

impl<'a> ClipLengths<'a> {
    fn new(text: &'a [u16]) -> Self {
        let mut pre = Vec::with_capacity(text.len() + 1);
        pre.push(0);
        let mut acc = 0;
        for i in 0..text.len() {
            acc += unit_cost(text, i);
            pre.push(acc);
        }
        let marker = marker();
        Self {
            text,
            pre,
            marker_cost: json_string_len(&marker) - 2,
            marker_len: marker.len(),
        }
    }

    fn split(&self, cut: usize) -> bool {
        let n = self.text.len();
        cut > 0
            && cut < n
            && (0xD800..=0xDBFF).contains(&self.text[cut - 1])
            && (0xDC00..=0xDFFF).contains(&self.text[cut])
    }

    fn head_cost(&self, end: usize) -> usize {
        self.pre[end] + if self.split(end) { 5 } else { 0 }
    }

    fn tail_cost(&self, start: usize) -> usize {
        self.pre[self.text.len()] - self.pre[start] + if self.split(start) { 5 } else { 0 }
    }

    fn len(&self, length: usize) -> usize {
        let n = self.text.len();
        if length == 0 {
            return 2;
        }
        if n <= length {
            return 2 + self.pre[n];
        }
        if length < 20 {
            return 2 + self.tail_cost(n - length);
        }
        let keep = length - self.marker_len;
        let head = keep.div_ceil(2);
        2 + self.head_cost(head) + self.marker_cost + self.tail_cost(n - (keep - head))
    }
}

struct Bounder {
    doc: Object,
    size: usize,
    max: usize,
}

/// Where a text field lives in the document.
#[derive(Clone, Copy)]
enum Slot<'k> {
    Field(&'k str),
    Item(&'k str, usize),
}

impl Bounder {
    fn fits(&self) -> bool {
        self.size <= self.max
    }

    fn read(&self, slot: Slot) -> JsString {
        match slot {
            Slot::Field(k) => self
                .doc
                .get(k)
                .and_then(Value::as_str)
                .unwrap_or(&[])
                .to_vec(),
            Slot::Item(k, i) => match self.doc.get(k) {
                Some(Value::Array(items)) => items[i].as_str().unwrap_or(&[]).to_vec(),
                _ => Vec::new(),
            },
        }
    }

    fn write(&mut self, slot: Slot, v: JsString) {
        match slot {
            Slot::Field(k) => self.doc.set(k, Value::String(v)),
            Slot::Item(k, i) => {
                if let Some(Value::Array(items)) = self.doc.get_mut(k) {
                    items[i] = Value::String(v);
                }
            }
        }
    }

    /// Set a `true` flag, tracking the size like Node (policy-document.mjs:351).
    fn flag(&mut self, key: &str) {
        let key_len = key.encode_utf16().count();
        match self.doc.get(key) {
            Some(before) => {
                let before_len = json::stringify_len(before);
                self.size = self.size + 4 - before_len;
            }
            None => self.size += key_len + 8,
        }
        self.doc.set(key, Value::Bool(true));
    }

    /// policy-document.mjs:369 `fitField`.
    fn fit_field(&mut self, slot: Slot) -> bool {
        let text = self.read(slot);
        let base = self.size - json_string_len(&text);
        if base + 2 > self.max {
            self.write(slot, Vec::new());
            self.size = base + 2;
            return false;
        }
        let lengths = ClipLengths::new(&text);
        let (mut lo, mut hi) = (0usize, text.len());
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            if base + lengths.len(mid) <= self.max {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let new_size = base + lengths.len(lo);
        self.write(slot, clip(&text, lo as i64));
        self.size = new_size;
        true
    }

    fn list_len(&self, key: &str) -> usize {
        self.doc
            .get(key)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    }

    /// policy-document.mjs:390 `shrinkList`.
    fn shrink_list(&mut self, key: &str, min_keep: usize, floor: usize) {
        while !self.fits() && self.list_len(key) > floor {
            let first = self.read(Slot::Item(key, 0));
            let kept = self.fit_field(Slot::Item(key, 0));
            let now = self.read(Slot::Item(key, 0));
            if !kept || now.len() < min_keep.min(first.len()) {
                let comma = usize::from(self.list_len(key) > 1);
                self.size -= json_string_len(&now) + comma;
                if let Some(Value::Array(items)) = self.doc.get_mut(key) {
                    items.remove(0);
                }
            }
        }
    }

    /// policy-document.mjs:401 `shrinkTools`.
    fn shrink_tools(&mut self, floor: usize) {
        let has = matches!(self.doc.get("tool_evidence"), Some(Value::Array(items)) if items.len() > floor);
        if self.fits() || !has {
            return;
        }
        if !matches!(
            self.doc.get("tool_evidence_truncated"),
            Some(Value::Bool(true))
        ) {
            self.flag("tool_evidence_truncated");
        }
        self.shrink_list("tool_evidence", 64, floor);
    }
}

/// `String(value || '').slice(-maxChars)` for a non-document input.
fn tail_of(value: &[u16], max_chars: usize) -> JsString {
    slice_tail(value, max_chars).to_vec()
}

/// policy-document.mjs:340 `boundedPolicyDocument(value, maxChars)`.
pub fn bounded_policy_document(value: &[u16], max_chars: usize) -> JsString {
    let Some(mut doc) = read_policy_document(value) else {
        // JS `slice(-0)` is the whole string.
        return tail_of(value, max_chars);
    };
    let current_blank = is_blank(
        doc.get("current_user_request")
            .and_then(Value::as_str)
            .unwrap_or(&[]),
    );
    let instructions_blank = match doc.get("client_instructions") {
        Some(Value::Array(items)) => items.iter().all(|t| is_blank(t.as_str().unwrap_or(&[]))),
        _ => true,
    };
    if current_blank && instructions_blank {
        return Vec::new();
    }
    doc.remove("omitted");
    let size = json::stringify_len(&Value::Object(doc.clone()));
    let mut b = Bounder {
        doc,
        size,
        max: max_chars,
    };
    if b.fits() {
        return json::stringify(&Value::Object(b.doc));
    }
    b.flag("source_text_truncated");
    b.shrink_tools(TOOL_EVIDENCE_FLOOR);
    b.shrink_list("client_instructions", 32, 0);
    b.shrink_list("prior_user_requests", 32, 0);
    b.shrink_tools(0);
    if !b.fits() && b.doc.get("assistant_context").is_some_and(Value::truthy) {
        b.fit_field(Slot::Field("assistant_context"));
    }
    if !b.fits() && b.doc.get("adopted_reference").is_some_and(Value::truthy) {
        b.fit_field(Slot::Field("adopted_reference"));
    }
    if !b.fits()
        && b.doc
            .get("current_user_request")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
    {
        b.fit_field(Slot::Field("current_user_request"));
    }
    let result = json::stringify(&Value::Object(b.doc));
    if result.len() <= max_chars {
        result
    } else {
        Vec::new()
    }
}

/// jev-intercept.mjs:1323 `sliceJevState` (upstream window for a non-document state).
pub fn slice_jev_state(text: &[u16], max_chars: f64) -> JsString {
    const OMIT: &str = "\n...[omitted]...\n";
    if !max_chars.is_finite() || max_chars <= 0.0 || (text.len() as f64) <= max_chars {
        return text.to_vec();
    }
    let limit = max_chars as usize;
    if max_chars < 1024.0 {
        return slice_tail(text, max_chars.trunc() as usize).to_vec();
    }
    let marker = w(OMIT);
    let head = ((max_chars - marker.len() as f64) * 0.3).floor() as usize;
    let tail = limit - marker.len() - head;
    concat(&[slice_head(text, head), &marker, slice_tail(text, tail)])
}
