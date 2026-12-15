//! vm2 Claude client admission (plan R6).
//!
//! Port of the Node fork's client gate for Anthropic Messages (`/v1/messages`) and
//! `/v1/messages/count_tokens`:
//! * official-client recognition — `src/lib/identity/claude-code-only.mjs` plus the pieces of
//!   `crs-persona.mjs`, `identity-rewrite.mjs` (`parseUserId`), `official-cc-verifier.mjs`
//!   (`parseStrictOfficialUserId`) and `official-claude-ua.mjs` it calls ([`classify`], [`system`], [`user_id`]);
//! * the Sub2-signed relay assertion — `client-admission-relay.mjs` ([`relay`]);
//! * the routing/pool client policy — `claudeClientPolicy`, `routingWithPoolClientPolicy`,
//!   `admin/key-scope.mjs` `poolClientPolicyFromRequest` ([`policy`]);
//! * `blocked-clients.mjs` ([`blocked`]);
//! * the call sites `protocol/handle-protocol.mjs:1826-1900` and `protocol/user-count-tokens.mjs:494-505`
//!   ([`gate`]).
//!
//! Every decision and error body is golden-tested against the Node functions (`tests/golden/`).
//! Deliberate differences are listed in `DIFFERENCES.md`.

pub mod blocked;
pub mod classify;
pub mod errors;
pub mod gate;
pub mod headers;
pub mod js;
pub mod patterns;
pub mod policy;
pub mod relay;
pub mod review_force;
pub mod system;
pub mod user_id;

pub use classify::{ClientClass, classify_allowed_claude_client};
pub use gate::{AdmissionResult, MessagesAdmission, Rejection, admit_claude_client};
pub use headers::NodeHeaders;
pub use policy::{AdmissionRouting, ClaudeClientPolicy, PoolPolicySource};
pub use relay::{RelayReject, RelayVerdict, RelayVerifier};
pub use review_force::{REVIEW_FORCE_HEADER, review_forced_for, review_forced_from_map};
