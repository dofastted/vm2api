//! Local stand-in for the JS-semantics helpers this crate needs until `vm2-jscompat` (review package)
//! is merged; then these call sites move over and this module goes away. Dependency direction stays
//! `jscompat ← core`. Everything here is checked against Node in `tests/golden/jscompat.json`.

pub mod json;
pub mod number;
pub mod string;
pub mod time;
pub mod value;

pub use json::{
    parse as json_parse, stringify as json_stringify, stringify_pretty as json_stringify_pretty,
};
pub use number::{math_round, number_to_string, string_to_number};
pub use string::{is_js_space, js_trim, utf16_len, utf16_prefix};
