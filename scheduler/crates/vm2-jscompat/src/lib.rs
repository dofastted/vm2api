//! JavaScript (V8, Node 24) semantics shared by the vm2 Rust crates. Everything here was checked
//! against Node with golden files in the vm2d source tree (not migrated into vm2api).
//!
//! # Public API
//!
//! [`string`] — JS strings as UTF-16 code units (`JsString = Vec<u16>`; lone surrogates allowed):
//! `w` (encode literal), `lossy` (to Rust `String`, lone surrogate → U+FFFD as Node's UTF-8),
//! `eq_str`, `is_js_space` (the `\s` / `trim` set), `is_line_terminator`, `trim`, `trim_start`,
//! `trim_end`, `is_blank`, `slice` (relative indices), `slice_head`, `slice_tail`, `index_of`,
//! `last_index_of`, `contains`, `starts_with`, `ends_with`, `join`, `concat`, `split_str`,
//! `to_lower` / `to_upper` (full Unicode, final sigma), `nfkc` (`normalize('NFKC')`),
//! `code_points` (`[...s]`), `utf8`, `sha256_hex` (`createHash('sha256').update(s)`),
//! `collapse_space` (`replace(/\s+/g, ' ')`), `dedupe` (`[...new Set(list)]`).
//!
//! [`regexp`] — ECMAScript RegExp with V8 behaviour (Annex B syntax without `u`, code-unit
//! matching, JS `\s`/`\b`/`\w`, spec case folding, variable-length lookbehind, named groups,
//! `(?i:)` modifiers): `Regex::new(pattern, flags)`, `Regex::from_units`, `exec_at` (exec at
//! `lastIndex`), `find`, `is_match`/`test`, `search`, `iter` (lazy `matchAll`), `find_all`,
//! `replace` (with `$`
//! patterns), `replace_with` (callback), `split`, `split_plain`; `Match::{start, end, group, get,
//! text}`; `Re` (lazily compiled `static`); `CodePointSet::unicode_property` (`\p{…}` sets);
//! step budget `with_step_limit`, `RULE_STEP_LIMIT`, `StepLimit`, `StepLimitExceeded`,
//! `try_exec_at`, `try_find_all`, `with_step_stats`.
//!
//! [`json`] — `Value` / `Object` with JS property order: `parse`, `parse_units` (`JSON.parse`),
//! `stringify`, `stringify_pretty` (`JSON.stringify(v, null, 2)`), `stringify_len`, `quote`,
//! `json_string_len`, `unit_cost`, `to_js_string` (`String(v)`), `to_number` (`Number(v)`).
//!
//! [`number`] — `number_to_string` (`Number.prototype.toString()`), `string_to_number`
//! (`Number(str)`), `to_uint32` (`x >>> 0`), `uint_to_radix` (`n.toString(36)`).
//!
//! [`encoding`] — `base64_decode_lenient` (`Buffer.from(s, 'base64')`), `base64_encode`,
//! `utf8_decode_strict` (fatal `TextDecoder` / UTF-8 round-trip check).
//!
//! [`time`] — `iso_millis` (`Date.prototype.toISOString()`), `now_millis`, `now_iso`.

pub mod encoding;
pub mod json;
pub mod number;
pub mod regexp;
pub mod string;
pub mod time;
