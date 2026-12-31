use serde_json::{Map, Value, json};
use std::io::Write as _;
use vm2_core::jscompat_local::json::stringify;

pub fn emit(event: &Value) {
    let line = format!("{}\n", stringify(event));
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.flush();
}

pub fn emit_stderr(event: &Value) {
    let line = format!("{}\n", stringify(event));
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = lock.write_all(line.as_bytes());
    let _ = lock.flush();
}

pub trait EventSink: Send + Sync {
    fn stdout(&self, event: &Value);
    fn stderr(&self, event: &Value);
}

pub struct StdEvents;

impl EventSink for StdEvents {
    fn stdout(&self, event: &Value) {
        emit(event);
    }
    fn stderr(&self, event: &Value) {
        emit_stderr(event);
    }
}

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

pub fn standby_warm(ms: u64, links: Value) -> Value {
    json!({ "event": "standby-warm", "ms": ms, "links": links })
}

pub fn standby_activate(reason: &str, tasks: &[String]) -> Value {
    json!({ "event": "standby-activate", "reason": reason, "tasks": tasks })
}

pub fn standby_activated() -> Value {
    json!({ "event": "standby-activated" })
}

pub fn standby_activate_failed(reason: &str) -> Value {
    json!({ "event": "standby-activate-failed", "reason": reason })
}

pub fn handover_jobs_stopped() -> Value {
    json!({ "event": "handover-jobs-stopped" })
}

pub fn handover_released(ok: bool, inflight: usize) -> Value {
    json!({ "event": "handover-released", "ok": ok, "inflight": inflight })
}

pub fn handover_peer_gone() -> Value {
    json!({ "event": "handover-peer-gone" })
}

pub fn handover_wrap_sync(ok: bool, error: Option<&str>, failed: Vec<Value>) -> Value {
    json!({ "event": "handover-wrap-sync", "ok": ok, "error": error, "failed": failed })
}

pub fn empty_codex_recycled() -> Value {
    json!({ "recycled": [], "deferred": [], "failed": [] })
}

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

pub fn handover_load(event: &str, extra: Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("event".into(), json!(event));
    for (k, v) in extra {
        m.insert(k, v);
    }
    Value::Object(m)
}
