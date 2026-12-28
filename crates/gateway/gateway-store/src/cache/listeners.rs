use super::{GatewayCache, PG_NOTIFY_CHANNEL};
use crate::db::{PgMakeTlsConnect, PgPoolOptions, parse_pg_connection};
use redis::{AsyncConnectionConfig, FromRedisValue, IntoConnectionInfo, ProtocolVersion, PushKind};
use std::sync::Arc;
use std::time::Duration;

const LISTENER_BACKOFF_MIN_MS: u64 = 250;
const LISTENER_BACKOFF_MAX_MS: u64 = 30_000;
const LISTENER_HEARTBEAT_SECS: u64 = 30;

async fn sleep_or_shutdown(
    delay: Duration,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> bool {
    if *shutdown.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => *shutdown.borrow(),
        res = shutdown.changed() => {
            res.is_err() || *shutdown.borrow()
        }
    }
}

/// Spawn a dedicated auto-reconnecting PostgreSQL `LISTEN vm2api_cache_invalidate` background task.
///
/// Uses its own `tokio-postgres` connection with TCP keepalives, periodic `SELECT 1` heartbeat,
/// and exponential backoff (`250ms..=30s`). On reconnect after any drop, purges all local L1
/// prefixes so no invalidation missed during a partition can leave stale entries behind.
pub fn spawn_pg_notify_listener(
    database_url: String,
    cache: Arc<GatewayCache>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = LISTENER_BACKOFF_MIN_MS;
        let mut had_disconnect = false;

        loop {
            if *shutdown.borrow() {
                break;
            }

            let opts = PgPoolOptions {
                application_name: "vm2api-gateway-listen".to_string(),
                ..PgPoolOptions::default()
            };
            let parsed_pg = match parse_pg_connection(&database_url, &opts) {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!(error = %err, "pg notify listener invalid database_url");
                    break;
                }
            };
            let tls = match PgMakeTlsConnect::from_parsed(&parsed_pg) {
                Ok(t) => t,
                Err(err) => {
                    tracing::warn!(error = %err, "pg notify listener invalid TLS config");
                    break;
                }
            };

            let connect_res =
                tokio::time::timeout(opts.connect_timeout, parsed_pg.pg_config.connect(tls)).await;

            let (client, mut connection) = match connect_res {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    had_disconnect = true;
                    tracing::warn!(
                        error = %err,
                        backoff_ms,
                        "pg notify listener connect failed, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
                Err(_) => {
                    had_disconnect = true;
                    tracing::warn!(backoff_ms, "pg notify listener connect timed out, retrying");
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
            };

            let (notif_tx, mut notif_rx) =
                tokio::sync::mpsc::unbounded_channel::<tokio_postgres::Notification>();
            let conn_task = tokio::spawn(async move {
                while let Some(item) = std::future::poll_fn(|cx| connection.poll_message(cx)).await
                {
                    match item {
                        Ok(tokio_postgres::AsyncMessage::Notification(n)) => {
                            if notif_tx.send(n).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            tracing::debug!(error = %err, "pg notify connection closed");
                            break;
                        }
                    }
                }
            });

            let listen_sql = format!("LISTEN {PG_NOTIFY_CHANNEL}");
            let listen_res =
                tokio::time::timeout(Duration::from_secs(5), client.batch_execute(&listen_sql))
                    .await;
            if !matches!(listen_res, Ok(Ok(()))) {
                conn_task.abort();
                had_disconnect = true;
                tracing::warn!(backoff_ms, "pg notify LISTEN command failed, reconnecting");
                if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                continue;
            }

            backoff_ms = LISTENER_BACKOFF_MIN_MS;
            if std::mem::take(&mut had_disconnect) {
                cache.invalidate_all_after_reconnect("pg_notify_reconnect");
                cache.flush_all_pending_invalidations().await;
            }
            tracing::info!(channel = PG_NOTIFY_CHANNEL, "pg notify listener active");

            let mut heartbeat = tokio::time::interval(Duration::from_secs(LISTENER_HEARTBEAT_SECS));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            heartbeat.tick().await; // consume immediate first tick

            let mut should_exit = false;
            loop {
                tokio::select! {
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            should_exit = true;
                            break;
                        }
                    }
                    maybe_notif = notif_rx.recv() => {
                        match maybe_notif {
                            Some(notif) => {
                                if notif.channel() == PG_NOTIFY_CHANNEL {
                                    let began = std::time::Instant::now();
                                    cache.apply_remote_invalidation(notif.payload());
                                    tracing::debug!(target: "diag::notify", us = began.elapsed().as_micros() as u64,
                                        queued = notif_rx.len(), from = notif.process_id(),
                                        risk = notif.payload().contains("\"risk:"));
                                }
                            }
                            None => {
                                // Underlying connection task exited.
                                break;
                            }
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping = tokio::time::timeout(
                            Duration::from_secs(5),
                            client.simple_query("SELECT 1"),
                        ).await;
                        if !matches!(ping, Ok(Ok(_))) {
                            tracing::warn!("pg notify heartbeat failed, reconnecting");
                            break;
                        }
                    }
                }
            }

            conn_task.abort();
            if should_exit {
                break;
            }

            had_disconnect = true;
            if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                break;
            }
            backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
        }
    })
}

fn extract_push_message_payload(data: &[redis::Value]) -> Option<String> {
    // RESP3 PubSub PushKind::Message carries [channel, payload] (or [pattern, channel, payload]).
    let val = data.last()?;
    String::from_redis_value(val).ok()
}

/// Spawn a dedicated auto-reconnecting Redis Pub/Sub subscriber on `{key_prefix}invalidation`
/// (RESP3 push channel, zero polling). Reconnects with exponential backoff (`250ms..=30s`) and
/// purges all L1 prefixes after reconnection.
pub fn spawn_redis_invalidation_subscriber(
    redis_url: String,
    cache: Arc<GatewayCache>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = LISTENER_BACKOFF_MIN_MS;
        let mut had_disconnect = false;
        let channel = cache.invalidation_channel();

        loop {
            if *shutdown.borrow() {
                break;
            }

            let mut conn_info = match redis_url.as_str().into_connection_info() {
                Ok(info) => info,
                Err(err) => {
                    tracing::warn!(error = %err, "redis pubsub invalid redis_url");
                    break;
                }
            };
            conn_info.redis.protocol = ProtocolVersion::RESP3;

            let client = match redis::Client::open(conn_info) {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(error = %err, "redis pubsub client init failed");
                    break;
                }
            };

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let cfg = AsyncConnectionConfig::new()
                .set_connection_timeout(cache.connect_timeout())
                .set_response_timeout(cache.command_timeout())
                .set_push_sender(tx);

            let conn_res = tokio::time::timeout(
                cache.connect_timeout(),
                client.get_multiplexed_async_connection_with_config(&cfg),
            )
            .await;

            let mut conn = match conn_res {
                Ok(Ok(c)) => c,
                Ok(Err(err)) => {
                    had_disconnect = true;
                    tracing::warn!(
                        error = %err,
                        backoff_ms,
                        "redis pubsub connect failed, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
                Err(_) => {
                    had_disconnect = true;
                    tracing::warn!(backoff_ms, "redis pubsub connect timed out, retrying");
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
            };

            let sub_res =
                tokio::time::timeout(cache.command_timeout(), conn.subscribe(&channel)).await;
            if !matches!(sub_res, Ok(Ok(()))) {
                had_disconnect = true;
                tracing::warn!(channel = %channel, backoff_ms, "redis pubsub subscribe failed, retrying");
                if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                continue;
            }

            backoff_ms = LISTENER_BACKOFF_MIN_MS;
            if std::mem::take(&mut had_disconnect) {
                cache.invalidate_all_after_reconnect("redis_pubsub_reconnect");
                cache.flush_all_pending_invalidations().await;
            }
            tracing::info!(channel = %channel, "redis invalidation subscriber active");

            let mut heartbeat = tokio::time::interval(Duration::from_secs(LISTENER_HEARTBEAT_SECS));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            heartbeat.tick().await;

            let mut should_exit = false;
            loop {
                tokio::select! {
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            should_exit = true;
                            break;
                        }
                    }
                    maybe_push = rx.recv() => {
                        match maybe_push {
                            Some(push) => match push.kind {
                                PushKind::Message => {
                                    if let Some(payload) = extract_push_message_payload(&push.data) {
                                        cache.apply_remote_invalidation(&payload);
                                    }
                                }
                                PushKind::Disconnection => {
                                    tracing::warn!("redis pubsub disconnected, reconnecting");
                                    break;
                                }
                                _ => {}
                            },
                            None => break,
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping: Result<Result<String, redis::RedisError>, _> =
                            tokio::time::timeout(
                                cache.command_timeout(),
                                redis::cmd("PING").query_async(&mut conn),
                            ).await;
                        if !matches!(ping, Ok(Ok(_))) {
                            tracing::warn!("redis pubsub heartbeat failed, reconnecting");
                            break;
                        }
                    }
                }
            }

            if should_exit {
                break;
            }

            had_disconnect = true;
            if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                break;
            }
            backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
        }
    })
}

async fn supervise_redis_role(
    cache: Arc<GatewayCache>,
    is_state: bool,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let role = if is_state { "state" } else { "cache" };
    let mut backoff_ms = 500u64;
    loop {
        if *shutdown.borrow() {
            break;
        }

        let slot = if is_state {
            let Some(slot) = cache.separate_state_slot() else {
                break;
            };
            slot
        } else {
            cache.cache_slot.clone()
        };
        let Some(url) = slot.configured_url() else {
            break;
        };

        // A metrics read or command may already have transitioned open -> half-open.
        // Keep probing until a successful operation actually confirms recovery.
        if slot.is_raw_connected() && !slot.recovery_pending() {
            backoff_ms = 500;
            if sleep_or_shutdown(Duration::from_secs(2), &mut shutdown).await {
                break;
            }
            continue;
        }

        let cooldown = if is_state {
            cache.state_circuit_remaining_cooldown()
        } else {
            cache.circuit_remaining_cooldown()
        };
        if let Some(wait) = cooldown {
            if sleep_or_shutdown(wait + Duration::from_millis(50), &mut shutdown).await {
                break;
            }
            if *shutdown.borrow() {
                break;
            }
        }

        let mut recovered = false;
        let raw_conn = if is_state {
            cache.raw_state_redis_connection()
        } else {
            cache.raw_redis_connection()
        };
        if let Some(mut conn) = raw_conn {
            let ping: Result<Result<String, redis::RedisError>, _> = tokio::time::timeout(
                cache.command_timeout(),
                redis::cmd("PING").query_async(&mut conn),
            )
            .await;
            if matches!(ping, Ok(Ok(_))) {
                if is_state {
                    cache.record_state_l2_success();
                } else {
                    cache.record_l2_success();
                }
                recovered = true;
            }
        }

        if !recovered {
            let conn_res = if is_state {
                cache.connect_state_redis(&url).await
            } else {
                cache.connect_redis(&url).await
            };
            match conn_res {
                Ok(()) => {
                    backoff_ms = 500;
                    tracing::info!(redis_role = role, "gateway-store redis reconnected");
                    continue;
                }
                Err(_) => {
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                }
            }
        } else {
            backoff_ms = 500;
        }
    }
}

/// Spawn a background Redis reconnect & circuit-breaker recovery supervisor covering both
/// the primary cache Redis and (when configured separately) the stateful `redis-state` instance.
///
/// - If initial startup failed to connect to Redis, periodically reconnects with backoff (`500ms..=30s`).
/// - If the fail-open circuit breaker tripped, waits for its cooldown, probes `PING` (or rebuilds
///   `ConnectionManager`), closes the circuit on recovery, and invalidates local L1 caches (for cache Redis).
pub fn spawn_redis_reconnect_supervisor(
    cache: Arc<GatewayCache>,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let cache_fut = supervise_redis_role(Arc::clone(&cache), false, shutdown.clone());
        let state_fut = supervise_redis_role(cache, true, shutdown);
        tokio::join!(cache_fut, state_fut);
    })
}

const USAGE_LOGS_PUSH_CHANNEL_CAP: usize = 512;
const USAGE_LOGS_PUSH_MAX_BYTES: usize = 4 * 1024 * 1024;
const USAGE_LOGS_PUSH_MAX_SINGLE_BYTES: usize = 512 * 1024;

fn approx_push_bytes(info: &redis::PushInfo) -> usize {
    fn val_bytes(v: &redis::Value) -> usize {
        match v {
            redis::Value::BulkString(b) => b.len() + 24,
            redis::Value::SimpleString(s) => s.len() + 24,
            redis::Value::Array(items) | redis::Value::Set(items) => {
                24 + items.iter().map(val_bytes).sum::<usize>()
            }
            redis::Value::Map(pairs) => {
                24 + pairs
                    .iter()
                    .map(|(k, v)| val_bytes(k) + val_bytes(v))
                    .sum::<usize>()
            }
            _ => 32,
        }
    }
    64 + info.data.iter().map(val_bytes).sum::<usize>()
}

/// Lifecycle and hint events emitted by the shared per-process Redis Pub/Sub subscriber for
/// `{key_prefix}usage_logs:committed`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedisUsageLogsEvent {
    /// Subscription is active on `{key_prefix}usage_logs:committed`. Fired *after* `SUBSCRIBE`
    /// succeeds so any concurrent hints are already buffered before ZSET backfill begins.
    Connected { reconnected: bool },
    /// Pub/Sub connection dropped or failed to establish.
    Disconnected,
    /// Bounded push queue or single-frame byte budget overflowed; continuity cannot be proven.
    Overflow,
    /// Batch of committed / live-recent request IDs published by some gateway instance.
    Hint {
        source: String,
        generation: Option<String>,
        seq: Option<u64>,
        ts_ms: i64,
        ids: Vec<String>,
        row_ids: Vec<String>,
        live_recent_only: bool,
        gap: bool,
    },
}

#[derive(serde::Deserialize)]
struct UsageLogsHintPayload {
    #[serde(default)]
    source: String,
    #[serde(default, rename = "gen")]
    generation: Option<String>,
    #[serde(default)]
    seq: Option<u64>,
    #[serde(default)]
    ts: i64,
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    row_ids: Vec<String>,
    #[serde(default)]
    live_recent_only: bool,
    #[serde(default)]
    gap: bool,
}

/// Spawn a dedicated auto-reconnecting Redis Pub/Sub subscriber on
/// `{key_prefix}usage_logs:committed` (RESP3 push channel, shared per process).
pub fn spawn_redis_usage_logs_subscriber(
    redis_url: String,
    cache: Arc<GatewayCache>,
    on_event: Arc<dyn Fn(RedisUsageLogsEvent) + Send + Sync>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut backoff_ms = LISTENER_BACKOFF_MIN_MS;
        let mut had_disconnect = false;
        let channel = cache.usage_logs_notify_channel();

        loop {
            if *shutdown.borrow() {
                break;
            }

            let mut conn_info = match redis_url.as_str().into_connection_info() {
                Ok(info) => info,
                Err(err) => {
                    tracing::warn!(error = %err, "redis usage_logs pubsub invalid redis_url");
                    break;
                }
            };
            conn_info.redis.protocol = ProtocolVersion::RESP3;

            let client = match redis::Client::open(conn_info) {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(error = %err, "redis usage_logs pubsub client init failed");
                    break;
                }
            };

            let (tx, mut rx) =
                tokio::sync::mpsc::channel::<(redis::PushInfo, usize)>(USAGE_LOGS_PUSH_CHANNEL_CAP);
            let queued_bytes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let overflow_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let overflow_notify = Arc::new(tokio::sync::Notify::new());
            let sender_bytes = Arc::clone(&queued_bytes);
            let sender_overflow = Arc::clone(&overflow_flag);
            let sender_notify = Arc::clone(&overflow_notify);
            let cfg = AsyncConnectionConfig::new()
                .set_connection_timeout(cache.connect_timeout())
                .set_response_timeout(cache.command_timeout())
                .set_push_sender(move |msg: redis::PushInfo| {
                    let bytes = approx_push_bytes(&msg);
                    if bytes > USAGE_LOGS_PUSH_MAX_SINGLE_BYTES {
                        sender_overflow.store(true, std::sync::atomic::Ordering::Release);
                        sender_notify.notify_one();
                        return Ok(());
                    }
                    let prev = sender_bytes.fetch_add(bytes, std::sync::atomic::Ordering::AcqRel);
                    if prev.saturating_add(bytes) > USAGE_LOGS_PUSH_MAX_BYTES {
                        sender_bytes.fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
                        sender_overflow.store(true, std::sync::atomic::Ordering::Release);
                        sender_notify.notify_one();
                        return Ok(());
                    }
                    match tx.try_send((msg, bytes)) {
                        Ok(()) => Ok(()),
                        Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                            sender_bytes.fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
                            sender_overflow.store(true, std::sync::atomic::Ordering::Release);
                            sender_notify.notify_one();
                            Ok(())
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                            sender_bytes.fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
                            Err(redis::aio::SendError)
                        }
                    }
                });

            let conn_res = tokio::time::timeout(
                cache.connect_timeout(),
                client.get_multiplexed_async_connection_with_config(&cfg),
            )
            .await;

            let mut conn = match conn_res {
                Ok(Ok(c)) => c,
                Ok(Err(err)) => {
                    if !had_disconnect {
                        on_event(RedisUsageLogsEvent::Disconnected);
                    }
                    had_disconnect = true;
                    tracing::warn!(
                        error = %err,
                        backoff_ms,
                        "redis usage_logs pubsub connect failed, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
                Err(_) => {
                    if !had_disconnect {
                        on_event(RedisUsageLogsEvent::Disconnected);
                    }
                    had_disconnect = true;
                    tracing::warn!(
                        backoff_ms,
                        "redis usage_logs pubsub connect timed out, retrying"
                    );
                    if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                    continue;
                }
            };

            let sub_res =
                tokio::time::timeout(cache.command_timeout(), conn.subscribe(&channel)).await;
            if !matches!(sub_res, Ok(Ok(()))) {
                if !had_disconnect {
                    on_event(RedisUsageLogsEvent::Disconnected);
                }
                had_disconnect = true;
                tracing::warn!(
                    channel = %channel,
                    backoff_ms,
                    "redis usage_logs pubsub subscribe failed, retrying"
                );
                if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                    break;
                }
                backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
                continue;
            }

            backoff_ms = LISTENER_BACKOFF_MIN_MS;
            let reconnected = std::mem::take(&mut had_disconnect);
            tracing::info!(
                channel = %channel,
                reconnected,
                "redis usage_logs subscriber active"
            );
            on_event(RedisUsageLogsEvent::Connected { reconnected });

            let mut heartbeat = tokio::time::interval(Duration::from_secs(LISTENER_HEARTBEAT_SECS));
            heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            heartbeat.tick().await;

            let mut should_exit = false;
            loop {
                if overflow_flag.swap(false, std::sync::atomic::Ordering::AcqRel) {
                    tracing::warn!("redis usage_logs pubsub push queue overflowed; resetting");
                    on_event(RedisUsageLogsEvent::Overflow);
                    break;
                }
                tokio::select! {
                    biased;
                    res = shutdown.changed() => {
                        if res.is_err() || *shutdown.borrow() {
                            should_exit = true;
                            break;
                        }
                    }
                    _ = overflow_notify.notified() => {
                        if overflow_flag.swap(false, std::sync::atomic::Ordering::AcqRel) {
                            tracing::warn!("redis usage_logs pubsub push queue overflowed; resetting");
                            on_event(RedisUsageLogsEvent::Overflow);
                            break;
                        }
                    }
                    maybe_push = rx.recv() => {
                        match maybe_push {
                            Some((push, bytes)) => {
                                queued_bytes.fetch_sub(bytes, std::sync::atomic::Ordering::AcqRel);
                                match push.kind {
                                    PushKind::Message => {
                                        if let Some(payload) = extract_push_message_payload(&push.data) {
                                            if let Ok(parsed) =
                                                serde_json::from_str::<UsageLogsHintPayload>(&payload)
                                            {
                                                if parsed.gap
                                                    || !parsed.ids.is_empty()
                                                    || !parsed.row_ids.is_empty()
                                                {
                                                    on_event(RedisUsageLogsEvent::Hint {
                                                        source: parsed.source,
                                                        generation: parsed.generation,
                                                        seq: parsed.seq,
                                                        ts_ms: parsed.ts,
                                                        ids: parsed.ids,
                                                        row_ids: parsed.row_ids,
                                                        live_recent_only: parsed.live_recent_only,
                                                        gap: parsed.gap,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    PushKind::Disconnection => {
                                        tracing::warn!("redis usage_logs pubsub disconnected, reconnecting");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                            None => break,
                        }
                    }
                    _ = heartbeat.tick() => {
                        let ping: Result<Result<String, redis::RedisError>, _> =
                            tokio::time::timeout(
                                cache.command_timeout(),
                                redis::cmd("PING").query_async(&mut conn),
                            )
                            .await;
                        if !matches!(ping, Ok(Ok(_))) {
                            tracing::warn!("redis usage_logs pubsub heartbeat failed, reconnecting");
                            break;
                        }
                    }
                }
            }

            if should_exit {
                break;
            }

            had_disconnect = true;
            on_event(RedisUsageLogsEvent::Disconnected);
            if sleep_or_shutdown(Duration::from_millis(backoff_ms), &mut shutdown).await {
                break;
            }
            backoff_ms = (backoff_ms * 2).min(LISTENER_BACKOFF_MAX_MS);
        }
    })
}
