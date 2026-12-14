//! Pure helpers vm2-panel used from vm2-dataplane, kept here for M3 (no dataplane dependency).

pub mod quota;
pub mod v8json;

pub use quota::{parse_reset_ms, round8, to_percent_used};
pub use v8json::json_parse_error_message;
