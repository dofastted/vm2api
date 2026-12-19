//! Bridges `GatewayLogSink` (PG commit callbacks + local inflight/recent lifecycle) and
//! cache-Redis Pub/Sub (`{key_prefix}usage_logs:committed` + `{key_prefix}live:recent` ZSET)
//! into `vm2_panel::usage::UsageDeps` (`LiveLogs` + `UsageLogStreamHub`).

use gateway_store::cache::{GatewayCache, RedisUsageLogsEvent, spawn_redis_usage_logs_subscriber};
use gateway_store::log_sink::{CommittedLogBatch, GatewayLogSink, LocalLogLifecycleEvent};
use gateway_store::observability::{LIVE_RECENT_MAX_ENTRIES, LIVE_RECENT_TTL_MS};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tracing::warn;
use vm2_panel::usage::UsageDeps;

const ZSET_OVERLAP_SCAN_INTERVAL: Duration = Duration::from_secs(10);
const ZSET_OVERLAP_SCAN_LIMIT: usize = 512;
const REDIS_EVENT_CHANNEL_CAP: usize = 512;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Handle keeping the optional Redis usage-logs bridge alive until dropped/shutdown.
pub struct UsageLogBridgeHandle {
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl UsageLogBridgeHandle {
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl Drop for UsageLogBridgeHandle {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        for h in self.tasks.drain(..) {
            h.abort();
        }
    }
}

/// Attach non-blocking local `GatewayLogSink` commit & lifecycle observers to `usage_deps`
/// (`LiveLogs` + `UsageLogStreamHub`), and when `redis_url` is configured also spawn the shared
/// per-process Redis Pub/Sub subscriber + ZSET backfill & overlap-rescan coordinator.
pub fn attach_usage_log_bridge(
    log_sink: &Arc<GatewayLogSink>,
    cache: Arc<GatewayCache>,
    redis_url: Option<String>,
    usage: Arc<UsageDeps>,
) -> UsageLogBridgeHandle {
    // 1. Local PG commit observer (runs strictly AFTER `COMMIT` succeeds; non-blocking try_send).
    {
        let stream = Arc::clone(&usage.log_stream);
        log_sink.attach_commit_observer(Arc::new(move |batch: CommittedLogBatch| {
            stream.notify_committed_ids(batch.request_ids, false, HashMap::new());
        }));
    }

    // 2. Local lifecycle observer (`mark_inflight` / `clear_inflight` / `record_live_recent`).
    {
        let live = Arc::clone(&usage.live);
        let stream = Arc::clone(&usage.log_stream);
        log_sink.attach_lifecycle_observer(Arc::new(move |ev: LocalLogLifecycleEvent| {
            let ts = now_ms();
            match ev {
                LocalLogLifecycleEvent::Inflight {
                    request_id,
                    entry_json,
                    ..
                } => {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&entry_json) {
                        if let Some(formatted) = live.upsert_inflight(&request_id, map, ts) {
                            stream.notify_inflight(request_id, formatted, ts);
                        }
                    }
                }
                LocalLogLifecycleEvent::ClearInflight { request_id } => {
                    // Remove from local in-flight map without emitting a fake terminal SSE frame.
                    live.finish(&request_id, None, ts);
                }
                LocalLogLifecycleEvent::LiveRecentOnly {
                    request_id,
                    completed_at_ms,
                    payload_json,
                } => {
                    let completed = if completed_at_ms > 0 {
                        completed_at_ms as i64
                    } else {
                        ts
                    };
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&payload_json) {
                        live.finish(&request_id, Some(&map), completed);
                        stream.notify_live_recent(request_id, Value::Object(map), completed);
                    }
                }
            }
        }));
    }

    // 3. Cross-process cache-Redis Pub/Sub subscriber + ZSET backfill & overlap rescan.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    if let Some(url) = redis_url.filter(|u| !u.trim().is_empty()) {
        let (ev_tx, ev_rx) = mpsc::channel::<RedisUsageLogsEvent>(REDIS_EVENT_CHANNEL_CAP);
        let sub_handle = spawn_redis_usage_logs_subscriber(
            url,
            Arc::clone(&cache),
            Arc::new(move |ev| {
                let _ = ev_tx.try_send(ev);
            }),
            shutdown_rx.clone(),
        );
        let coord_handle = tokio::spawn(run_redis_coordinator(cache, usage, ev_rx, shutdown_rx));
        tasks.push(sub_handle);
        tasks.push(coord_handle);
    }

    UsageLogBridgeHandle { shutdown_tx, tasks }
}

async fn run_redis_coordinator(
    cache: Arc<GatewayCache>,
    usage: Arc<UsageDeps>,
    mut rx: mpsc::Receiver<RedisUsageLogsEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    let self_instance_id = cache.instance_id().to_owned();
    let mut connected = false;
    let mut disconnected_at_ms: Option<i64> = None;
    let mut saw_remote_instance = false;
    let mut overlap_scan = tokio::time::interval(ZSET_OVERLAP_SCAN_INTERVAL);
    overlap_scan.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    overlap_scan.tick().await;

    loop {
        tokio::select! {
            res = shutdown.changed() => {
                if res.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            maybe_ev = rx.recv() => {
                let Some(ev) = maybe_ev else {
                    break;
                };
                match ev {
                    RedisUsageLogsEvent::Connected { reconnected } => {
                        connected = true;
                        let now = now_ms();
                        let disconnect_gap = disconnected_at_ms
                            .take()
                            .map(|t| now.saturating_sub(t))
                            .unwrap_or(0);
                        let min_score = if reconnected && disconnect_gap > 0 {
                            now.saturating_sub(disconnect_gap + 1_000)
                                .max(now.saturating_sub(LIVE_RECENT_TTL_MS as i64))
                        } else {
                            now.saturating_sub(LIVE_RECENT_TTL_MS as i64)
                        };

                        if reconnected && saw_remote_instance && disconnect_gap > LIVE_RECENT_TTL_MS as i64 {
                            // Outage exceeded ZSET retention window: cannot prove cross-process continuity.
                            usage.log_stream.on_redis_reconnect(true);
                            continue;
                        }

                        // Drain any hints already buffered while connecting (subscribe-before-backfill).
                        let mut buffered_ids: Vec<String> = Vec::new();
                        let mut buffered_recent_only: Vec<String> = Vec::new();
                        while let Ok(pending) = rx.try_recv() {
                            if let RedisUsageLogsEvent::Hint {
                                source,
                                ids,
                                live_recent_only,
                                ..
                            } = pending
                            {
                                if source != self_instance_id {
                                    saw_remote_instance = true;
                                    if live_recent_only {
                                        buffered_recent_only.extend(ids);
                                    } else {
                                        buffered_ids.extend(ids);
                                    }
                                }
                            }
                        }

                        match cache
                            .read_live_recent_window(min_score, LIVE_RECENT_MAX_ENTRIES as usize)
                            .await
                        {
                            Some(entries) => {
                                let saturated = entries.len() >= LIVE_RECENT_MAX_ENTRIES as usize;
                                if reconnected && saw_remote_instance && saturated {
                                    usage.log_stream.on_redis_reconnect(true);
                                    continue;
                                }
                                let mut ids: Vec<String> = Vec::with_capacity(entries.len() + buffered_ids.len());
                                let mut fallbacks: HashMap<String, Value> = HashMap::new();
                                for (id, score_ms, payload_opt) in entries {
                                    if let Some(payload) = payload_opt {
                                        if let Ok(val @ Value::Object(_)) =
                                            serde_json::from_str::<Value>(&payload)
                                        {
                                            if let Some(m) = val.as_object() {
                                                usage.live.finish(&id, Some(m), score_ms);
                                            }
                                            fallbacks.insert(id.clone(), val);
                                        }
                                    }
                                    ids.push(id);
                                }
                                if !buffered_recent_only.is_empty() {
                                    if let Some(mget) =
                                        cache.mget_live_recent_entries(&buffered_recent_only).await
                                    {
                                        for (id, payload) in mget {
                                            if let Ok(val @ Value::Object(_)) =
                                                serde_json::from_str::<Value>(&payload)
                                            {
                                                if let Some(m) = val.as_object() {
                                                    usage.live.finish(&id, Some(m), now);
                                                }
                                                fallbacks.insert(id.clone(), val);
                                            }
                                        }
                                    }
                                    ids.extend(buffered_recent_only);
                                }
                                ids.extend(buffered_ids);
                                if !ids.is_empty() {
                                    usage.log_stream.notify_committed_ids(ids, true, fallbacks);
                                }
                                if reconnected {
                                    usage.log_stream.on_redis_reconnect(false);
                                }
                            }
                            None => {
                                warn!("usage-logs Redis ZSET backfill failed");
                                if reconnected && saw_remote_instance {
                                    usage.log_stream.on_redis_reconnect(true);
                                }
                            }
                        }
                    }
                    RedisUsageLogsEvent::Disconnected => {
                        connected = false;
                        disconnected_at_ms.get_or_insert_with(now_ms);
                    }
                    RedisUsageLogsEvent::Hint {
                        source,
                        ids,
                        live_recent_only,
                        ..
                    } => {
                        if source == self_instance_id || ids.is_empty() {
                            continue;
                        }
                        saw_remote_instance = true;
                        let mut fallbacks = HashMap::new();
                        if live_recent_only {
                            let now = now_ms();
                            if let Some(mget) = cache.mget_live_recent_entries(&ids).await {
                                for (id, payload) in mget {
                                    if let Ok(val @ Value::Object(_)) =
                                        serde_json::from_str::<Value>(&payload)
                                    {
                                        if let Some(m) = val.as_object() {
                                            usage.live.finish(&id, Some(m), now);
                                        }
                                        fallbacks.insert(id, val);
                                    }
                                }
                            }
                        }
                        usage.log_stream.notify_committed_ids(ids, true, fallbacks);
                    }
                }
            }
            _ = overlap_scan.tick() => {
                if !connected || usage.log_stream.subscriber_count() == 0 {
                    continue;
                }
                let now = now_ms();
                let min_score = now.saturating_sub(LIVE_RECENT_TTL_MS as i64);
                if let Some(entries) = cache
                    .read_live_recent_window(min_score, ZSET_OVERLAP_SCAN_LIMIT)
                    .await
                {
                    if !entries.is_empty() {
                        let mut ids = Vec::with_capacity(entries.len());
                        let mut fallbacks = HashMap::new();
                        for (id, score_ms, payload_opt) in entries {
                            if let Some(payload) = payload_opt {
                                if let Ok(val @ Value::Object(_)) =
                                    serde_json::from_str::<Value>(&payload)
                                {
                                    if let Some(m) = val.as_object() {
                                        usage.live.finish(&id, Some(m), score_ms);
                                    }
                                    fallbacks.insert(id.clone(), val);
                                }
                            }
                            ids.push(id);
                        }
                        usage.log_stream.notify_committed_ids(ids, true, fallbacks);
                    }
                }
            }
        }
    }
}
