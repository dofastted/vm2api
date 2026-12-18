use super::lua::{acquire_slot_script, check_and_incr_rpm_script, release_slot_script};
use super::{GatewayAuthStore, current_time_ms};
use crate::cache::GatewayCache;
use crate::error::StoreError;
use crate::models::{ConcurrencyPermit, RpmChargeBackend, RpmCheckResult, RpmReservation};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const CONC_SLOT_PREFIX: &str = "conc:slot:";
const CONC_ACTIVE_INDEX_KEY: &str = "conc:active:scopes";
const RPM_KEY_PREFIX: &str = "rpm:";
const MAX_LOCAL_RPM_ENTRIES: usize = 16_384;

struct ScopeSlotGuard(Option<Box<dyn FnOnce() + Send>>);

impl ScopeSlotGuard {
    fn new(cb: Box<dyn FnOnce() + Send>) -> Self {
        Self(Some(cb))
    }

    fn take(mut self) -> Option<Box<dyn FnOnce() + Send>> {
        self.0.take()
    }
}

impl Drop for ScopeSlotGuard {
    fn drop(&mut self) {
        if let Some(cb) = self.0.take() {
            cb();
        }
    }
}

struct PendingRedisSlotGuard {
    armed: bool,
    cache: Arc<GatewayCache>,
    conn: redis::aio::ConnectionManager,
    slot_key: String,
    active_key: String,
    token: String,
    scope: String,
    rt: Option<tokio::runtime::Handle>,
}

impl PendingRedisSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRedisSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(rt) = self.rt.take() else {
            return;
        };
        let cache = Arc::clone(&self.cache);
        let mut conn = self.conn.clone();
        let slot_key = std::mem::take(&mut self.slot_key);
        let active_key = std::mem::take(&mut self.active_key);
        let token = std::mem::take(&mut self.token);
        let scope = std::mem::take(&mut self.scope);
        rt.spawn(async move {
            let script = release_slot_script();
            let _: Option<i32> = cache
                .state_redis_op(async {
                    script
                        .key(&slot_key)
                        .key(&active_key)
                        .arg(&token)
                        .arg(&scope)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
        });
    }
}

impl GatewayAuthStore {
    pub fn active_local_concurrency(&self, key_id: &str) -> usize {
        self.count_local_scope_slots(&format!("key:{key_id}"))
            .max(self.count_local_scope_slots(key_id))
    }

    fn count_local_scope_slots(&self, scope: &str) -> usize {
        let now = Instant::now();
        if let Some(mut entry) = self.local_slots.get_mut(scope) {
            entry.retain(|_, exp| *exp > now);
            entry.len()
        } else {
            0
        }
    }

    async fn count_scope_slots(&self, scope: &str) -> usize {
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let res: Option<i64> = self
                .cache
                .state_redis_op(async {
                    let now_pair: (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await?;
                    let cutoff = now_pair.0.saturating_sub(self.slot_ttl_sec as i64);
                    let _: i64 = redis::cmd("ZREMRANGEBYSCORE")
                        .arg(&slot_key)
                        .arg("-inf")
                        .arg(cutoff)
                        .query_async(&mut conn)
                        .await?;
                    redis::cmd("ZCARD")
                        .arg(&slot_key)
                        .query_async(&mut conn)
                        .await
                })
                .await;
            if let Some(c) = res {
                return c.max(0) as usize;
            }
        }
        self.count_local_scope_slots(scope)
    }

    async fn acquire_scope_slot(
        &self,
        scope: &str,
        token: &str,
        max: u32,
    ) -> Result<Box<dyn FnOnce() + Send>, ()> {
        if let Some(mut conn) = self.cache.state_redis_connection() {
            let slot_key = self
                .cache
                .redis_key(&format!("{}{}", CONC_SLOT_PREFIX, scope));
            let active_key = self.cache.redis_key(CONC_ACTIVE_INDEX_KEY);
            let script = acquire_slot_script();
            let mut pending_guard = PendingRedisSlotGuard {
                armed: true,
                cache: Arc::clone(&self.cache),
                conn: conn.clone(),
                slot_key: slot_key.clone(),
                active_key: active_key.clone(),
                token: token.to_string(),
                scope: scope.to_string(),
                rt: tokio::runtime::Handle::try_current().ok(),
            };
            let res: Option<i32> = self
                .cache
                .state_redis_op(async {
                    script
                        .key(&slot_key)
                        .key(&active_key)
                        .arg(self.slot_ttl_sec.to_string())
                        .arg(max.to_string())
                        .arg(token)
                        .arg(scope)
                        .invoke_async(&mut conn)
                        .await
                })
                .await;
            match res {
                Some(1) => {
                    pending_guard.disarm();
                    let release_cache = Arc::clone(&self.cache);
                    let release_conn = conn.clone();
                    let release_token = token.to_string();
                    let release_scope = scope.to_string();
                    let release_slot_key = slot_key.clone();
                    let release_active_key = active_key.clone();
                    let handle = tokio::runtime::Handle::try_current().ok();
                    let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
                        if let Some(rt) = handle {
                            rt.spawn(async move {
                                let mut c = release_conn;
                                let script = release_slot_script();
                                let _: Option<i32> = release_cache
                                    .state_redis_op(async {
                                        script
                                            .key(&release_slot_key)
                                            .key(&release_active_key)
                                            .arg(&release_token)
                                            .arg(&release_scope)
                                            .invoke_async(&mut c)
                                            .await
                                    })
                                    .await;
                            });
                        }
                    });
                    return Ok(on_drop);
                }
                Some(_) => {
                    pending_guard.disarm();
                    return Err(());
                }
                None => {
                    // `pending_guard` stays armed on drop in case Redis committed before timeout/circuit trip.
                    // Fail-open to local concurrency tracker if Redis timed out / tripped circuit.
                }
            }
        }

        let now = Instant::now();
        let expires = now + Duration::from_secs(self.slot_ttl_sec);
        let mut entry = self.local_slots.entry(scope.to_string()).or_default();
        entry.retain(|_, exp| *exp > now);
        if entry.len() >= max as usize {
            return Err(());
        }
        entry.insert(token.to_string(), expires);
        drop(entry);

        let slots = Arc::clone(&self.local_slots);
        let drop_scope = scope.to_string();
        let drop_token = token.to_string();
        let on_drop: Box<dyn FnOnce() + Send> = Box::new(move || {
            let mut remove_scope = false;
            if let Some(mut map) = slots.get_mut(&drop_scope) {
                map.remove(&drop_token);
                if map.is_empty() {
                    remove_scope = true;
                }
            }
            if remove_scope {
                slots.remove_if(&drop_scope, |_, m| m.is_empty());
            }
        });
        Ok(on_drop)
    }

    #[allow(clippy::type_complexity)]
    pub(super) async fn acquire_key_and_user_concurrency_inner(
        &self,
        key_id: &str,
        key_max: u32,
        user_id: Option<&str>,
        user_max: u32,
        #[cfg(test)] pause_before_user: Option<(&tokio::sync::Notify, &tokio::sync::Notify)>,
    ) -> Result<ConcurrencyPermit, StoreError> {
        let seq = self.slot_seq.fetch_add(1, Ordering::Relaxed);
        let token = format!("{}:{}:{seq}", std::process::id(), current_time_ms());

        let key_guard = if key_max > 0 {
            let scope = format!("key:{key_id}");
            match self.acquire_scope_slot(&scope, &token, key_max).await {
                Ok(cb) => Some(ScopeSlotGuard::new(cb)),
                Err(()) => {
                    return Err(StoreError::ConcurrencyLimitExceeded {
                        key_id: key_id.to_string(),
                        max: key_max,
                    });
                }
            }
        } else {
            None
        };

        #[cfg(test)]
        if let Some((entered, gate)) = pause_before_user {
            entered.notify_waiters();
            gate.notified().await;
        }

        let user_guard = if user_max > 0 {
            if let Some(uid) = user_id.map(str::trim).filter(|s| !s.is_empty()) {
                let scope = format!("user:{uid}");
                match self.acquire_scope_slot(&scope, &token, user_max).await {
                    Ok(cb) => Some(ScopeSlotGuard::new(cb)),
                    Err(()) => {
                        drop(key_guard);
                        return Err(StoreError::UserConcurrencyLimitExceeded {
                            user_id: uid.to_string(),
                            max: user_max,
                        });
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        let on_drop: Option<Box<dyn FnOnce() + Send>> = match (
            key_guard.and_then(ScopeSlotGuard::take),
            user_guard.and_then(ScopeSlotGuard::take),
        ) {
            (None, None) => None,
            (Some(k), None) => Some(k),
            (None, Some(u)) => Some(u),
            (Some(k), Some(u)) => Some(Box::new(move || {
                k();
                u();
            })),
        };
        Ok(ConcurrencyPermit::new(key_id, token, on_drop))
    }

    fn prune_local_rpm(&self, now_ms: u64) {
        if self.local_rpm.len() < MAX_LOCAL_RPM_ENTRIES {
            return;
        }
        self.local_rpm.retain(|_, (_, exp)| *exp > now_ms);
    }

    async fn rollback_redis_rpm_bucket(&self, key_id: &str, bucket: u64) -> bool {
        let Some(mut conn) = self.cache.state_redis_connection() else {
            return false;
        };
        let rkey = self
            .cache
            .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
        let rolled: Option<i64> = self
            .cache
            .state_redis_op(async {
                redis::Script::new(
                    "local v = tonumber(redis.call('GET', KEYS[1]) or '0') or 0; \
                     if v > 0 then return redis.call('DECR', KEYS[1]) end; \
                     return 0",
                )
                .key(&rkey)
                .invoke_async(&mut conn)
                .await
            })
            .await;
        rolled.is_some()
    }

    fn rollback_local_rpm_bucket(&self, key_id: &str, bucket: u64) {
        let local_key = format!("key:{key_id}:{bucket}");
        if let Some(mut entry) = self.local_rpm.get_mut(&local_key) {
            entry.0 = entry.0.saturating_sub(1);
        }
    }

    async fn redis_now_sec(&self) -> Option<u64> {
        let mut conn = self.cache.state_redis_connection()?;
        let sec: Option<i64> = self
            .cache
            .state_redis_op(async {
                let pair: (i64, i64) = redis::cmd("TIME").query_async(&mut conn).await?;
                Ok(pair.0)
            })
            .await;
        sec.filter(|&s| s > 0).map(|s| s as u64)
    }

    pub(super) async fn check_and_incr_rpm_impl(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        if limit == 0 || key_id.is_empty() {
            return Ok(RpmCheckResult::allowed_unlimited(now_ms));
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let reset_sec = (bucket + 1) * WIN_SEC;
                let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let script = check_and_incr_rpm_script();
                let res: Option<(i32, i64)> = self
                    .cache
                    .state_redis_op(async {
                        script
                            .key(&rkey)
                            .arg(limit as i64)
                            .arg((WIN_SEC * 2) as i64)
                            .invoke_async(&mut conn)
                            .await
                    })
                    .await;
                if let Some((allowed_flag, raw_count)) = res {
                    let count = raw_count.max(0) as u32;
                    if allowed_flag == 0 {
                        return Ok(RpmCheckResult {
                            allowed: false,
                            current: limit.max(count),
                            limit,
                            retry_after_sec,
                            reset_at_ms: reset_sec * 1_000,
                            reservation: None,
                        });
                    }
                    return Ok(RpmCheckResult {
                        allowed: true,
                        current: count,
                        limit,
                        retry_after_sec: 0,
                        reset_at_ms: reset_sec * 1_000,
                        reservation: Some(RpmReservation {
                            backend: RpmChargeBackend::Redis,
                            bucket,
                            reset_at_ms: reset_sec * 1_000,
                        }),
                    });
                }
            }
        }

        // Local fixed-window bucket fallback matching `ConcurrencyCache.checkAndIncrRpm`.
        let now_sec = now_ms / 1_000;
        let bucket = now_sec / WIN_SEC;
        let reset_sec = (bucket + 1) * WIN_SEC;
        let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
        let local_key = format!("key:{key_id}:{bucket}");
        self.prune_local_rpm(now_ms);
        let expires_at_ms = (reset_sec + WIN_SEC) * 1_000;
        let mut entry = self
            .local_rpm
            .entry(local_key)
            .or_insert((0, expires_at_ms));
        if entry.1 <= now_ms {
            *entry = (0, expires_at_ms);
        }
        if entry.0 >= limit {
            return Ok(RpmCheckResult {
                allowed: false,
                current: entry.0,
                limit,
                retry_after_sec,
                reset_at_ms: reset_sec * 1_000,
                reservation: None,
            });
        }
        entry.0 += 1;
        Ok(RpmCheckResult {
            allowed: true,
            current: entry.0,
            limit,
            retry_after_sec: 0,
            reset_at_ms: reset_sec * 1_000,
            reservation: Some(RpmReservation {
                backend: RpmChargeBackend::Local,
                bucket,
                reset_at_ms: reset_sec * 1_000,
            }),
        })
    }

    pub(super) async fn peek_rpm_count_impl(&self, key_id: &str, now_ms: u64) -> u32 {
        if key_id.is_empty() {
            return 0;
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let val: Option<Option<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("GET").arg(&rkey).query_async(&mut conn).await
                    })
                    .await;
                if let Some(raw_opt) = val {
                    return raw_opt
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        .max(0) as u32;
                }
            }
        }
        let bucket = (now_ms / 1_000) / WIN_SEC;
        let local_key = format!("key:{key_id}:{bucket}");
        self.local_rpm
            .get(&local_key)
            .filter(|e| e.1 > now_ms)
            .map(|e| e.0)
            .unwrap_or(0)
    }

    pub(super) async fn check_rpm_peek_impl(
        &self,
        key_id: &str,
        limit: u32,
        now_ms: u64,
    ) -> Result<RpmCheckResult, StoreError> {
        if limit == 0 || key_id.is_empty() {
            return Ok(RpmCheckResult::allowed_unlimited(now_ms));
        }
        const WIN_SEC: u64 = 60;
        if let Some(now_sec) = self.redis_now_sec().await {
            if let Some(mut conn) = self.cache.state_redis_connection() {
                let bucket = now_sec / WIN_SEC;
                let reset_sec = (bucket + 1) * WIN_SEC;
                let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
                let rkey = self
                    .cache
                    .redis_key(&format!("{RPM_KEY_PREFIX}key:{key_id}:{bucket}"));
                let val: Option<Option<String>> = self
                    .cache
                    .state_redis_op(async {
                        redis::cmd("GET").arg(&rkey).query_async(&mut conn).await
                    })
                    .await;
                if let Some(raw_opt) = val {
                    let count = raw_opt
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        .max(0) as u32;
                    if count >= limit {
                        return Ok(RpmCheckResult {
                            allowed: false,
                            current: count,
                            limit,
                            retry_after_sec,
                            reset_at_ms: reset_sec * 1_000,
                            reservation: None,
                        });
                    }
                    return Ok(RpmCheckResult {
                        allowed: true,
                        current: count,
                        limit,
                        retry_after_sec: 0,
                        reset_at_ms: reset_sec * 1_000,
                        reservation: None,
                    });
                }
            }
        }

        let now_sec = now_ms / 1_000;
        let bucket = now_sec / WIN_SEC;
        let reset_sec = (bucket + 1) * WIN_SEC;
        let retry_after_sec = reset_sec.saturating_sub(now_sec).max(1);
        let local_key = format!("key:{key_id}:{bucket}");
        let count = self
            .local_rpm
            .get(&local_key)
            .filter(|e| e.1 > now_ms)
            .map(|e| e.0)
            .unwrap_or(0);
        if count >= limit {
            return Ok(RpmCheckResult {
                allowed: false,
                current: count,
                limit,
                retry_after_sec,
                reset_at_ms: reset_sec * 1_000,
                reservation: None,
            });
        }
        Ok(RpmCheckResult {
            allowed: true,
            current: count,
            limit,
            retry_after_sec: 0,
            reset_at_ms: reset_sec * 1_000,
            reservation: None,
        })
    }

    pub(super) async fn rollback_rpm_impl(&self, key_id: &str, reset_at_ms: u64) {
        const WIN_SEC: u64 = 60;
        if key_id.is_empty() || reset_at_ms < WIN_SEC * 1_000 {
            return;
        }
        let bucket = (reset_at_ms / 1_000 / WIN_SEC).saturating_sub(1);
        if self.rollback_redis_rpm_bucket(key_id, bucket).await {
            return;
        }
        self.rollback_local_rpm_bucket(key_id, bucket);
    }

    pub(super) async fn rollback_rpm_reservation_impl(
        &self,
        key_id: &str,
        reservation: RpmReservation,
    ) {
        if key_id.is_empty() {
            return;
        }
        match reservation.backend {
            RpmChargeBackend::Redis => {
                let _ = self
                    .rollback_redis_rpm_bucket(key_id, reservation.bucket)
                    .await;
            }
            RpmChargeBackend::Local => {
                self.rollback_local_rpm_bucket(key_id, reservation.bucket);
            }
            RpmChargeBackend::None => {}
        }
    }

    pub(super) async fn active_concurrency_counts_impl(
        &self,
        key_id: &str,
        user_id: Option<&str>,
    ) -> (usize, usize) {
        let key_cnt = self.count_scope_slots(&format!("key:{key_id}")).await;
        let user_cnt = match user_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(uid) => self.count_scope_slots(&format!("user:{uid}")).await,
            None => 0,
        };
        (key_cnt, user_cnt)
    }
}
