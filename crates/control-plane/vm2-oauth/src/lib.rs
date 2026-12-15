//! vm2d OAuth (plan.md S7): kin-worker / kin-oauth-auth executors, the panel-owned `credentials.json`,
//! the single-writer credential refresh, the OAuth import flows, usage / reset-credit probes and the
//! credential lifecycle write interface.
//!
//! Hard rule (architecture.md §4.3, D4): this crate never sends a refresh request itself. Every refresh is a
//! `kin-worker oauth refresh --attempt-guard` process started by [`refresh::RefreshCoordinator`] under the
//! per-slot serializer and the cross-process host lock; the Go worker then takes `credentials.json.lock` and
//! keeps the `.refresh-attempt` journal. The crate has no HTTP client dependency, and
//! `tests/no_self_refresh.rs` fails the build if token-endpoint code appears in `src/`.

pub mod auth_url;
pub mod client_sync;
pub mod contract;
pub mod credfile;
pub mod import;
pub mod journal;
pub mod js;
pub mod leader;
pub mod lifecycle;
pub mod mode;
pub mod monitor;
pub mod native_login;
pub mod oauth_auth;
pub mod probe_host;
pub mod probe_one;
pub mod process;
pub mod refresh;
pub mod reset_credits;
pub mod reset_redeem;
pub mod revocation;
pub mod serial;
pub mod setup_token;
pub mod store;
pub mod usage;
pub mod usage_cache;
pub mod usage_monitor;
pub mod usage_probe;
pub mod worker;

pub use mode::CodedError;
