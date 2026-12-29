//! Control-plane process wiring ported from vm2d `wire/*` onto the shared gateway runtime.
//!
//! - [`boot`]: local slot container boot and reload orchestration (`startVmRuntimeAdmitted`).
//! - [`catalog`]: PG-backed `PolicySettings`, `PanelModelCatalog` (Claude/Gemini/OpenAI), and live
//!   `GatewayCatalogSyncs` (`/model-policy/sync-worker`, `/model-policy/sync-gemini`).
//! - [`console`]: panel WebSocket console backends (slot shell, remote desktop, cluster node shell,
//!   BOOT-T1b `import_oauth`, and `/internal/v1/credentials/sync`).
//! - [`diagnose`]: read-only `GET /api/panel/vms/:id/diagnose` checks.
//! - [`egress`]: per-slot exit network check and host egress executor (`resolveEgressBin`).
//! - [`gemini`]: full `GeminiPlane` assembly (`PgOwners`, `DispatchSchedulerView`,
//!   `GeminiPackageTrust`, `GeminiShopSubscription`, `GeminiBilling`, `StateTerminalTickets`,
//!   `ServiceProxyView`, `GeminiSlotSync`, `GeminiEnvCatalog`, and all 4 Gemini background loops).
//! - [`gemini_loopback`]: in-process Gemini test-chat loopback over `kin-gateway`'s Axum router.
//! - [`host`]: `HostPlane` (vm2-hostports, CRAG subscription/license/KVM projection, kernel
//!   supervisor/installer, desktop, node boot environment, and `node_runtime`).
//! - [`hot`]: `ProcessRoutingHooks`, `ProcessTierWorld`, `GateRebuild`, and `RestoreHot`.
//! - [`inference`]: kernel inference runtime attachment (`attachInferenceRuntime`, preserving a
//!   clean slot for Codex supervisor integration).
//! - [`jobs`]: complete Leader-gated background job registration (`vm2-slotjobs::register_all`,
//!   CRAG shop, Gemini loops, usage probe, dashboard aggregator, backup scheduler, cluster jobs,
//!   lifecycle flush, trash maintenance, PG pending-delete retry; excluding scheduler drain/topology
//!   already owned by `wiring.rs`).
//! - [`live_cred_cache`]: per-slot live credential single-flight cache.
//! - [`monitors`]: `InProcessChat`, `WarmupWorldImpl`, `ScheduleWorldImpl`, `HealthWorldImpl`,
//!   `PanelMonitors`, and `LateMonitors` (replaces test-chat / count-tokens / health-probe stubs).
//! - [`notify`]: the `NotifyBackend` (all five channels), the notify monitor ports and its
//!   `notify-monitor` leader job.
//! - [`p10live`]: P10 live quota/scheduler/seat (Claude + Codex)/pool/dashboard/probe/oauth ports.
//! - [`p6`]: `HostPatchRuntime` (with `resolve_model` & `sync_auth_scheme`), cluster migrations,
//!   and `FullReload` backup restore hook.
//! - [`p6r`]: `P6Runtime` (`sched`/`fleet`/`ops`/`create`/`cred`), self-contained
//!   `AccountQuotaBook`, `SlotOwnership`, and PR #4294 Codex OAuth delegation.
//! - [`panel`]: full `PanelStateBuilder` assembly preserving outer `cp_routes/*` overrides.
//! - [`panel_facts`]: live node penalties, kernel faults, `EngineSchedulerControl` (real key auth
//!   & key-pool access), and scheduler event forwarder.
//! - [`panelwb`]: `PanelPrices` + `GatewayPriceEngine`, `OutboundProfile`, `EvidenceStore`,
//!   `ScopeSlots`, `PersonaPreviewVars`, lifecycle helpers, and boot hydration.
//! - [`pool_source`]: `/api/panel/pool/stream` SSE seat source (`ProcessPoolSeats` + `OwnedSlots`).
//! - [`quota_feed`]: #4016 passive Anthropic quota ingest, the coalesced panel `event: quota`
//!   feed, and the restart scheduler seed.
//! - [`probe`]: real `ProbeLoop` (`HelperCheck`, `ClusterProbeNodes`, `on_cascade`) over `SlotPlane`.
//! - [`refresh_record`]: whole-record OAuth refresh patching, pool IPv6 flag, dead-slot reap
//!   config, and `oauth_slot_ref` / `refresh_slot_ref`.
//! - [`release`]: `GitHubReleaseSource` (5-min TTL cache + deferred host upgrade) and
//!   `GatewayCacheMetricsProvider` (dual-Redis L2 metrics for `dbmetrics`).
//! - [`retention`]: `usage_logs` retention cleanup, `account_lifetime_usage_archive` archiving,
//!   and `request-log-retention` Leader job.
//! - [`slotexec`]: `EngineSlotRuntime` (`SlotRuntime`), `RecordsDesktop`, and slot drain / health
//!   reset helpers.
//! - [`slots`]: `SlotPlane` (VmStore, SlotTrash, PgVmMirror, ProxyService, ProxyExit, TrackerSink,
//!   HoldsWatchdog, ClusterManager, ClusterFacts, LocalEgressSync, SlotLifecycle).
//! - [`smtp`]: notify.mjs `sendEmailNotify`.
//! - [`telegram`]: telegram-client.mjs `sendTelegramMessage`.
//! - [`telemetry`]: `WorkerHealthCache`, `PoolHealth`, and `LiveSources` for the 238 node gate.
//! - [`usage`]: OAUTH2 official usage probe, monitor, and reset-credit query/redeem ports.

pub mod boot;
pub mod catalog;
pub mod client_releases;
pub mod console;
pub mod diagnose;
pub mod egress;
pub mod gemini;
pub mod gemini_loopback;
pub mod host;
pub mod hot;
pub mod inference;
pub mod jobs;
pub mod live_cred_cache;
pub mod maintain;
pub mod monitors;
pub mod notify;
pub mod owner_change;
pub mod p10live;
pub mod p6;
pub mod p6r;
pub mod panel;
pub mod panel_facts;
pub mod panelwb;
pub mod plugins;
pub mod pool_source;
pub mod probe;
pub mod quota_feed;
pub mod refresh_record;
pub mod release;
pub mod remediation;
pub mod retention;
pub mod slot_lifecycle;
pub mod slotexec;
pub mod slots;
pub mod smtp;
pub mod telegram;
pub mod telemetry;
pub mod usage;
pub mod usage_log_bridge;
