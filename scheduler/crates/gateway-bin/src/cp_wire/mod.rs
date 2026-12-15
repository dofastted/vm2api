//! Control-plane process wiring ported from vm2d `wire/*` onto the shared gateway runtime.
//!
//! - [`boot`]: local slot container boot and reload orchestration (`startVmRuntimeAdmitted`).
//! - [`console`]: panel WebSocket console backends (slot shell, remote desktop, cluster node shell,
//!   BOOT-T1b `import_oauth`, and `/internal/v1/credentials/sync`).
//! - [`diagnose`]: read-only `GET /api/panel/vms/:id/diagnose` checks.
//! - [`egress`]: per-slot exit network check and host egress executor (`resolveEgressBin`).
//! - [`host`]: `HostPlane` (vm2-hostports, CRAG subscription/license/KVM projection, kernel
//!   supervisor/installer, desktop, node boot environment, and `node_runtime`).
//! - [`inference`]: kernel inference runtime attachment (`attachInferenceRuntime`, preserving a
//!   clean slot for Codex supervisor integration).
//! - [`live_cred_cache`]: per-slot live credential single-flight cache.
//! - [`notify`]: the `NotifyBackend` (all five channels), the notify monitor ports and its
//!   `notify-monitor` leader job.
//! - [`refresh_record`]: whole-record OAuth refresh patching, pool IPv6 flag, dead-slot reap
//!   config, and `oauth_slot_ref` / `refresh_slot_ref_with`.
//! - [`slotexec`]: `EngineSlotRuntime` (`SlotRuntime`), `RecordsDesktop`, and slot drain / health
//!   reset helpers.
//! - [`slots`]: `SlotPlane` (VmStore, SlotTrash, PgVmMirror, ProxyService, ProxyExit, TrackerSink,
//!   HoldsWatchdog, ClusterManager, ClusterFacts, LocalEgressSync, SlotLifecycle).
//! - [`smtp`]: notify.mjs `sendEmailNotify`.
//! - [`telemetry`]: `WorkerHealthCache`, `PoolHealth`, and `LiveSources` for the 238 node gate.
//! - [`telegram`]: telegram-client.mjs `sendTelegramMessage`.

pub mod boot;
pub mod console;
pub mod diagnose;
pub mod egress;
pub mod host;
pub mod inference;
pub mod live_cred_cache;
pub mod notify;
pub mod refresh_record;
pub mod slotexec;
pub mod slots;
pub mod smtp;
pub mod telegram;
pub mod telemetry;
