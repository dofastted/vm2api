//! stdout JSON event lines — the deploy protocol (`deploy/bluegreen/bg-deploy.sh`, kin-gateway
//! the former Node supervisor). Names, fields and field order are Node's (`src/server.mjs` line refs on each
//! builder); one line per event, written whole and flushed. Logs go to stderr, never stdout.

use serde_json::{Map, Value, json};
use std::io::Write as _;
use vm2_core::jscompat_local::json::stringify;

/// One `console.log(JSON.stringify(event))` line on stdout.
pub fn emit(event: &Value) {
    let line = format!("{}\n", stringify(event));
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.flush();
}

/// `console.error(JSON.stringify(event))` (only `standby-activate-failed` goes there).
pub fn emit_stderr(event: &Value) {
    let line = format!("{}\n", stringify(event));
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.flush();
}

/// Where event lines go. Production writes stdout/stderr.
pub trait EventSink: Send + Sync {
    fn stdout(&self, event: &Value);
    fn stderr(&self, event: &Value);
}

/// The process streams.
pub struct StdEvents;

impl EventSink for StdEvents {
    fn stdout(&self, event: &Value) {
        emit(event);
    }
    fn stderr(&self, event: &Value) {
        emit_stderr(event);
    }
}

/// `FEATURES` (`server.mjs:283`).
pub const FEATURES: [&str; 10] = [
    "passthrough",
    "stream",
    "verified-stream",
    "protocol-convert",
    "go-slot-worker",
    "account-pool-failover",
    "tools",
    "client-workspace",
    "account_usage",
    "api-direct-kernel",
];

/// `GATEWAY_CAPABILITIES` (`vm/execution-context.mjs:14`).
pub fn capabilities() -> Value {
    json!({
        "runtime": "docker-container",
        "kernel": "mixed-os-docker",
        "worker": "go-slot-worker",
        "client_tools": true,
        "images": true,
        "multi_turn_native": true,
        "sticky": "vm-account",
        "claude_session": false,
        "workspace_default": "client",
        "tool_execution": "client",
        "forward_default": "relay",
        "stream_delivery_default": "realtime",
        "stream_delivery_optional": "verified",
    })
}

/// Fields of `vm2api-started` (`server.mjs:3784`).
pub struct Started<'a> {
    pub port: u16,
    pub base_url: Option<&'a str>,
    pub db_engine: &'a str,
    pub cache_mode: &'a str,
    pub active_vm: Option<&'a str>,
    pub features: &'a [&'a str],
    pub capabilities: &'a Value,
    pub rewrite: bool,
    pub standby: bool,
}

pub fn vm2api_started(s: &Started<'_>) -> Value {
    json!({
        "event": "vm2api-started",
        "port": s.port,
        "base_url": s.base_url,
        "db_engine": s.db_engine,
        "cache_mode": s.cache_mode,
        "active_vm": s.active_vm,
        "features": s.features,
        "capabilities": s.capabilities,
        "rewrite": s.rewrite,
        "standby": s.standby,
    })
}

/// `server.mjs:1950`.
pub fn standby_warm(ms: u64, links: Value, gemini_inventory: bool) -> Value {
    json!({
        "event": "standby-warm",
        "ms": ms,
        "links": links,
        "gemini_inventory": gemini_inventory,
    })
}

/// `server.mjs:377`.
pub fn standby_activate(reason: &str, tasks: &[String]) -> Value {
    json!({ "event": "standby-activate", "reason": reason, "tasks": tasks })
}

/// `server.mjs:438`.
pub fn standby_activated() -> Value {
    json!({ "event": "standby-activated" })
}

/// `server.mjs:353` (stderr). `reason` is `lock_busy` or flock's stderr text.
pub fn standby_activate_failed(reason: &str) -> Value {
    json!({ "event": "standby-activate-failed", "reason": reason })
}

/// `server.mjs:2556`.
pub fn handover_jobs_stopped() -> Value {
    json!({ "event": "handover-jobs-stopped" })
}

/// `server.mjs:2579`.
pub fn handover_released(ok: bool, inflight: usize) -> Value {
    json!({ "event": "handover-released", "ok": ok, "inflight": inflight })
}

/// `server.mjs:370`.
pub fn handover_peer_gone() -> Value {
    json!({ "event": "handover-peer-gone" })
}

/// `server.mjs:3317`.
pub fn handover_wrap_sync(ok: bool, error: Option<&str>, failed: Vec<Value>) -> Value {
    json!({ "event": "handover-wrap-sync", "ok": ok, "error": error, "failed": failed })
}

/// Empty `codexRecycled` payload (`{ "recycled": [], "deferred": [], "failed": [] }`).
pub fn empty_codex_recycled() -> Value {
    json!({ "recycled": [], "deferred": [], "failed": [] })
}

/// `server.mjs:3328`.
pub fn handover_exclusive(
    synced: bool,
    wrap_changed: bool,
    codex_recycled: Value,
    deferred: &[String],
    done: &[String],
) -> Value {
    json!({
        "event": "handover-exclusive",
        "synced": synced,
        "wrapChanged": wrap_changed,
        "codexRecycled": codex_recycled,
        "deferred": deferred,
        "done": done,
    })
}

/// `pool/foreign-load.mjs:160` `log(event, extra)`.
pub fn handover_load(event: &str, extra: Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("event".into(), json!(event));
    for (k, v) in extra {
        m.insert(k, v);
    }
    Value::Object(m)
}
