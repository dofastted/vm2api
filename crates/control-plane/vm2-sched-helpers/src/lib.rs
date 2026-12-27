//! vm2-sched-helpers: the pure helpers vm2-schedcfg (and later vm2-panel) need from vm2-panel,
//! vm2-slot, vm2-slotjobs, vm2-oauth and vm2-dataplane, lifted out so those crates are not
//! dependencies of the scheduler topology builder.
//!
//! 0 DB: functions take values and return values. The slot manifest lookup goes through an
//! injected reader ([`slot::kernel_config::ManifestFs`]); the slot environment is an explicit
//! [`slot::env::SlotEnv`] value. The I/O tools are [`dataplane::uds`], the kernel UDS HTTP client
//! (the caller owns the socket path), and [`panel::tz::zone`], which reads (and caches) the system
//! TZif file of a canonical zone id from `/usr/share/zoneinfo`.
//!
//! | module | lifted from |
//! |---|---|
//! | [`panel::slots::summary`] | vm2-panel `handlers::slots::summary` (`summarize_vm`, active hours, temp park) |
//! | [`panel::slots::quota`] | vm2-panel `handlers::slots::quota` (tier, schedule level, quota override, weekly split) |
//! | [`panel::routing::config`] | vm2-panel `routing::config::normalize_tiers` |
//! | [`panel::tz`] | vm2-panel `tz` (`zone`, `zoned_parts`) |
//! | [`slot`] | vm2-slot `kind`, `engine`, `capacity`, `kernel_config` (manifest lookup), `socks`, `exit`, `naming`, `env`, `json_bridge` |
//! | [`slotjobs::health`] | vm2-slotjobs `health` |
//! | [`oauth`] | vm2-oauth `monitor::has_credential_presence` |
//! | [`dataplane`] | vm2-dataplane `parse_reset_ms`, `to_percent_used`, `json_parse_error_message`, `round8`, model policy, catalog, quota window, `kernel::uds`, `quota::oauth` (ingest subset), `persona_preview_vars`, `gateway_policy_ready`; vm2-gemini `gemini_quota_exhausted_from_explain` |

pub mod claude;
pub mod dataplane;
pub mod oauth;
pub mod panel;
pub mod slot;
pub mod slotjobs;
