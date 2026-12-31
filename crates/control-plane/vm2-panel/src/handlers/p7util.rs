use crate::p7::P7Deps;
use crate::state::PanelState;
use serde_json::Value;

pub fn deps_or_500(state: &PanelState) -> Option<P7Deps> {
    state.p7.as_ref().map(|d| (**d).clone())
}

pub fn js_string_of(v: &Value) -> String {
    vm2_store::jscompat_local::to_js_string(v)
}

pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

pub fn decode_last_segment(path: &str) -> Option<String> {
    crate::jscompat_local::decode_uri_component(path.rsplit('/').next().unwrap_or(""))
}

pub fn raw_segment(path: &str, idx: usize) -> String {
    path.split('/').nth(idx).unwrap_or("").to_owned()
}

pub fn decoded_segment(path: &str, idx: usize) -> Option<String> {
    crate::jscompat_local::decode_uri_component(path.split('/').nth(idx).unwrap_or(""))
}
