//! JEV client support (stage S9) that the review orchestrator builds on: the verdict cache with
//! in-flight merging and the per-key health registry. The HTTP client itself (target walk,
//! retries, 529, usage records) is the next package (plan.md R4); its key bookkeeping must go
//! through [`health::JudgeHealth`] (`is_retired`, `begin`, `record_*`, `configure`).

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

/// Node's cache key (jev-intercept.mjs:1176 `dedupKey`, :1457-1458):
/// `[namespace\0]answers-complete-v1\0url\0model\0threshold\0block_if_below\0asked\0document\0sourceBinding`.
/// `threshold` and `block_if_below` are the JS `String()` of the config values, `asked` is
/// `id:instructions` lines of the questions in order, `source_binding` the SHA-256 hex Node builds
/// from the prepared source, scope and questions. The result goes to [`cache::KeyDigest::of`].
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
