//! Gateway OAuth: in-process refresh and queries, kin-oauth-auth login, panel-owned `credentials.json`,
//! the single-writer credential refresh, the OAuth import flows, usage / reset-credit probes and the
//! credential lifecycle write interface.
//!
//! [`refresh::RefreshCoordinator`] owns the slot serializer and host lock. The executor holds
//! `credentials.json.lock` across the exchange and maintains the Go-compatible `.refresh-attempt` journal.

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
