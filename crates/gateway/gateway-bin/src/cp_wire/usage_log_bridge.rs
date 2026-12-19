//! Bridges `GatewayLogSink` (PG commit callbacks + local inflight/recent lifecycle) and
//! cache-Redis Pub/Sub (`{key_prefix}usage_logs:committed` + monotonic `{key_prefix}usage_logs:seq`
//! / `{key_prefix}usage_logs:journal` watermark) into `vm2_panel::usage::UsageDeps`
//! (`LiveLogs` + `UsageLogStreamHub`).

use gateway_store::cache::{
    GatewayCache, RedisUsageLogsEvent, UsageLogsJournalEntry, spawn_redis_usage_logs_subscriber,
};
use gateway_store::log_sink::{CommittedLogBatch, GatewayLogSink, LocalLogLifecycleEvent};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tracing::warn;
use vm2_panel::usage::UsageDeps;

const WATERMARK_RECONCILE_INTERVAL: Duration = Duration::from_secs(5);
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
/// per-process Redis Pub/Sub subscriber + monotonic watermark reconciliation coordinator.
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
            stream.notify_committed_locators(
                batch.request_ids,
                batch.row_ids,
                false,
                HashMap::new(),
            );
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

    // 3. Cross-process cache-Redis Pub/Sub subscriber + provable seq/journal watermark coordinator.
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    if let Some(url) = redis_url.filter(|u| !u.trim().is_empty()) {
        let (ev_tx, ev_rx) = mpsc::channel::<RedisUsageLogsEvent>(REDIS_EVENT_CHANNEL_CAP);
        let overflow_flag = Arc::new(AtomicBool::new(false));
        let overflow_flag_cb = Arc::clone(&overflow_flag);
        let overflow_stream = Arc::clone(&usage.log_stream);
        let sub_handle = spawn_redis_usage_logs_subscriber(
            url,
            Arc::clone(&cache),
            Arc::new(move |ev| {
                if ev_tx.try_send(ev).is_err() {
                    overflow_flag_cb.store(true, Ordering::Release);
                    overflow_stream.reset_epoch("redis_event_channel_overflow");
                }
            }),
            shutdown_rx.clone(),
        );
        let coord_handle = tokio::spawn(run_redis_coordinator(
            cache,
            usage,
            ev_rx,
            overflow_flag,
            shutdown_rx,
        ));
        tasks.push(sub_handle);
        tasks.push(coord_handle);
    }

    UsageLogBridgeHandle { shutdown_tx, tasks }
}

async fn apply_remote_batch(
    cache: &GatewayCache,
    usage: &UsageDeps,
    ids: Vec<String>,
    row_ids: Vec<String>,
    live_recent_only: bool,
) {
    if ids.is_empty() && row_ids.is_empty() {
        return;
    }
    let mut fallbacks = HashMap::new();
    if live_recent_only && !ids.is_empty() {
        let now = now_ms();
        if let Some(mget) = cache.mget_live_recent_entries(&ids).await {
            for (id, payload) in mget {
                if let Ok(mut val @ Value::Object(_)) = serde_json::from_str::<Value>(&payload) {
                    if let Some(m) = val.as_object_mut() {
                        usage.live.finish(&id, Some(m), now);
                        m.insert("_live_recent_only".into(), Value::Bool(true));
                    }
                    fallbacks.insert(id, val);
                }
            }
        }
    }
    usage
        .log_stream
        .notify_committed_locators(ids, row_ids, true, fallbacks);
}

fn verify_contiguous_journal(
    entries: &[UsageLogsJournalEntry],
    start_seq: u64,
    end_seq: u64,
    self_instance_id: &str,
) -> bool {
    let expected_len = end_seq.saturating_sub(start_seq).saturating_add(1) as usize;
    if entries.len() != expected_len {
        return false;
    }
    for (idx, entry) in entries.iter().enumerate() {
        if entry.seq != start_seq + idx as u64 {
            return false;
        }
        if entry.gap && entry.source != self_instance_id {
            return false;
        }
    }
    true
}

async fn reconcile_watermark(
    cache: &GatewayCache,
    usage: &UsageDeps,
    self_instance_id: &str,
    last_covered_seq: &mut Option<u64>,
    is_reconnect: bool,
) {
    let Some(head_seq) = cache.read_usage_logs_watermark().await else {
        warn!("usage-logs Redis watermark read failed; resetting epoch");
        *last_covered_seq = None;
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(true);
        } else {
            usage.log_stream.reset_epoch("redis_watermark_read_failed");
        }
        return;
    };

    let Some(last) = *last_covered_seq else {
        *last_covered_seq = Some(head_seq);
        if is_reconnect {
            // No prior watermark anchor: cannot prove continuity across disconnect.
            usage.log_stream.on_redis_reconnect(true);
        } else if head_seq > 0 && usage.log_stream.subscriber_count() > 0 {
            // Active subscribers existed before Redis first connected -> cannot prove no remote events were missed.
            usage.log_stream.reset_epoch("redis_initial_connect_gap");
        }
        return;
    };

    if head_seq < last {
        // Redis restarted / flushed: watermark regressed.
        warn!(
            last_covered_seq = last,
            head_seq, "usage-logs Redis watermark regressed; resetting epoch"
        );
        *last_covered_seq = Some(head_seq);
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(true);
        } else {
            usage.log_stream.reset_epoch("redis_watermark_regressed");
        }
        return;
    }

    if head_seq == last {
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(false);
        }
        return;
    }

    let start_seq = last.saturating_add(1);
    match cache
        .read_usage_logs_journal_range(start_seq, head_seq)
        .await
    {
        Some(entries)
            if verify_contiguous_journal(&entries, start_seq, head_seq, self_instance_id) =>
        {
            for entry in entries {
                if entry.source != self_instance_id {
                    apply_remote_batch(
                        cache,
                        usage,
                        entry.ids,
                        entry.row_ids,
                        entry.live_recent_only,
                    )
                    .await;
                }
            }
            *last_covered_seq = Some(head_seq);
            if is_reconnect {
                usage.log_stream.on_redis_reconnect(false);
            }
        }
        _ => {
            warn!(
                start_seq,
                head_seq, "usage-logs Redis journal gap or remote publisher gap; resetting epoch"
            );
            *last_covered_seq = Some(head_seq);
            if is_reconnect {
                usage.log_stream.on_redis_reconnect(true);
            } else {
                usage.log_stream.reset_epoch("redis_journal_gap");
            }
        }
    }
}

async fn run_redis_coordinator(
    cache: Arc<GatewayCache>,
    usage: Arc<UsageDeps>,
    mut rx: mpsc::Receiver<RedisUsageLogsEvent>,
    overflow_flag: Arc<AtomicBool>,
    mut shutdown: watch::Receiver<bool>,
) {
    let self_instance_id = cache.instance_id().to_owned();
    let mut connected = false;
    let mut last_covered_seq: Option<u64> = None;
    let mut reconcile_tick = tokio::time::interval(WATERMARK_RECONCILE_INTERVAL);
    reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    reconcile_tick.tick().await;

    loop {
        if overflow_flag.swap(false, Ordering::AcqRel) {
            last_covered_seq = None;
        }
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
                if overflow_flag.swap(false, Ordering::AcqRel) {
                    last_covered_seq = None;
                }
                match ev {
                    RedisUsageLogsEvent::Connected { reconnected } => {
                        connected = true;
                        reconcile_watermark(
                            &cache,
                            &usage,
                            &self_instance_id,
                            &mut last_covered_seq,
                            reconnected,
                        )
                        .await;
                    }
                    RedisUsageLogsEvent::Disconnected => {
                        connected = false;
                    }
                    RedisUsageLogsEvent::Overflow => {
                        connected = false;
                        last_covered_seq = None;
                        usage.log_stream.reset_epoch("redis_push_queue_overflow");
                    }
                    RedisUsageLogsEvent::Hint {
                        source,
                        seq,
                        ids,
                        row_ids,
                        live_recent_only,
                        gap,
                        ..
                    } => {
                        if gap && source != self_instance_id {
                            usage.log_stream.reset_epoch("remote_publisher_hint_gap");
                            if let Some(s) = seq {
                                last_covered_seq = Some(s);
                            }
                            continue;
                        }
                        match (seq, last_covered_seq) {
                            (Some(s), Some(last)) if s <= last => {
                                // Already covered by an earlier hint or journal backfill.
                                continue;
                            }
                            (Some(s), Some(last)) if s > last.saturating_add(1) => {
                                // Missing sequence(s) between `last` and `s`: reconcile journal!
                                reconcile_watermark(
                                    &cache,
                                    &usage,
                                    &self_instance_id,
                                    &mut last_covered_seq,
                                    false,
                                )
                                .await;
                                continue;
                            }
                            (Some(s), _) => {
                                last_covered_seq = Some(s);
                            }
                            (None, _) => {}
                        }
                        if source == self_instance_id {
                            continue;
                        }
                        apply_remote_batch(&cache, &usage, ids, row_ids, live_recent_only).await;
                    }
                }
            }
            _ = reconcile_tick.tick() => {
                if !connected {
                    continue;
                }
                reconcile_watermark(
                    &cache,
                    &usage,
                    &self_instance_id,
                    &mut last_covered_seq,
                    false,
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::cache::GatewayCacheConfig;
    use vm2_panel::usage_log_stream::{BroadcastItem, UsageLogStreamConfig};

    #[tokio::test]
    async fn p1_3_redis_watermark_resets_epoch_on_unseen_remote_short_disconnect_gap() {
        let Some(redis_url) = ["TEST_REDIS_URL", "VM2API_TEST_REDIS_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        else {
            eprintln!("skip: TEST_REDIS_URL not set");
            return;
        };

        let prefix = format!("test-p1-3-wm-{}:", std::process::id());
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix,
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig::default(),
        ));
        let mut sub = usage
            .log_stream
            .subscribe(None, now_ms())
            .expect("subscribe");
        let before_epoch = usage.log_stream.current_epoch();

        let (ev_tx, ev_rx) = mpsc::channel(32);
        let (shut_tx, shut_rx) = watch::channel(false);
        let overflow_flag = Arc::new(AtomicBool::new(false));
        let coord = tokio::spawn(run_redis_coordinator(
            Arc::clone(&cache),
            Arc::clone(&usage),
            ev_rx,
            overflow_flag,
            shut_rx,
        ));

        // 1. Initial connect (no remote instance ever seen).
        ev_tx
            .send(RedisUsageLogsEvent::Connected { reconnected: false })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 2. Short 20ms disconnect during which an UNSEEN remote advances the Redis watermark
        //    without leaving contiguous journal coverage (simulating eviction / lost hint / flush).
        ev_tx.send(RedisUsageLogsEvent::Disconnected).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;

        assert!(
            cache.bump_usage_logs_seq_without_journal(5).await.is_some(),
            "bump seq on redis"
        );

        // 3. Reconnect: continuity CANNOT be proven -> MUST rotate epoch and push SnapshotRequired!
        ev_tx
            .send(RedisUsageLogsEvent::Connected { reconnected: true })
            .await
            .unwrap();

        let item = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv())
            .await
            .expect("expected SnapshotRequired after unprovable short disconnect gap")
            .expect("rx ok");
        assert!(
            matches!(item, BroadcastItem::SnapshotRequired),
            "expected SnapshotRequired, got {item:?}"
        );
        assert_ne!(usage.log_stream.current_epoch(), before_epoch);

        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), coord).await;
    }
}
