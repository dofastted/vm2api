pub mod alert;
pub mod builtins;
pub mod cache;
pub mod client;
pub mod config;
pub mod errors;
pub mod fallback;
pub mod health;
pub mod http;
pub mod safe_jev_feedback;
pub mod scope;
pub mod strike;
pub mod usage;
pub mod verdict;

use vm2_jscompat::string::{JsString, w};

#[allow(clippy::too_many_arguments)]
pub fn verdict_cache_key(
    namespace: &[u16],
    url: &[u16],
    model: &[u16],
    threshold: &[u16],
    block_if_below: &[u16],
    asked: &[(JsString, JsString)],
    document: &[u16],
    source_binding: &[u16],
) -> JsString {
    let mut key: JsString = Vec::new();
    if !namespace.is_empty() {
        key.extend_from_slice(namespace);
        key.push(0);
    }
    key.extend(w("answers-complete-v1"));
    for part in [url, model, threshold, block_if_below] {
        key.push(0);
        key.extend_from_slice(part);
    }
    key.push(0);
    for (i, (id, instructions)) in asked.iter().enumerate() {
        if i > 0 {
            key.push(0x0A);
        }
        key.extend_from_slice(id);
        key.push(b':' as u16);
        key.extend_from_slice(instructions);
    }
    key.push(0);
    key.extend_from_slice(document);
    key.push(0);
    key.extend_from_slice(source_binding);
    key
}
