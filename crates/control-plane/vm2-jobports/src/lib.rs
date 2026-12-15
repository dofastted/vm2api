//! vm2d's production implementations of the vm2-slotjobs ports (plan S9b).
//!
//! vm2-slotjobs (S9) moved Node's slot background loops onto `vm2_jobs::JobRunner` as pure logic over
//! small traits. I2 (vm2-hostports) implemented the slot-side execution ports; this crate implements
//! the loops' own ports on top of it, so vm2d only wires them:
//!
//! | port (vm2-slotjobs) | here | Node |
//! |---|---|---|
//! | `RestartPolicyPort` | [`restart_policy::EngineRestartPolicy`] | vm-runtime.mjs:396 `inspectContainerOutcome`, :417 `updateSlotRestartPolicy` |
//! | `CgroupPort` | [`cgroup::CgroupPortImpl`] | docker-slot-memory.mjs (`readSlotCgroupStats`, `raiseDockerSlotMemory`, `raiseDockerSlotPids`), slot-capacity-reconciler.mjs:65 `readLocalHostMemory` |
//! | `SlotShell` | [`shell::HostSlotShell`] | cli-node-guard.mjs:96-125, crag-zombie-guard.mjs:138 |
//! | `GuardRecover` | [`recover::LifecycleGuardRecover`] | server.mjs:2017-2066 |
//! | `StopPort` / `WatchdogReset` | [`reaper::RuntimeStop`] / [`reaper::WatchdogResetPort`] | dead-slot-reaper.mjs `stopSlot`, `watchdog.reset` |
//! | `KernelInstallResumePort` | [`install::InstallResume`] (+ [`install::KernelopsInstall`]) | server.mjs:3514-3540, kernel-install.mjs:1005 |
//! | `NodeHooks` | [`cluster::ClusterNodeHooks`] | cluster-manager.mjs, kernel-watchdog.mjs:139 |
//! | `CatalogPort` | [`catalog::CatalogSync`] | catalog-monitor.mjs, price-catalog.mjs:391 `syncModelsDev` |
//!
//! Hard rules kept here (and tested): no port changes a slot's exit or rebinds it; nothing recreates a
//! container (no create / remove call exists in this crate); "not found" is only an Engine 404 that names
//! the container; a slot queued for PG deletion is never cycled.

pub mod catalog;
pub mod cgroup;
pub mod cluster;
pub mod install;
pub mod reaper;
pub mod recover;
pub mod restart_policy;
pub mod shell;
