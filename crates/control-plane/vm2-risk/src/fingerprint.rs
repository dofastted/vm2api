//! Refusal fingerprints and near-duplicate matching (core/refusal-guard.mjs :301-387, :1055;
//! core/refusal-similarity.mjs). The text pipeline is [`vm2_review::refusal`]; this module gives it
//! a `String` API.
//!
//! Exact bytes: `refusalFingerprint` = sha256(JSON.stringify({ model, prompt, tools[, attachments] }))
//! where `prompt` = normalizeText(extractPrompt(inbound, body, LEGACY_PROMPT_SCAN).joined + '\n' +
//! inbound.prompt); the JSON is V8's `JSON.stringify` (UTF-16 escapes, JS property order).

use crate::js::rs;
use vm2_jscompat::json::Value;
use vm2_jscompat::string::{JsString, slice_head, w};
use vm2_review::refusal as r;

pub use vm2_review::refusal::{
    REFUSAL_SIMILARITY, REFUSAL_SIMILARITY_MIN_CHARS, SHORT_ASK_SIMILARITY, encode_signature,
    fnv1a, gram_similarity, refusal_signature, signature_similarity,
};

/// `refusalFingerprint(body, inbound)` (note the argument order). `inbound: None` = same as body.
pub fn refusal_fingerprint(body: &Value, inbound: Option<&Value>) -> String {
    r::refusal_fingerprint(Some(body), Some(inbound.unwrap_or(body)))
}

/// `refusalPreview(body, inbound)`: the latest cleaned user ask, 240 UTF-16 units (JS string).
pub fn refusal_preview_units(body: &Value, inbound: Option<&Value>) -> JsString {
    r::refusal_preview(Some(body), Some(inbound.unwrap_or(body)))
}

/// [`refusal_preview_units`] as the text PostgreSQL stores (a lone surrogate becomes U+FFFD, as
/// node-postgres encodes it).
pub fn refusal_preview(body: &Value, inbound: Option<&Value>) -> String {
    rs(&refusal_preview_units(body, inbound))
}

/// `refusalStrictDocument(inbound, body)`: cleaned user turns for the MinHash; `""` with
/// attachments.
pub fn refusal_strict_document(inbound: &Value, body: Option<&Value>) -> JsString {
    r::refusal_strict_document(Some(inbound), Some(body.unwrap_or(inbound)))
}

/// `refusalPromptSignature(inbound, body)`: the encoded 128-slot MinHash, `None` when the document
/// is shorter than 512 normalized characters (or carries attachments).
pub fn refusal_prompt_signature(inbound: &Value, body: Option<&Value>) -> Option<String> {
    r::refusal_prompt_signature(Some(inbound), Some(body.unwrap_or(inbound)))
}

/// Safe opt-in variant of [`refusal_prompt_signature`] that skips MinHash on degenerate multi-turn
/// Agent conversations where shared history dominates the latest short user turn.
pub fn refusal_prompt_signature_strict(inbound: &Value, body: Option<&Value>) -> Option<String> {
    r::refusal_prompt_signature_strict(Some(inbound), Some(body.unwrap_or(inbound)))
}

/// `refusalSignature(refusalStrictDocument(inbound, body))`.
pub fn refusal_request_signature(inbound: &Value, body: Option<&Value>) -> Option<Vec<u32>> {
    r::refusal_signature(&refusal_strict_document(inbound, body))
}

/// `askGrams(text)`.
pub fn ask_grams(text: &str) -> Option<String> {
    r::ask_grams(&w(text))
}

/// `decodeSignature(raw)`.
pub fn decode_signature(raw: Option<&str>) -> Option<Vec<u32>> {
    r::decode_signature(&w(raw?))
}

/// `toolNamesOf(body)`.
pub fn tool_names_of(body: &Value) -> Vec<String> {
    r::tool_names_of(Some(body)).iter().map(|n| rs(n)).collect()
}

/// `refusalAskTurns(inbound, body)`.
pub fn refusal_ask_turns(inbound: &Value, body: Option<&Value>) -> Vec<JsString> {
    r::refusal_ask_turns(Some(inbound), Some(body.unwrap_or(inbound)))
}

/// `String(x).slice(0, n)` for a stored text column.
pub fn clip(s: &str, n: usize) -> String {
    rs(slice_head(&w(s), n))
}
