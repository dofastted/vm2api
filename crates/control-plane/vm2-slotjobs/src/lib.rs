//! vm2d slot background loops (plan S9).
//!
//! Node ran these on its one main thread (`setInterval` + running flags); its saturation is why vm2d
//! exists, so every loop here is a [`vm2_jobs::JobRunner`] task that works on in-memory snapshots of the
//! slot records, talks to the slot world only through the traits in [`world`], and never blocks a
//! runtime thread. The full list of the 59 Node jobs and who owns each is [`catalog::CATALOG`].
//!
//! Hard rules (tested in `tests/skip_rules.rs`):
//! * revive, the watchdog and the reaper skip slots that are migrating, `needs_attention`, held by the
//!   watchdog, or queued for deletion in the PG mirror (`pending_deletes`);
//! * revive never changes a slot's exit: boots go through the lifecycle's exit port (keep / refuse);
//!   a probe-dead proxy keeps its binding (D13);
//! * nothing here recreates a container because an image changed (D10–D12).

pub mod bridge;
pub mod capacity;
pub mod catalog;
pub mod common;
pub mod guards;
pub mod health;
pub mod host_memory;
pub mod idle_reload;
pub mod misc;
pub mod reaper;
pub mod register;
pub mod revive;
pub mod watchdog;
pub mod world;
