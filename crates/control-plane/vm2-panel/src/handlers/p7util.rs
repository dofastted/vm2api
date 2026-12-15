//! Small helpers shared by the P7 handlers (proxies / pools / cluster).

use crate::p7::P7Deps;
use crate::state::PanelState;
use serde_json::Value;

/// The P7 service ports, or `None` when the panel was built without them.
pub fn deps_or_500(state: &PanelState) -> Option<P7Deps> {
    state.p7.as_ref().map(|d| (**d).clone())
}

/// `String(v)` for a JSON value.
pub fn js_string_of(v: &Value) -> String {
    vm2_store::jscompat_local::to_js_string(v)
}

/// `s.length` (UTF-16 code units).
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `decodeURIComponent(p.split('/').pop())`; `None` = `URIError` (escapes to the server's 500).
pub fn decode_last_segment(path: &str) -> Option<String> {
    crate::jscompat_local::decode_uri_component(path.rsplit('/').next().unwrap_or(""))
}

/// `p.split('/')[idx]` (raw, not decoded).
pub fn raw_segment(path: &str, idx: usize) -> String {
    path.split('/').nth(idx).unwrap_or("").to_owned()
}

/// `decodeURIComponent(p.split('/')[idx])`.
pub fn decoded_segment(path: &str, idx: usize) -> Option<String> {
    crate::jscompat_local::decode_uri_component(path.split('/').nth(idx).unwrap_or(""))
}
