//! NOTIFY3: the Node pool notify monitor in Rust (known-gaps ③b-e, vm2d HOT-N1, panel P5-N1).
//!
//! Ports `src/lib/admin/notify.mjs` (pool classification, event detection, `formatNotifyMessage`,
//! `createNotifyMonitor`) and `src/lib/admin/notify/{snapshot,noise-engine,report-scheduler,templates}.mjs`.
//! Everything that touches the process (slot views, SQL, host stats, channel senders, clocks) is
//! behind the traits in [`monitor`]; vm2d wires the production ports (`wire::notify`).

pub mod health;
pub mod js;
pub mod monitor;
pub mod noise;
pub mod pool;
pub mod snapshot;
pub mod templates;
pub mod tg;

#[cfg(test)]
mod dedup_tests;
