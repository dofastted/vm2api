//! vm2d S9c: the three background monitors that had no Rust owner, behind the vm2-slotjobs ports.
//!
//! | port (vm2-slotjobs) | here | Node |
//! |---|---|---|
//! | `WarmupPort` | [`warmup::WarmupMonitor`] | pool/warmup-monitor.mjs `createWarmupMonitor` + pool/account-warmup.mjs |
//! | `TestSchedulePort` | [`test_schedule::VmTestScheduleRunner`] | admin/vm-test-schedule.mjs `VmTestScheduleRunner` |
//! | `HealthProbePort` | [`health_probe::HealthProbeMonitor`] | admin/health-probe.mjs `createHealthProbeMonitor` |
//!
//! Each monitor reaches the outside through one small trait (`*World`) that vm2d implements over
//! the slot files and queue, PostgreSQL and the in-process data plane; the golden tests implement
//! it with the same scripted fakes the Node generators use.
//!
//! Hard rules: nothing here changes a slot's exit, rebinds it, recreates or starts / stops a
//! container, or touches a slot queued for deletion; requests to slots are sent only where Node
//! sends them (warm-up sends none; the test schedule and the health probe go through the data
//! plane's own `/v1/messages` entry with the master key, pinned to the slot).

pub mod cron;
pub mod dubias_fingerprint;
pub mod dubias_scorer;
pub mod health_probe;
pub mod js;
pub mod openai_degraded;
pub mod pelican_bicycle;
pub mod test_chat;
pub mod test_schedule;
pub mod warmup;
