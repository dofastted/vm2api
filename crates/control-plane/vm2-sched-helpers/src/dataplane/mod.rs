//! Pure helpers vm2-panel, vm2-catalog and vm2-monitors use from the Claude model-policy,
//! public catalog and quota-window logic, plus the small kernel / quota / Gemini tools the control
//! plane needs, lifted out so no control-plane crate (and never `gateway-bin`) depends on
//! `vm2-dataplane` or `vm2-gemini`.
//!
//! | module | lifted from |
//! |---|---|
//! | [`uds`] | vm2-dataplane `kernel::uds` (pooled HTTP/1.1 kernel UDS client) |
//! | [`quota_oauth`] | vm2-dataplane `quota::oauth` (probe classifiers, reset-window checks, official window, reset generations) |
//! | [`persona_preview`] | vm2-dataplane `kernel::persona_hide::persona_preview_vars` (+ embedded prompt texts) |
//! | [`envelope`] | vm2-dataplane `kernel::envelope::gateway_policy_ready` |
//! | [`gemini`] | vm2-gemini `dispatch::gemini_quota_exhausted_from_explain` |

pub mod catalog;
pub mod envelope;
pub mod gemini;
pub mod model_policy;
pub mod persona_preview;
pub mod quota;
pub mod quota_oauth;
pub mod uds;
pub mod v8json;
pub mod window;

pub use envelope::{gateway_policy_ready, supports_gateway_policy};
pub use gemini::gemini_quota_exhausted_from_explain;
pub use persona_preview::{official_prompt_shape, persona_preview_vars};
pub use quota::{parse_reset_ms, round8, to_percent_used};
pub use quota_oauth::{
    apply_official_window, check_reset_window_write, is_fable_credits_required_message,
    is_fable_transport_failure, is_organization_disabled_text,
    is_organization_disabled_usage_result, record_quota_reset, reset_generations,
};
pub use uds::{KernelClient, KernelResponse, TransportError, TransportKind, token_headers};
pub use v8json::json_parse_error_message;
