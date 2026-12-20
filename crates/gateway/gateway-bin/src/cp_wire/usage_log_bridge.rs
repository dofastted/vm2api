//! Bridges `GatewayLogSink` (PG commit callbacks + local inflight/recent lifecycle) and
//! cache-Redis Pub/Sub (`{key_prefix}usage_logs:committed` + monotonic `{key_prefix}usage_logs:seq`
//! / `{key_prefix}usage_logs:journal` watermark) into `vm2_panel::usage::UsageDeps`
//! (`LiveLogs` + `UsageLogStreamHub`).

use gateway_store::cache::{
    GatewayCache, RedisUsageLogsEvent, UsageLogsJournalEntry, UsageLogsWatermark,
    spawn_redis_usage_logs_subscriber,
};
use gateway_store::log_sink::{
    CommittedLogBatch, GatewayLogSink, LifecycleEventKind, LifecycleInterestGate,
    LocalLogLifecycleEvent,
};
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
            if !stream.has_recent_subscribers_or_mark_idle() {
                return;
            }
            stream.notify_committed_locators(
                batch.request_ids,
                batch.row_ids,
                false,
                HashMap::new(),
            );
        }));
    }

    // 2. Local lifecycle observer (`mark_inflight` / `clear_inflight` / `record_live_recent`).
    //    - Single authoritative in-flight source: when `gateway_inflight` is wired (standard
    //      `ControlPlaneRuntime` path), `GatewayLogSink.inflight` is the sole in-flight source of
    //      truth; the bridge NEVER mirrors gateway requests into `LiveLogs.inflight` (it only
    //      checks O(1) `recent_counts` via `format_inflight_if_not_recent` and emits SSE).
    //    - Narrowed zero-subscriber fast path: gated strictly AFTER `GatewayLogSink` makes the
    //      entry visible in `self.inflight` / `panel_recent`, paired with `subscribe()` via
    //      `has_recent_subscribers_or_mark_idle` (`SeqCst` fence + `ring.lock()` on idle entry).
    //    - Single recent writer (P2): `panel_recent` is the single writer to `LiveLogs.recent`;
    //      the bridge only emits SSE and falls back to `live.finish` when `panel_recent` is absent.
    {
        let live = Arc::clone(&usage.live);
        let stream = Arc::clone(&usage.log_stream);
        let sink_weak = Arc::downgrade(log_sink);

        let live_for_gate = Arc::clone(&live);
        let stream_for_gate = Arc::clone(&stream);
        let sink_for_gate = sink_weak.clone();
        let gate: LifecycleInterestGate = Arc::new(move |kind: LifecycleEventKind| match kind {
            LifecycleEventKind::Inflight => {
                if stream_for_gate.has_recent_subscribers_or_mark_idle() {
                    true
                } else {
                    live_for_gate.gateway_inflight.get().is_none()
                }
            }
            LifecycleEventKind::ClearInflight => live_for_gate.has_local_inflight(),
            LifecycleEventKind::LiveRecentOnly => {
                if stream_for_gate.has_recent_subscribers_or_mark_idle() {
                    true
                } else {
                    sink_for_gate
                        .upgrade()
                        .is_none_or(|sink| sink.panel_recent.get().is_none())
                }
            }
        });

        log_sink.attach_lifecycle_observer_with_gate(
            gate,
            Arc::new(move |ev: LocalLogLifecycleEvent| {
                let ts = stream.now_ms();
                match ev {
                    LocalLogLifecycleEvent::Inflight {
                        request_id,
                        entry_json,
                        ..
                    } => {
                        let want_sse = stream.has_recent_subscribers_or_mark_idle();
                        let has_gw_inflight = live.gateway_inflight.get().is_some();
                        if !want_sse && has_gw_inflight {
                            return;
                        }
                        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&entry_json) {
                            let formatted = if has_gw_inflight {
                                live.format_inflight_if_not_recent(&request_id, map, ts)
                            } else {
                                live.upsert_inflight(&request_id, map, ts)
                            };
                            if let Some(formatted) = formatted {
                                if want_sse {
                                    stream.notify_inflight(request_id, formatted, ts);
                                }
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
                        let has_panel_recent = sink_weak
                            .upgrade()
                            .is_some_and(|sink| sink.panel_recent.get().is_some());
                        let want_sse = stream.has_recent_subscribers_or_mark_idle();
                        if has_panel_recent && !want_sse {
                            return;
                        }
                        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&payload_json)
                        {
                            if !has_panel_recent {
                                live.finish(&request_id, Some(&map), completed);
                            }
                            if want_sse {
                                stream.notify_live_recent(
                                    request_id,
                                    Value::Object(map),
                                    completed,
                                );
                            }
                        }
                    }
                }
            }),
        );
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
                    overflow_stream.reset_epoch_coalesced("redis_event_channel_overflow");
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
                if let Ok(val @ Value::Object(_)) = serde_json::from_str::<Value>(&payload) {
                    // Never force-inject `_live_recent_only`: only allow recent-only fallback
                    // when the Redis payload itself explicitly carries `_live_recent_only: true`.
                    if val.get("_live_recent_only") == Some(&Value::Bool(true)) {
                        if let Some(m) = val.as_object() {
                            usage.live.finish(&id, Some(m), now);
                        }
                        fallbacks.insert(id, val);
                    }
                }
            }
        }
    }
    usage
        .log_stream
        .notify_committed_locators(ids, row_ids, true, fallbacks);
}

fn is_cold_start_gen1(last: &UsageLogsWatermark, generation: Option<&str>) -> bool {
    last.seq == 0 && last.generation.is_none() && generation.is_some_and(|g| g.starts_with("1:"))
}

fn verify_contiguous_journal(
    entries: &[UsageLogsJournalEntry],
    expected_gen: Option<&str>,
    start_seq: u64,
    end_seq: u64,
    self_instance_id: &str,
) -> bool {
    let Some(expected_gen) = expected_gen.filter(|g| !g.is_empty()) else {
        return false;
    };
    let expected_len = end_seq.saturating_sub(start_seq).saturating_add(1) as usize;
    if entries.len() != expected_len {
        return false;
    }
    for (idx, entry) in entries.iter().enumerate() {
        if entry.seq != start_seq + idx as u64 {
            return false;
        }
        if entry.generation.as_deref() != Some(expected_gen) {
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
    last_covered: &mut Option<UsageLogsWatermark>,
    is_reconnect: bool,
) {
    let Some(head) = cache.read_usage_logs_watermark().await else {
        warn!("usage-logs Redis watermark read failed; resetting epoch");
        *last_covered = None;
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(true);
        } else {
            usage.log_stream.reset_epoch("redis_watermark_read_failed");
        }
        return;
    };

    let Some(last) = last_covered.clone() else {
        *last_covered = Some(head.clone());
        if is_reconnect {
            // No prior watermark anchor: cannot prove continuity across disconnect.
            usage.log_stream.on_redis_reconnect(true);
        } else if head.seq > 0 && usage.log_stream.subscriber_count() > 0 {
            // Active subscribers existed before Redis first connected -> cannot prove no remote events were missed.
            usage.log_stream.reset_epoch("redis_initial_connect_gap");
        }
        return;
    };

    if head.generation != last.generation {
        if is_cold_start_gen1(&last, head.generation.as_deref()) && head.seq > 0 {
            // Cold start from empty Redis into initial generation 1: try provable backfill from seq 1.
            match cache.read_usage_logs_journal_range(1, head.seq).await {
                Some(entries)
                    if verify_contiguous_journal(
                        &entries,
                        head.generation.as_deref(),
                        1,
                        head.seq,
                        self_instance_id,
                    ) =>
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
                    *last_covered = Some(head);
                    if is_reconnect {
                        usage.log_stream.on_redis_reconnect(false);
                    }
                    return;
                }
                _ => {}
            }
        }
        warn!(
            last_gen = ?last.generation,
            last_seq = last.seq,
            head_gen = ?head.generation,
            head_seq = head.seq,
            "usage-logs Redis publisher generation changed; resetting epoch"
        );
        *last_covered = Some(head);
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(true);
        } else {
            usage.log_stream.reset_epoch("redis_publisher_gen_changed");
        }
        return;
    }

    if head.seq < last.seq {
        // Redis restarted / flushed / seq regressed within same generation.
        warn!(
            last_covered_seq = last.seq,
            head_seq = head.seq,
            "usage-logs Redis watermark regressed; resetting epoch"
        );
        *last_covered = Some(head);
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(true);
        } else {
            usage.log_stream.reset_epoch("redis_watermark_regressed");
        }
        return;
    }

    if head.seq == last.seq {
        if is_reconnect {
            usage.log_stream.on_redis_reconnect(false);
        }
        return;
    }

    let start_seq = last.seq.saturating_add(1);
    match cache
        .read_usage_logs_journal_range(start_seq, head.seq)
        .await
    {
        Some(entries)
            if verify_contiguous_journal(
                &entries,
                head.generation.as_deref(),
                start_seq,
                head.seq,
                self_instance_id,
            ) =>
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
            *last_covered = Some(head);
            if is_reconnect {
                usage.log_stream.on_redis_reconnect(false);
            }
        }
        _ => {
            warn!(
                start_seq,
                head_seq = head.seq,
                "usage-logs Redis journal gap or remote publisher gap; resetting epoch"
            );
            *last_covered = Some(head);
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
    let mut last_covered: Option<UsageLogsWatermark> = None;
    let mut reconcile_tick = tokio::time::interval(WATERMARK_RECONCILE_INTERVAL);
    reconcile_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    reconcile_tick.tick().await;

    loop {
        if overflow_flag.swap(false, Ordering::AcqRel) {
            last_covered = None;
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
                    last_covered = None;
                }
                match ev {
                    RedisUsageLogsEvent::Connected { reconnected } => {
                        connected = true;
                        reconcile_watermark(
                            &cache,
                            &usage,
                            &self_instance_id,
                            &mut last_covered,
                            reconnected,
                        )
                        .await;
                    }
                    RedisUsageLogsEvent::Disconnected => {
                        connected = false;
                    }
                    RedisUsageLogsEvent::Overflow => {
                        connected = false;
                        last_covered = None;
                        usage.log_stream.reset_epoch("redis_push_queue_overflow");
                    }
                    RedisUsageLogsEvent::Hint {
                        source,
                        generation,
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
                                last_covered = Some(UsageLogsWatermark { generation, seq: s });
                            }
                            continue;
                        }
                        let (Some(hint_gen), Some(s)) = (generation.filter(|g| !g.is_empty()), seq) else {
                            // Unsequenced or generation-less hint cannot prove continuity.
                            reconcile_watermark(
                                &cache,
                                &usage,
                                &self_instance_id,
                                &mut last_covered,
                                false,
                            )
                            .await;
                            continue;
                        };
                        match last_covered.as_ref() {
                            Some(last) if last.generation.as_deref() != Some(hint_gen.as_str()) => {
                                if is_cold_start_gen1(last, Some(hint_gen.as_str())) && s == 1 {
                                    last_covered = Some(UsageLogsWatermark {
                                        generation: Some(hint_gen),
                                        seq: 1,
                                    });
                                } else if is_cold_start_gen1(last, Some(hint_gen.as_str())) {
                                    reconcile_watermark(
                                        &cache,
                                        &usage,
                                        &self_instance_id,
                                        &mut last_covered,
                                        false,
                                    )
                                    .await;
                                    continue;
                                } else {
                                    warn!(
                                        last_gen = ?last.generation,
                                        last_seq = last.seq,
                                        hint_gen = %hint_gen,
                                        hint_seq = s,
                                        "usage-logs Redis publisher generation changed on hint; resetting epoch"
                                    );
                                    last_covered = Some(UsageLogsWatermark {
                                        generation: Some(hint_gen),
                                        seq: s,
                                    });
                                    usage
                                        .log_stream
                                        .reset_epoch("redis_publisher_gen_changed");
                                    continue;
                                }
                            }
                            Some(last) if s <= last.seq => {
                                // Already covered by an earlier hint or journal backfill in this generation.
                                continue;
                            }
                            Some(last) if s > last.seq.saturating_add(1) => {
                                // Missing sequence(s) between `last.seq` and `s`: reconcile journal!
                                reconcile_watermark(
                                    &cache,
                                    &usage,
                                    &self_instance_id,
                                    &mut last_covered,
                                    false,
                                )
                                .await;
                                continue;
                            }
                            Some(_) => {
                                last_covered = Some(UsageLogsWatermark {
                                    generation: Some(hint_gen),
                                    seq: s,
                                });
                            }
                            None => {
                                if usage.log_stream.subscriber_count() > 0
                                    && !(hint_gen.starts_with("1:") && s == 1)
                                {
                                    usage.log_stream.reset_epoch("redis_unanchored_hint");
                                }
                                last_covered = Some(UsageLogsWatermark {
                                    generation: Some(hint_gen),
                                    seq: s,
                                });
                            }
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
                    &mut last_covered,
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

    #[tokio::test]
    async fn p1_2_record_live_recent_then_enqueue_usage_without_pg_commit_must_not_emit_fake_terminal()
     {
        let Some(pg_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let Some(redis_url) = ["VM2API_TEST_REDIS_URL", "TEST_REDIS_URL"]
            .iter()
            .find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
        else {
            eprintln!("skip: VM2API_TEST_REDIS_URL not set");
            return;
        };

        let schema = format!("bridge_p1_2_{}_{}", std::process::id(), now_ms());
        let admin_pool = gateway_store::build_pg_pool(&pg_url, 1).expect("admin pg pool");
        let admin_client = admin_pool.get().await.expect("admin pg client");
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if pg_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{pg_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(scoped_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("run migrations");

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let prefix = format!("test-p1-2-{}-{}:", std::process::id(), now_ms());
        let cache_a = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let cache_b = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url),
                ..GatewayCacheConfig::default()
            })
            .await,
        );

        let sink_a = gateway_store::GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            Some(Arc::clone(&cache_a)),
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );

        let store_b = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage_b = Arc::new(UsageDeps::with_stream_config(
            store_b,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(15),
                recheck_base_delay: Duration::from_millis(20),
                recheck_max_attempts: 2,
                ..UsageLogStreamConfig::default()
            },
        ));
        let mut sub_b = usage_b
            .log_stream
            .subscribe(None, now_ms())
            .expect("subscribe");

        use gateway_store::LogSink as _;
        let req_id = format!("req-p1-2-race-{}", now_ms());
        let row_201 = gateway_store::UsageLogRow {
            id: req_id.clone(),
            request_id: req_id.clone(),
            created_at: "2026-12-19T10:00:01.000Z".into(),
            model: Some("claude-sonnet-4-6".into()),
            status: Some(201),
            ..gateway_store::UsageLogRow::default()
        };
        let row_202 = gateway_store::UsageLogRow {
            id: req_id.clone(),
            request_id: req_id.clone(),
            created_at: "2026-12-19T10:00:02.000Z".into(),
            model: Some("claude-sonnet-4-6".into()),
            status: Some(202),
            ..gateway_store::UsageLogRow::default()
        };

        // Reproduce exact round-2 finding: record_live_recent(201) then enqueue_usage(202) on same ID,
        // without committing to PG (0 rows in PG, and Redis payload has no `_live_recent_only` marker).
        sink_a.record_live_recent(&row_201, now_ms() as u64);
        sink_a.enqueue_usage(row_202);
        sink_a.flush_live_inflight().await;

        // Verify PG has 0 rows and Redis payload does NOT carry `_live_recent_only: true`.
        let pg_client = pool.get().await.expect("pg client");
        let pg_count: i64 = pg_client
            .query_one(
                "SELECT COUNT(*) FROM usage_logs WHERE request_id = $1",
                &[&req_id],
            )
            .await
            .expect("count")
            .get(0);
        assert_eq!(pg_count, 0, "PG must have 0 rows for uncommitted request");
        let redis_map = cache_b
            .mget_live_recent_entries(std::slice::from_ref(&req_id))
            .await
            .expect("mget");
        let redis_val: Value =
            serde_json::from_str(redis_map.get(&req_id).expect("redis payload present")).unwrap();
        assert_eq!(redis_val["status"], 202);
        assert!(
            redis_val.get("_live_recent_only") != Some(&Value::Bool(true)),
            "enqueue_usage(202) payload in Redis must NOT have _live_recent_only: true"
        );

        // Remote node receives a `live_recent_only = true` batch hint while Redis holds unmarked 202
        // and PG holds 0 rows. It MUST NOT force-inject `_live_recent_only: true` or emit fake 202!
        apply_remote_batch(&cache_b, &usage_b, vec![req_id.clone()], Vec::new(), true).await;
        usage_b.log_stream.flush_pending().await;
        tokio::time::sleep(Duration::from_millis(250)).await;

        let mut emitted_202 = false;
        while let Ok(item) = sub_b.rx.try_recv() {
            if let BroadcastItem::Event(ev) = item {
                if ev.event.request_id == req_id && !ev.event.in_flight {
                    emitted_202 = true;
                }
            }
        }
        assert!(
            !emitted_202,
            "MUST NOT emit fake terminal 202 frame when PG has 0 rows and Redis lacks _live_recent_only marker"
        );

        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn p1_3_redis_seq_reset_and_catchup_past_last_seq_triggers_snapshot_required() {
        let Some(pg_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"].iter().find_map(|k| {
            std::env::var(k)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        }) else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let Some(redis_url) = ["VM2API_TEST_REDIS_URL", "TEST_REDIS_URL"]
            .iter()
            .find_map(|k| {
                std::env::var(k)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
        else {
            eprintln!("skip: VM2API_TEST_REDIS_URL not set");
            return;
        };

        let schema = format!("bridge_p1_3_{}_{}", std::process::id(), now_ms());
        let admin_pool = gateway_store::build_pg_pool(&pg_url, 1).expect("admin pg pool");
        let admin_client = admin_pool.get().await.expect("admin pg client");
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if pg_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{pg_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(scoped_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("run migrations");

        let pool = gateway_store::build_pg_pool(&scoped_url, 2).expect("pg pool");
        let pg_c = pool.get().await.expect("pg client");
        // Seed real PG rows for gen1 (1..=11) and gen2 (1..=12) so PG hydration succeeds cleanly.
        for i in 1..=11u64 {
            pg_c.execute(
                "INSERT INTO usage_logs (id, request_id, created_at, path, model, status)
                 VALUES ($1, $2, $3, '/v1/messages', 'claude-sonnet-4-6', 200)",
                &[
                    &format!("ul-g1-{i}"),
                    &format!("req-gen1-{i}"),
                    &format!("2026-12-19T10:10:{i:02}.000Z"),
                ],
            )
            .await
            .expect("seed gen1");
        }
        for i in 1..=12u64 {
            pg_c.execute(
                "INSERT INTO usage_logs (id, request_id, created_at, path, model, status)
                 VALUES ($1, $2, $3, '/v1/messages', 'claude-sonnet-4-6', 200)",
                &[
                    &format!("ul-g2-{i}"),
                    &format!("req-gen2-{i}"),
                    &format!("2026-12-19T10:11:{i:02}.000Z"),
                ],
            )
            .await
            .expect("seed gen2");
        }

        let prefix = format!("test-p1-3-reset-{}-{}:", std::process::id(), now_ms());
        let cache_pub = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let cache_sub = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );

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
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(15),
                ..UsageLogStreamConfig::default()
            },
        ));
        let mut sub = usage
            .log_stream
            .subscribe(None, now_ms())
            .expect("subscribe");

        let (ev_tx, ev_rx) = mpsc::channel(128);
        let (shut_tx, shut_rx) = watch::channel(false);
        let overflow_flag = Arc::new(AtomicBool::new(false));
        let sub_handle = spawn_redis_usage_logs_subscriber(
            redis_url,
            Arc::clone(&cache_sub),
            Arc::new(move |ev| {
                let _ = ev_tx.try_send(ev);
            }),
            shut_rx.clone(),
        );
        let coord = tokio::spawn(run_redis_coordinator(
            Arc::clone(&cache_sub),
            Arc::clone(&usage),
            ev_rx,
            overflow_flag,
            shut_rx,
        ));
        // Wait for Redis subscriber to connect & subscribe.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 1. Publish gen1 events 1..=11 via real Redis Lua script + Pub/Sub.
        for i in 1..=11u64 {
            let id = format!("req-gen1-{i}");
            let res = cache_pub
                .publish_usage_logs_event(std::slice::from_ref(&id), &[], now_ms(), false, false)
                .await;
            assert!(res.is_some(), "publish gen1 seq {i}");
        }
        // Wait until all 11 gen1 events are delivered without any SnapshotRequired.
        let mut seen_gen1 = 0usize;
        let dl1 = tokio::time::Instant::now() + Duration::from_secs(3);
        while seen_gen1 < 11 && tokio::time::Instant::now() < dl1 {
            if let Ok(Ok(item)) =
                tokio::time::timeout(Duration::from_millis(200), sub.rx.recv()).await
            {
                match item {
                    BroadcastItem::Event(ev) if ev.event.request_id.starts_with("req-gen1-") => {
                        seen_gen1 += 1;
                    }
                    BroadcastItem::SnapshotRequired => {
                        panic!("unexpected SnapshotRequired during normal gen1 1..=11 delivery");
                    }
                    _ => {}
                }
            }
        }
        assert_eq!(seen_gen1, 11, "expected all 11 gen1 events delivered");
        let epoch_at_11 = usage.log_stream.current_epoch();

        // 2. Reset Redis `usage_logs:seq` (11 -> 1) and publish 12 new events rapidly (1..=12)!
        assert!(
            cache_pub.delete_usage_logs_keys(false).await.is_some(),
            "delete seq key"
        );
        for i in 1..=12u64 {
            let id = format!("req-gen2-{i}");
            let res = cache_pub
                .publish_usage_logs_event(std::slice::from_ref(&id), &[], now_ms(), false, false)
                .await;
            assert!(res.is_some(), "publish gen2 seq {i}");
        }

        // 3. Subscriber MUST detect publisher generation change, rotate epoch, and emit SnapshotRequired!
        let mut saw_snapshot = false;
        let dl2 = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < dl2 {
            match tokio::time::timeout(Duration::from_millis(150), sub.rx.recv()).await {
                Ok(Ok(BroadcastItem::SnapshotRequired)) => {
                    saw_snapshot = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        assert!(
            saw_snapshot,
            "seq reset 11->1..=12 MUST trigger SnapshotRequired (cannot silently drop 1..=11 and accept 12)"
        );
        assert_ne!(
            usage.log_stream.current_epoch(),
            epoch_at_11,
            "epoch must rotate after publisher seq reset"
        );
        let old_cursor = format!("{epoch_at_11}:11");
        assert!(
            usage
                .log_stream
                .subscribe(Some(&old_cursor), now_ms())
                .is_err(),
            "old cursor must return 409 SnapshotRequired after seq reset"
        );

        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), sub_handle).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), coord).await;
        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r3_p1_1_failed_last_batch_publish_retries_gap_without_new_traffic() {
        use gateway_store::LogSink;
        let Some(pg_url) = ["VM2API_TEST_PG_URL", "TEST_PG_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        else {
            eprintln!("skip: VM2API_TEST_PG_URL not set");
            return;
        };
        let Some(redis_url) = ["VM2API_TEST_REDIS_URL", "TEST_REDIS_URL"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
        else {
            eprintln!("skip: VM2API_TEST_REDIS_URL not set");
            return;
        };

        let schema = format!("bridge_r3_p1_1_{}_{}", std::process::id(), now_ms());
        let admin_pool = gateway_store::build_pg_pool(&pg_url, 1).expect("admin pg pool");
        let admin_client = admin_pool.get().await.expect("admin pg client");
        admin_client
            .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
            .await
            .expect("create schema");
        let sep = if pg_url.contains('?') { '&' } else { '?' };
        let scoped_url = format!("{pg_url}{sep}options=-csearch_path%3D{schema}");
        vm2_store::migrations::apply_migrations(
            &gateway_store::StoreConfig {
                database_url: Some(scoped_url.clone()),
                ..Default::default()
            },
            &vm2_store::migrations::MigrateOptions {
                source: vm2_store::migrations::MigrationSource::Embedded,
                lock_scope: vm2_store::migrations::LockScope::Schema,
                ..Default::default()
            },
        )
        .await
        .expect("run migrations");

        let prefix = format!("test-r3-p1-1-{}-{}:", std::process::id(), now_ms());
        let cache_pub = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix.clone(),
                redis_url: Some(redis_url.clone()),
                circuit_failure_threshold: 1,
                circuit_cooldowns_ms: vec![1_000],
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let cache_sub = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                key_prefix: prefix,
                redis_url: Some(redis_url.clone()),
                ..GatewayCacheConfig::default()
            })
            .await,
        );

        let pool = gateway_store::build_pg_pool(&scoped_url, 4).expect("pg pool");
        let sink = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            Some(Arc::clone(&cache_pub)),
            gateway_store::LogSinkConfig {
                auto_spawn_worker: true,
                flush_interval: Duration::from_secs(60),
                ..Default::default()
            },
        );
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(15),
                ..UsageLogStreamConfig::default()
            },
        ));
        usage
            .log_stream
            .ensure_worker_started(usage.store.clone(), usage.live.clone());
        let mut sub = usage
            .log_stream
            .subscribe(None, now_ms())
            .expect("subscribe");

        let (ev_tx, ev_rx) = mpsc::channel(128);
        let (shut_tx, shut_rx) = watch::channel(false);
        let overflow_flag = Arc::new(AtomicBool::new(false));
        let sub_handle = spawn_redis_usage_logs_subscriber(
            redis_url,
            Arc::clone(&cache_sub),
            Arc::new(move |ev| {
                let _ = ev_tx.try_send(ev);
            }),
            shut_rx.clone(),
        );
        let coord = tokio::spawn(run_redis_coordinator(
            Arc::clone(&cache_sub),
            Arc::clone(&usage),
            ev_rx,
            overflow_flag,
            shut_rx,
        ));
        tokio::time::sleep(Duration::from_millis(200)).await;

        // 1. Baseline committed row succeeds and delivers normally.
        let row1 = gateway_store::UsageLogRow {
            id: "row-r3-base".to_owned(),
            request_id: "req-r3-base".to_owned(),
            created_at: "2026-12-19T10:40:01.000Z".to_owned(),
            path: Some("/v1/messages".to_owned()),
            status: Some(200),
            model: Some("claude-sonnet-4-6".to_owned()),
            ..Default::default()
        };
        sink.enqueue_usage(row1);
        let (flushed1, _, _, errs1) = sink.flush_one_batch().await;
        assert_eq!((flushed1, errs1), (1, 0));

        let mut saw_base = false;
        let dl1 = tokio::time::Instant::now() + Duration::from_secs(3);
        while !saw_base && tokio::time::Instant::now() < dl1 {
            if let Ok(Ok(BroadcastItem::Event(ev))) =
                tokio::time::timeout(Duration::from_millis(200), sub.rx.recv()).await
            {
                if ev.event.request_id == "req-r3-base" {
                    saw_base = true;
                }
            }
        }
        assert!(saw_base, "baseline committed row must arrive via Redis");
        let epoch_before = usage.log_stream.current_epoch();

        // 2. Open publisher Redis circuit so the final committed batch's hint publish FAILS.
        cache_pub.record_l2_error();
        assert!(
            cache_pub.is_redis_circuit_open(),
            "publisher circuit must be open before committing final batch"
        );

        let row2 = gateway_store::UsageLogRow {
            id: "row-r3-final".to_owned(),
            request_id: "req-r3-final".to_owned(),
            created_at: "2026-12-19T10:40:02.000Z".to_owned(),
            path: Some("/v1/messages".to_owned()),
            status: Some(200),
            model: Some("claude-sonnet-4-6".to_owned()),
            ..Default::default()
        };
        sink.enqueue_usage(row2);
        let (flushed2, _, _, errs2) = sink.flush_one_batch().await;
        assert_eq!((flushed2, errs2), (1, 0));

        // Give run_redis_hint_loop time to attempt publish and observe failure while circuit is open.
        tokio::time::sleep(Duration::from_millis(120)).await;

        // 3. Recover Redis on publisher side and send ZERO new traffic!
        cache_pub.record_l2_success();
        assert!(!cache_pub.is_redis_circuit_open());

        // 4. Independent gap retry backoff MUST emit gap -> SnapshotRequired WITHOUT any new traffic!
        let mut saw_snapshot = false;
        let dl2 = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < dl2 {
            match tokio::time::timeout(Duration::from_millis(200), sub.rx.recv()).await {
                Ok(Ok(BroadcastItem::SnapshotRequired)) => {
                    saw_snapshot = true;
                    break;
                }
                Ok(Ok(_)) => continue,
                Err(_) => continue,
                Ok(Err(_)) => break,
            }
        }
        assert!(
            saw_snapshot,
            "failed last-batch Redis publish MUST retry gap independently after Redis recovers, without waiting for new traffic"
        );
        assert_ne!(
            usage.log_stream.current_epoch(),
            epoch_before,
            "subscriber epoch must rotate once retried gap arrives"
        );

        let _ = shut_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), sub_handle).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), coord).await;
        let _ = sink.drain(Duration::from_millis(200)).await;
        let _ = admin_client
            .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
            .await;
    }

    #[tokio::test]
    async fn r8_p2_record_live_recent_single_writer_keeps_1001_ids_and_one_slot_per_id() {
        use gateway_store::LogSink as _;

        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: None,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store.clone(),
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let sink = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool.clone()),
            None,
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );

        // Wire panel_recent identically to ControlPlaneRuntime::start.
        let live_weak = Arc::downgrade(&usage.live);
        sink.panel_recent.get_or_init(|| {
            Box::new(move |id, summary, at| {
                if let Some(live) = live_weak.upgrade() {
                    live.finish(id, Some(summary), at as i64);
                }
            })
        });
        let _bridge = attach_usage_log_bridge(&sink, Arc::clone(&cache), None, Arc::clone(&usage));

        let now = now_ms();
        let make_row = |id: &str| gateway_store::UsageLogRow {
            id: id.to_owned(),
            request_id: id.to_owned(),
            created_at: "2026-12-20T12:00:00.000Z".to_owned(),
            model: Some("claude-sonnet-4-6".to_owned()),
            status: Some(429),
            ..gateway_store::UsageLogRow::default()
        };

        // 1. A single record_live_recent MUST occupy exactly 1 slot in LiveLogs.recent (not 2).
        sink.record_live_recent(&make_row("req-p2-single"), now as u64);
        assert_eq!(
            usage.live.recent_len(),
            1,
            "single record_live_recent must occupy exactly 1 slot in recent, not 2"
        );

        // 2. Window boundary: 1,001 distinct IDs at the same timestamp MUST all be retained
        //    (RECENT_MAX = 2,000; double-writing would push 2,002 entries and evict the first ID).
        usage.live.clear();
        for i in 0..1_001usize {
            let id = format!("req-p2-{i:04}");
            sink.record_live_recent(&make_row(&id), now as u64);
        }
        assert_eq!(
            usage.live.recent_len(),
            1_001,
            "1001 distinct record_live_recent calls must occupy 1001 recent slots"
        );
        let listed = usage.live.list_live_and_recent(2_000, true, now);
        assert_eq!(
            listed.len(),
            1_001,
            "all 1001 distinct recent IDs must be returned when bridge is attached"
        );
        assert!(
            listed
                .iter()
                .any(|v| v.get("request_id") == Some(&serde_json::json!("req-p2-0000"))),
            "first ID req-p2-0000 must not be evicted at 1001 distinct entries"
        );

        // 3. Fallback: when panel_recent is NOT wired, bridge still populates LiveLogs.recent once.
        let usage_fallback = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let sink_no_panel = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool),
            None,
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );
        let _bridge_fb =
            attach_usage_log_bridge(&sink_no_panel, cache, None, Arc::clone(&usage_fallback));
        sink_no_panel.record_live_recent(&make_row("req-p2-fallback"), now as u64);
        assert_eq!(
            usage_fallback.live.recent_len(),
            1,
            "without panel_recent, bridge fallback must still write once to LiveLogs.recent"
        );
    }

    #[tokio::test]
    async fn r8_p1_zero_subscribers_skips_bridge_work_and_still_delivers_when_subscribed() {
        use gateway_store::LogSink as _;

        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: None,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let sink = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool),
            None,
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );

        // Wire gateway_inflight + panel_recent identically to ControlPlaneRuntime::start.
        let logs_for_inflight = Arc::clone(&sink);
        usage
            .live
            .gateway_inflight
            .get_or_init(|| Box::new(move || logs_for_inflight.panel_inflight()));
        let live_weak = Arc::downgrade(&usage.live);
        sink.panel_recent.get_or_init(|| {
            Box::new(move |id, summary, at| {
                if let Some(live) = live_weak.upgrade() {
                    live.finish(id, Some(summary), at as i64);
                }
            })
        });
        let _bridge = attach_usage_log_bridge(&sink, cache, None, Arc::clone(&usage));

        let initial_epoch = usage.log_stream.current_epoch();
        let now = now_ms();

        // 1. With 0 subscribers (never subscribed), mark_inflight MUST skip LiveLogs.inflight
        //    duplication while gateway_inflight still exposes it to panel reads.
        sink.mark_inflight(
            "req-idle-1",
            &gateway_store::InflightMeta {
                started_at_ms: now as u64,
                phase: "routing".into(),
                model: "claude-sonnet-4-6".into(),
                ..Default::default()
            },
        );
        assert!(
            !usage.live.has_local_inflight(),
            "0-subscriber mark_inflight must skip LiveLogs.inflight duplication when gateway_inflight is wired"
        );
        let listed = usage.live.list_live_and_recent(10, false, now);
        assert!(
            listed
                .iter()
                .any(|v| v.get("request_id") == Some(&serde_json::json!("req-idle-1"))),
            "gateway_inflight must still expose in-flight request to panel reads"
        );
        sink.clear_inflight("req-idle-1");
        assert!(!usage.live.has_local_inflight());

        let make_row = |id: &str| gateway_store::UsageLogRow {
            id: id.to_owned(),
            request_id: id.to_owned(),
            created_at: "2026-12-20T12:00:00.000Z".to_owned(),
            model: Some("claude-sonnet-4-6".to_owned()),
            status: Some(429),
            ..gateway_store::UsageLogRow::default()
        };
        sink.record_live_recent(&make_row("req-idle-recent"), now as u64);
        assert_eq!(usage.live.recent_len(), 1);
        usage.log_stream.flush_pending().await;
        assert_eq!(
            usage.log_stream.metrics_snapshot()["published_events"],
            serde_json::json!(0),
            "0-subscriber events must not be published into SSE ring"
        );

        // 2. First subscriber connects: idle_gap rotates epoch cleanly, and active events deliver.
        let mut sub = usage
            .log_stream
            .subscribe(None, now_ms())
            .expect("subscribe");
        assert_ne!(
            usage.log_stream.current_epoch(),
            initial_epoch,
            "idle_gap from skipped 0-subscriber traffic must rotate epoch on subscribe"
        );

        let ts = now_ms();
        sink.mark_inflight(
            "req-active-1",
            &gateway_store::InflightMeta {
                started_at_ms: ts as u64,
                phase: "streaming".into(),
                model: "claude-sonnet-4-6".into(),
                ..Default::default()
            },
        );
        usage.log_stream.flush_pending().await;
        let inf_ev = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv())
            .await
            .expect("inflight SSE")
            .expect("rx ok");
        match inf_ev {
            BroadcastItem::Event(ev) => {
                assert_eq!(ev.event.request_id, "req-active-1");
                assert!(ev.event.in_flight);
            }
            other => panic!("expected inflight Event, got {other:?}"),
        }

        let recent_before = usage.live.recent_len();
        sink.record_live_recent(&make_row("req-active-1"), ts as u64);
        assert_eq!(
            usage.live.recent_len(),
            recent_before + 1,
            "active subscriber must still only write 1 slot to LiveLogs.recent"
        );
        sink.clear_inflight("req-active-1");
        assert!(!usage.live.has_local_inflight());
        usage.log_stream.flush_pending().await;

        let term_ev = tokio::time::timeout(Duration::from_secs(2), sub.rx.recv())
            .await
            .expect("live_recent SSE")
            .expect("rx ok");
        let last_cursor = match term_ev {
            BroadcastItem::Event(ev) => {
                assert_eq!(ev.event.request_id, "req-active-1");
                assert!(!ev.event.in_flight);
                ev.cursor
            }
            other => panic!("expected terminal Event, got {other:?}"),
        };

        // 3. Subscriber disconnects; within ring_max_age_ms grace window, events MUST still be
        //    captured so `?after=` reconnect replays with zero gap.
        drop(sub);
        assert_eq!(usage.log_stream.subscriber_count(), 0);
        sink.record_live_recent(&make_row("req-grace-1"), now_ms() as u64);
        usage.log_stream.flush_pending().await;

        let resumed = usage
            .log_stream
            .subscribe(Some(&last_cursor), now_ms())
            .expect("resume within grace window");
        assert!(
            resumed
                .replay
                .iter()
                .any(|ev| ev.event.request_id == "req-grace-1"),
            "event emitted during reconnect grace window must replay cleanly on ?after= resume"
        );
    }

    #[tokio::test]
    async fn r9_p1_idle_grace_expiry_does_not_shadow_fresh_gateway_inflight_or_pollute_sessions() {
        use gateway_store::LogSink as _;

        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: None,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        // Short configurable grace period (80 ms) to deterministically cross the idle boundary.
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                ring_max_age_ms: 80,
                batch_window: Duration::from_millis(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let sink = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool),
            None,
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );
        let logs_for_inflight = Arc::clone(&sink);
        usage
            .live
            .gateway_inflight
            .get_or_init(|| Box::new(move || logs_for_inflight.panel_inflight()));
        let live_weak = Arc::downgrade(&usage.live);
        sink.panel_recent.get_or_init(|| {
            Box::new(move |id, summary, at| {
                if let Some(live) = live_weak.upgrade() {
                    live.finish(id, Some(summary), at as i64);
                }
            })
        });
        let _bridge = attach_usage_log_bridge(&sink, cache, None, Arc::clone(&usage));

        let t0 = now_ms();
        // 1. Active subscriber connects, in-flight request starts in `routing` with old session.
        let sub = usage.log_stream.subscribe(None, t0).expect("subscribe");
        sink.mark_inflight(
            "req-r9-p1-stale",
            &gateway_store::InflightMeta {
                request_id: "req-r9-p1-stale".into(),
                started_at_ms: t0 as u64,
                phase: "routing".into(),
                model: "claude-sonnet-4-6".into(),
                session_id: Some("in-01".into()),
                outbound_session_id: Some("out-old".into()),
                vm_id: None,
                ..Default::default()
            },
        );

        // 2. Disconnect the sole subscriber and wait past the 80 ms grace period.
        drop(sub);
        tokio::time::sleep(Duration::from_millis(110)).await;

        // 3. Same request updates phase -> streaming, vm_id -> newvm, outbound_session_id -> out-02.
        sink.mark_inflight(
            "req-r9-p1-stale",
            &gateway_store::InflightMeta {
                request_id: "req-r9-p1-stale".into(),
                started_at_ms: t0 as u64,
                phase: "streaming".into(),
                model: "claude-sonnet-4-6".into(),
                session_id: Some("in-01".into()),
                outbound_session_id: Some("out-02".into()),
                vm_id: Some("newvm".into()),
                ..Default::default()
            },
        );

        let t1 = now_ms();
        // Path A: pure list read must return the fresh gateway state, never stale routing/null/out-old.
        let listed = usage.live.list_live_and_recent(50, false, t1);
        let row = listed
            .iter()
            .find(|v| v.get("request_id") == Some(&serde_json::json!("req-r9-p1-stale")))
            .expect("req-r9-p1-stale present in live list");
        assert_eq!(
            row.get("phase").and_then(Value::as_str),
            Some("streaming"),
            "pure list read must see updated phase 'streaming', got {row}"
        );
        assert_eq!(
            row.get("vm_id").and_then(Value::as_str),
            Some("newvm"),
            "pure list read must see updated vm_id 'newvm', got {row}"
        );
        assert_eq!(
            row.get("outbound_session_id").and_then(Value::as_str),
            Some("out-02"),
            "pure list read must see updated outbound_session_id 'out-02' (stale 'out-old' must not pollute sessions), got {row}"
        );

        // Path B: filtering by `vm_id=newvm` must match immediately.
        let mut fl = serde_json::Map::new();
        fl.insert("vm_id".into(), serde_json::json!("newvm"));
        let owner_keys = std::collections::HashSet::new();
        assert!(
            vm2_panel::live_logs::match_and_normalize(row, &fl, &[], t1, &owner_keys).is_some(),
            "vm_id=newvm filter must match updated in-flight entry"
        );

        // Path C: first cursorless handshake after idle sees fresh snapshot and no stale out-old.
        let _sub2 = usage.log_stream.subscribe(None, t1).expect("handshake");
        let after_handshake = usage.live.list_live_and_recent(50, false, now_ms());
        let row2 = after_handshake
            .iter()
            .find(|v| v.get("request_id") == Some(&serde_json::json!("req-r9-p1-stale")))
            .expect("req-r9-p1-stale present after handshake");
        assert_eq!(row2.get("vm_id").and_then(Value::as_str), Some("newvm"));
        assert_eq!(
            row2.get("outbound_session_id").and_then(Value::as_str),
            Some("out-02")
        );
    }

    #[tokio::test]
    async fn r9_p2_1_concurrent_first_subscribe_and_mark_inflight_barrier_never_misses_both() {
        use gateway_store::LogSink as _;
        use std::sync::Barrier;

        let pool = gateway_store::build_pg_pool("postgres://localhost/unused", 1).expect("pool");
        let cache = Arc::new(
            GatewayCache::connect(GatewayCacheConfig {
                redis_url: None,
                ..GatewayCacheConfig::default()
            })
            .await,
        );
        let store = vm2_store::Store::new(
            vm2_store::pool::Db::from_pool(pool.clone()),
            Arc::new(vm2_store::time::SystemClock),
            vm2_store::config::CacheConfig {
                disabled: true,
                ..vm2_store::config::CacheConfig::from_env()
            },
            vm2_store::secure::SecretBox::new(None),
        );
        let usage = Arc::new(UsageDeps::with_stream_config(
            store,
            UsageLogStreamConfig {
                batch_window: Duration::from_millis(10),
                ..UsageLogStreamConfig::default()
            },
        ));
        let sink = GatewayLogSink::new_with_cache(
            gateway_store::StoreDatabase::Postgres(pool),
            None,
            gateway_store::LogSinkConfig {
                auto_spawn_worker: false,
                ..gateway_store::LogSinkConfig::default()
            },
        );
        let logs_for_inflight = Arc::clone(&sink);
        usage
            .live
            .gateway_inflight
            .get_or_init(|| Box::new(move || logs_for_inflight.panel_inflight()));
        let live_weak = Arc::downgrade(&usage.live);
        sink.panel_recent.get_or_init(|| {
            Box::new(move |id, summary, at| {
                if let Some(live) = live_weak.upgrade() {
                    live.finish(id, Some(summary), at as i64);
                }
            })
        });
        let _bridge = attach_usage_log_bridge(&sink, cache, None, Arc::clone(&usage));

        // Deterministic barrier probe placed inside `has_lifecycle_interest(Inflight)`:
        // pauses producer right after the bridge's gate returns false, lets the first subscriber
        // handshake + take its initial snapshot, then releases the producer.
        let entered_gate = Arc::new(Barrier::new(2));
        let release_producer = Arc::new(Barrier::new(2));
        let fired = Arc::new(AtomicBool::new(false));
        {
            let b_enter = Arc::clone(&entered_gate);
            let b_release = Arc::clone(&release_producer);
            let fired_flag = Arc::clone(&fired);
            sink.attach_lifecycle_observer_with_gate(
                Arc::new(move |kind| {
                    if kind == LifecycleEventKind::Inflight
                        && !fired_flag.swap(true, Ordering::AcqRel)
                    {
                        b_enter.wait();
                        b_release.wait();
                    }
                    false
                }),
                Arc::new(|_| {}),
            );
        }

        let sink_prod = Arc::clone(&sink);
        let t0 = now_ms();
        let prod_handle = std::thread::spawn(move || {
            sink_prod.mark_inflight(
                "req-r9-p2-1-barrier",
                &gateway_store::InflightMeta {
                    request_id: "req-r9-p2-1-barrier".into(),
                    started_at_ms: t0 as u64,
                    phase: "routing".into(),
                    model: "claude-sonnet-4-6".into(),
                    ..Default::default()
                },
            );
        });

        // Wait until producer enters `has_lifecycle_interest(Inflight)`.
        entered_gate.wait();

        // First subscriber handshakes and immediately snapshots live in-flight entries.
        let mut sub = usage
            .log_stream
            .subscribe(None, now_ms())
            .expect("first subscribe");
        let snapshot_rows = usage.live.list_live_and_recent(50, false, now_ms());
        let snapshot_saw = snapshot_rows
            .iter()
            .any(|v| v.get("request_id") == Some(&serde_json::json!("req-r9-p2-1-barrier")));

        // Release producer and wait for mark_inflight + hub flush.
        release_producer.wait();
        prod_handle.join().expect("producer thread join");
        usage.log_stream.flush_pending().await;

        let mut sse_saw = false;
        while let Ok(item) = sub.rx.try_recv() {
            if let BroadcastItem::Event(ev) = item {
                if ev.event.request_id == "req-r9-p2-1-barrier" && ev.event.in_flight {
                    sse_saw = true;
                }
            }
        }

        assert!(
            snapshot_saw || sse_saw,
            "first subscriber MUST observe req-r9-p2-1-barrier in either initial snapshot or SSE stream (snapshot_saw={snapshot_saw}, sse_saw={sse_saw})"
        );
    }
}
