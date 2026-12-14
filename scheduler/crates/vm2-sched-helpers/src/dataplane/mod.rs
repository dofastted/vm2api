//! Pure helpers vm2-panel, vm2-catalog and vm2-monitors use from the Claude model-policy,
//! public catalog and quota-window logic, lifted out so no control-plane crate depends on
//! `vm2-dataplane`.

pub mod catalog;
pub mod model_policy;
pub mod quota;
pub mod v8json;
pub mod window;

pub use quota::{parse_reset_ms, round8, to_percent_used};
pub use v8json::json_parse_error_message;
