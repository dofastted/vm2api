//! The 61 background jobs of the Node control plane (inventory `runtime.json` `background_jobs`, scope
//! `keep`), one entry each, in inventory order. Entries owned by S9 are implemented in this crate and
//! registered by [`crate::register`]; the others name the package that owns them.
//!
//! `tests/catalog.rs` checks names, order and leader flags against `tests/golden/background_jobs.json`
//! (a copy of the inventory), and that every S9 entry is registered with the same name, leader flag and
//! interval.

use std::time::Duration;

/// How Node schedules the job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Schedule {
    /// `setInterval(fn, ms)` (or a fixed-delay loop) with the default interval.
    Every(Duration),
    /// Runs once at activation / boot.
    OneShot,
    /// Event driven, debounced or a resident listener.
    Event,
    /// One timer per slot / per account / per lock.
    PerItem,
}

#[derive(Clone, Copy, Debug)]
pub struct CatalogEntry {
    /// Inventory name (`runtime.json`), verbatim.
    pub node_name: &'static str,
    /// JobRunner name of the Rust task (S9 entries), `""` for jobs owned elsewhere.
    pub job: &'static str,
    pub leader_only: bool,
    pub schedule: Schedule,
    /// Node guards the job with a running flag / in-flight promise.
    pub single_flight: bool,
    /// `S9` or the owning package.
    pub owner: &'static str,
    /// Where it lives in Rust / why it is not here.
    pub note: &'static str,
}

const fn s(n: u64) -> Schedule {
    Schedule::Every(Duration::from_secs(n))
}
const fn ms(n: u64) -> Schedule {
    Schedule::Every(Duration::from_millis(n))
}

macro_rules! e {
    ($node:expr, $job:expr, $leader:expr, $sched:expr, $sf:expr, $owner:expr, $note:expr) => {
        CatalogEntry {
            node_name: $node,
            job: $job,
            leader_only: $leader,
            schedule: $sched,
            single_flight: $sf,
            owner: $owner,
            note: $note,
        }
    };
}

pub const S9: &str = "S9";

/// All 61 kept jobs, inventory order.
pub const CATALOG: [CatalogEntry; 61] = [
    e!(
        "scheduler-telemetry-push",
        "",
        false,
        ms(2000),
        true,
        "D3",
        "embedded scheduler (dataplane D3)"
    ),
    e!(
        "scheduler-config-sync",
        "",
        false,
        Schedule::Event,
        true,
        "D3",
        "embedded scheduler (dataplane D3)"
    ),
    e!(
        "scheduler-lease-heartbeat",
        "",
        false,
        s(30),
        true,
        "D3",
        "embedded scheduler (dataplane D3)"
    ),
    e!(
        "scheduler-persistence-drain",
        "",
        true,
        ms(1000),
        true,
        "D3",
        "scheduler persistence (D3 + vm2-store F5)"
    ),
    e!(
        "scheduler-telemetry-throttle",
        "",
        false,
        ms(200),
        true,
        "D3",
        "embedded scheduler (dataplane D3)"
    ),
    e!(
        "scheduler-crash-respawn",
        "",
        false,
        Schedule::Event,
        true,
        "D3",
        "no kin-scheduler child once embedded (D3)"
    ),
    e!(
        "standby-promote-retry",
        "",
        true,
        Schedule::Event,
        true,
        "F6",
        "vm2d role/promotion (vm2d/src/app.rs)"
    ),
    e!(
        "pool-maintenance（槽内核健康）",
        "pool-maintenance",
        true,
        ms(5000),
        true,
        S9,
        "pool_maintenance.rs"
    ),
    e!(
        "pg-log-writer",
        "",
        false,
        ms(200),
        false,
        "F5",
        "vm2-store LogWriter"
    ),
    e!(
        "write-behind-drain",
        "",
        false,
        Schedule::Event,
        true,
        "F5",
        "vm2-store batch writers"
    ),
    e!(
        "account-quota-flusher",
        "",
        true,
        ms(1000),
        false,
        "F5",
        "vm2-store QuotaFlusher"
    ),
    e!(
        "api-key-usage-flusher",
        "",
        true,
        ms(1500),
        true,
        "F5",
        "vm2-store BillingFlusher"
    ),
    e!(
        "credential-lifecycle-flush",
        "",
        false,
        ms(2500),
        false,
        "F5",
        "vm2-store LifecycleFlusher"
    ),
    e!(
        "evidence-store-flush",
        "",
        false,
        s(60),
        false,
        "D4",
        "dataplane evidence store"
    ),
    e!(
        "rate-limit-window-flush",
        "",
        false,
        Schedule::Event,
        true,
        "D1",
        "dataplane rate limits"
    ),
    e!(
        "live-log-cache-dispatch",
        "",
        false,
        Schedule::Event,
        true,
        "P4",
        "panel live log cache"
    ),
    e!(
        "panel-session-renew-save",
        "",
        false,
        Schedule::Event,
        true,
        "P1",
        "panel sessions"
    ),
    e!(
        "vm-db-sync-watch",
        "",
        false,
        Schedule::Event,
        true,
        "S1",
        "vm2-slot pg_mirror (retry_pending) + vm2d inotify"
    ),
    e!(
        "issued-tool-replay-persist",
        "",
        false,
        Schedule::Event,
        true,
        "D4",
        "dataplane tool replay"
    ),
    e!(
        "crag-member-digest-persist",
        "",
        false,
        Schedule::Event,
        true,
        "S6b",
        "wrap-cli runtime debounce (vm2-slot)"
    ),
    e!(
        "dashboard-aggregator",
        "",
        true,
        s(60),
        true,
        "P4",
        "usage dashboard aggregation"
    ),
    e!(
        "request-log-cleanup",
        "",
        true,
        s(600),
        true,
        "P4",
        "request log retention"
    ),
    e!("backup-scheduler", "", true, s(600), true, "P5", "backups"),
    e!(
        "kernel-watchdog",
        "kernel-watchdog",
        true,
        s(20),
        true,
        S9,
        "watchdog.rs (+ bridge.rs heal pass)"
    ),
    e!(
        "slot-capacity-reconciler",
        "slot-capacity-reconciler",
        true,
        s(30),
        true,
        S9,
        "capacity.rs"
    ),
    e!(
        "cli-node-guard",
        "cli-node-guard",
        true,
        s(15),
        true,
        S9,
        "cli_node_guard.rs"
    ),
    e!(
        "crag-zombie-guard",
        "crag-zombie-guard",
        true,
        s(600),
        true,
        S9,
        "crag_zombie.rs (default off)"
    ),
    e!(
        "dead-slot-reaper",
        "dead-slot-reaper",
        true,
        s(30),
        true,
        S9,
        "reaper.rs (VM half; Gemini env half = G4)"
    ),
    e!(
        "slot-revive-on-boot",
        "slot-revive-on-boot",
        true,
        Schedule::OneShot,
        true,
        S9,
        "revive.rs"
    ),
    e!(
        "kernel-install-resume",
        "kernel-install-resume",
        true,
        s(15),
        true,
        S9,
        "kernel_install.rs → vm2-slot lifecycle::kernel_op"
    ),
    e!(
        "host-memory-pressure",
        "host-memory-pressure",
        true,
        s(15),
        true,
        S9,
        "host_memory.rs (node samples via S10 hook)"
    ),
    e!(
        "warmup-monitor",
        "warmup-monitor",
        true,
        s(600),
        true,
        S9,
        "warmup.rs (default off)"
    ),
    e!(
        "vm-test-schedule",
        "vm-test-schedule",
        true,
        s(60),
        false,
        S9,
        "test_schedule.rs (per-slot cron + 60s window scan)"
    ),
    e!(
        "health-probe",
        "health-probe",
        true,
        s(600),
        false,
        S9,
        "health_probe.rs (anthropic 600s, google 3600s; openai dropped)"
    ),
    e!(
        "credential-refresh-monitor",
        "credential-refresh-monitor",
        true,
        s(300),
        true,
        S9,
        "logic S7 (vm2-oauth RefreshMonitor); JobRunner wiring here"
    ),
    e!(
        "usage-probe-monitor",
        "",
        true,
        s(60),
        true,
        "S7",
        "vm2-oauth (usage-probe-monitor still on S7's todo list)"
    ),
    e!(
        "catalog-monitor",
        "catalog-monitor",
        true,
        s(21_600),
        false,
        S9,
        "catalog_monitor.rs (start 5s; models.dev 24h; upstream 6h)"
    ),
    e!(
        "notify-monitor",
        "",
        true,
        s(60),
        true,
        "P5",
        "notifications"
    ),
    e!(
        "proxy-pool-probe",
        "proxy-pool-probe",
        true,
        s(600),
        true,
        S9,
        "proxy_probe.rs (verdicts: vm2-slot proxy_pool, S5)"
    ),
    e!(
        "cluster-health",
        "",
        true,
        s(30),
        false,
        "S10",
        "vm2-cluster"
    ),
    e!(
        "node-egress-socks（监听器）",
        "",
        false,
        Schedule::Event,
        false,
        "S10",
        "vm2-cluster"
    ),
    e!(
        "cluster-socket-relays（监听器）",
        "",
        true,
        Schedule::Event,
        false,
        "S10",
        "vm2-cluster"
    ),
    e!(
        "foreign-load-writer",
        "",
        false,
        ms(1000),
        true,
        "F6",
        "vm2d/src/foreign_load.rs"
    ),
    e!(
        "foreign-load-reader",
        "",
        true,
        ms(1000),
        true,
        "F6",
        "vm2d/src/foreign_load.rs"
    ),
    e!(
        "crag-entitlement-refresh",
        "",
        true,
        s(15),
        true,
        "S8",
        "vm2-crag shop/jobs.rs crag_subscription_expiry_refresh"
    ),
    e!(
        "gemini-crag-subscription-maintain",
        "",
        true,
        s(15),
        true,
        "G4",
        "gemini"
    ),
    e!(
        "crag-shop-activation-poll",
        "",
        true,
        ms(2000),
        true,
        "S8",
        "vm2-crag shop/jobs.rs"
    ),
    e!(
        "crag-shop-order-expiry",
        "",
        true,
        s(60),
        true,
        "S8",
        "vm2-crag shop/jobs.rs"
    ),
    e!(
        "crag-shop-catalog-warm",
        "",
        true,
        s(300),
        false,
        "S8",
        "vm2-crag shop/jobs.rs"
    ),
    e!(
        "gemini-warm-environments",
        "",
        true,
        s(30),
        true,
        "G4",
        "gemini"
    ),
    e!(
        "gemini-account-check",
        "",
        true,
        s(60),
        true,
        "G4",
        "gemini"
    ),
    e!("gemini-usage-probe", "", true, s(60), false, "G4", "gemini"),
    e!(
        "lifecycle-usage-history-backfill",
        "",
        true,
        Schedule::OneShot,
        true,
        "F5",
        "vm2-store one-shot"
    ),
    e!(
        "node-plan-sync",
        "",
        false,
        Schedule::OneShot,
        false,
        "S10",
        "node slot plans (vm2-cluster)"
    ),
    e!(
        "restart-policy-sync",
        "restart-policy-sync",
        true,
        Schedule::OneShot,
        true,
        S9,
        "restart_policy.rs"
    ),
    e!(
        "startup-wrap-sync",
        "",
        true,
        Schedule::OneShot,
        true,
        "S6b",
        "vm2-slot wrap-cli sync (vm2d activation hook)"
    ),
    e!(
        "exclusive-pass（SIGHUP）",
        "",
        true,
        Schedule::Event,
        true,
        "F6",
        "vm2d signals"
    ),
    e!(
        "kernel-reload-when-idle",
        "kernel-reload-when-idle",
        false,
        s(15),
        false,
        S9,
        "idle_reload.rs (one 1 s sweep for all slots, 15 s poll)"
    ),
    e!(
        "cache-runtime-listeners",
        "",
        false,
        Schedule::Event,
        false,
        "F3",
        "vm2-store NOTIFY listeners"
    ),
    e!(
        "daily-session-gate-hydrate-retry",
        "",
        false,
        Schedule::Event,
        true,
        "D3",
        "dataplane daily session gate"
    ),
    e!(
        "oauth-refresh-lock-renew",
        "",
        false,
        Schedule::PerItem,
        false,
        "S7",
        "vm2-oauth lock renewal"
    ),
];

/// The S9 entries.
pub fn s9_entries() -> impl Iterator<Item = &'static CatalogEntry> {
    CATALOG.iter().filter(|e| e.owner == S9)
}

/// Markdown checklist (the README table is this output).
pub fn checklist_markdown() -> String {
    let mut out = String::from(
        "| # | Node 任务 | leader | 间隔 | 单飞 | 归属 | Rust |\n|---|---|---|---|---|---|---|\n",
    );
    for (i, e) in CATALOG.iter().enumerate() {
        let sched = match e.schedule {
            Schedule::Every(d) if d.as_millis() % 1000 == 0 => format!("{}s", d.as_secs()),
            Schedule::Every(d) => format!("{}ms", d.as_millis()),
            Schedule::OneShot => "一次性".into(),
            Schedule::Event => "事件".into(),
            Schedule::PerItem => "每项".into(),
        };
        let owner = if e.owner == S9 {
            "**S9**".to_string()
        } else {
            format!("owned by {}", e.owner)
        };
        out.push_str(&format!(
            "| {i} | {} | {} | {sched} | {} | {owner} | {} |\n",
            e.node_name,
            if e.leader_only { "L" } else { "-" },
            if e.single_flight { "是" } else { "否" },
            e.note
        ));
    }
    out
}
