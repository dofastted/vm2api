use crate::js::rs;
use vm2_jscompat::json::Value;
use vm2_jscompat::string::{JsString, slice_head, w};
use vm2_review::refusal as r;

pub use vm2_review::refusal::{
    REFUSAL_SIMILARITY, REFUSAL_SIMILARITY_MIN_CHARS, SHORT_ASK_SIMILARITY, encode_signature,
    fnv1a, gram_similarity, refusal_signature, signature_similarity,
};

pub fn refusal_fingerprint(body: &Value, inbound: Option<&Value>) -> String {
    r::refusal_fingerprint(Some(body), Some(inbound.unwrap_or(body)))
}

pub fn refusal_preview_units(body: &Value, inbound: Option<&Value>) -> JsString {
    r::refusal_preview(Some(body), Some(inbound.unwrap_or(body)))
}

pub fn refusal_preview(body: &Value, inbound: Option<&Value>) -> String {
    rs(&refusal_preview_units(body, inbound))
}

pub fn refusal_strict_document(inbound: &Value, body: Option<&Value>) -> JsString {
    r::refusal_strict_document(Some(inbound), Some(body.unwrap_or(inbound)))
}

pub fn refusal_prompt_signature(inbound: &Value, body: Option<&Value>) -> Option<String> {
    r::refusal_prompt_signature(Some(inbound), Some(body.unwrap_or(inbound)))
}

pub fn refusal_prompt_signature_strict(inbound: &Value, body: Option<&Value>) -> Option<String> {
    r::refusal_prompt_signature_strict(Some(inbound), Some(body.unwrap_or(inbound)))
}

pub fn refusal_request_signature(inbound: &Value, body: Option<&Value>) -> Option<Vec<u32>> {
    r::refusal_signature(&refusal_strict_document(inbound, body))
}

pub fn ask_grams(text: &str) -> Option<String> {
    r::ask_grams(&w(text))
}

pub fn decode_signature(raw: Option<&str>) -> Option<Vec<u32>> {
    r::decode_signature(&w(raw?))
}

pub fn tool_names_of(body: &Value) -> Vec<String> {
    r::tool_names_of(Some(body)).iter().map(|n| rs(n)).collect()
}

pub fn refusal_ask_turns(inbound: &Value, body: Option<&Value>) -> Vec<JsString> {
    r::refusal_ask_turns(Some(inbound), Some(body.unwrap_or(inbound)))
}

pub fn clip(s: &str, n: usize) -> String {
    rs(slice_head(&w(s), n))
}
