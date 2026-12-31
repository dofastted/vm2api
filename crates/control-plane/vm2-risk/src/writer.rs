//! `RiskWriter`: every risk-table write goes through one of 16 serial lanes, chosen by the
//! subject (device id, fingerprint, session id), so writes to one subject are applied — in
//! PostgreSQL and then in the [`RiskIndex`] — strictly one after another and in submission
//! order (architecture.md §4.4). The SQL itself is vm2-store's: one statement, or one
//! transaction holding the per-subject advisory lock, so two processes (blue/green overlap) can
//! not lose an update either.
//!
//! After each commit the lane re-reads the touched rows and patches the index, then publishes
//! the table's cache prefix so a peer process reloads it.

use std::future::Future;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::sync::Arc;

use gateway_store::StoreError;
use gateway_store::vm2_risk_repo::js_compat::js_trim;
use gateway_store::vm2_risk_repo::policy_device_cooldowns::{
    CooldownRecord, MAX_ROWS as COOLDOWN_MAX_ROWS, UpstreamOutcome,
    ViolationInput as CooldownViolation, ViolationOutcome, WINDOW_MS,
};
use gateway_store::vm2_risk_repo::refusal_device_blocks::{DeviceBanRecord, TimedBlockInput};
use gateway_store::vm2_risk_repo::refusal_guards::{GuardRecord, RememberInput};
use gateway_store::vm2_risk_repo::refusal_session_blocks::{SessionBlockInput, SessionBlockRecord};
use gateway_store::vm2_risk_repo::{
    LOCAL_RISK_WRITE_REASON, RISK_BANS_DEVICE_PREFIX, RISK_BANS_SESSION_PREFIX,
    RISK_COOLDOWNS_PREFIX as STORE_RISK_COOLDOWNS_PREFIX, RISK_GUARDS_PREFIX, Vm2RiskStore,
};
use tokio::sync::{mpsc, oneshot};

use crate::index::{DeviceRow, GUARD_SELECT, RiskIndex};

pub const LANES: usize = 16;
/// Cache prefix the writer publishes after a cooldown write (Node never cached cooldowns, so no
/// Node process listens for it; a Rust peer reloads the table).
pub const RISK_COOLDOWNS_PREFIX: &str = STORE_RISK_COOLDOWNS_PREFIX;

pub type Result<T> = std::result::Result<T, StoreError>;
type Job = Box<dyn FnOnce(Arc<Ctx>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

/// What every lane job sees.
pub struct Ctx {
    pub store: Vm2RiskStore,
    pub index: Arc<RiskIndex>,
}

/// Cheap to clone; dropping the last clone stops the lanes after their queued jobs.
#[derive(Clone)]
pub struct RiskWriter {
    lanes: Arc<Vec<mpsc::UnboundedSender<Job>>>,
    ctx: Arc<Ctx>,
}

/// Lane of a subject (stable for the process).
pub fn lane_of(subject: &str) -> usize {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    subject.hash(&mut h);
    (h.finish() % LANES as u64) as usize
}

fn closed() -> StoreError {
    StoreError::Database("risk writer is closed".into())
}

fn trim(s: &str) -> &str {
    js_trim(s)
}

impl RiskWriter {
    /// Spawn the lanes on the current tokio runtime.
    pub fn start(store: Vm2RiskStore, index: Arc<RiskIndex>) -> RiskWriter {
        let ctx = Arc::new(Ctx { store, index });
        let mut lanes = Vec::with_capacity(LANES);
        for _ in 0..LANES {
            let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
            let c = ctx.clone();
            tokio::spawn(async move {
                while let Some(job) = rx.recv().await {
                    job(c.clone()).await;
                }
            });
            lanes.push(tx);
        }
        RiskWriter {
            lanes: Arc::new(lanes),
            ctx,
        }
    }

    pub fn index(&self) -> &Arc<RiskIndex> {
        &self.ctx.index
    }

    pub fn store(&self) -> &Vm2RiskStore {
        &self.ctx.store
    }

    /// Queue `f` on the subject's lane; resolves with its result.
    pub async fn run<T, F, Fut>(&self, subject: &str, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Ctx>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let job: Job = Box::new(move |c| {
            Box::pin(async move {
                let _ = tx.send(f(c).await);
            })
        });
        self.lanes[lane_of(subject)]
            .send(job)
            .map_err(|_| closed())?;
        rx.await.map_err(|_| closed())?
    }

    /// Queue without waiting (best-effort counters, like Node's ignored `hit()` errors).
    pub fn spawn<F, Fut>(&self, subject: &str, f: F)
    where
        F: FnOnce(Arc<Ctx>) -> Fut + Send + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let job: Job = Box::new(move |c| {
            Box::pin(async move {
                if let Err(e) = f(c).await {
                    tracing::warn!(error = %e, "risk writer: best-effort write failed");
                }
            })
        });
        let _ = self.lanes[lane_of(subject)].send(job);
    }

    /// Wait until every job queued so far on every lane has finished.
    pub async fn flush(&self) {
        let mut waits = Vec::with_capacity(LANES);
        for lane in self.lanes.iter() {
            let (tx, rx) = oneshot::channel::<()>();
            let job: Job = Box::new(move |_| {
                Box::pin(async move {
                    let _ = tx.send(());
                })
            });
            if lane.send(job).is_ok() {
                waits.push(rx);
            }
        }
        for w in waits {
            let _ = w.await;
        }
    }

    // ------------------------------------------------------------------ policy_device_cooldowns

    /// `PolicyDeviceCooldownsRepo.recordViolation(...)`.
    ///
    /// The transaction's answer is what Node's synchronous call returned; once it committed, the
    /// strike is real. A failure of the follow-up index sync (the re-read on another connection)
    /// therefore neither turns the answer into an error (the gate would report `reject` for a
    /// device whose cooldown is already running) nor leaves the index without it: the committed
    /// row the transaction returned is applied instead (SLOTRISK R5).
    pub async fn cooldown_record_violation(
        &self,
        input: CooldownViolation,
    ) -> Result<ViolationOutcome> {
        let id = trim(&input.device_id).to_string();
        self.run(&format!("device:{id}"), move |c| async move {
            let out = c
                .store
                .policy_device_cooldowns()
                .record_violation(&input)
                .await?;
            let window = input.window_ms.unwrap_or(WINDOW_MS);
            if let Err(e) = sync_cooldown(&c, &id, window).await {
                committed_cooldown(&c, &id, out.record.clone(), &e);
            }
            Ok(out)
        })
        .await
    }

    /// `PolicyDeviceCooldownsRepo.startUpstreamCooldown({ deviceId, fingerprint })` (a committed
    /// cooldown takes effect in memory even when the index sync fails, as above).
    pub async fn cooldown_start_upstream(
        &self,
        device_id: &str,
        fingerprint: Option<String>,
    ) -> Result<Option<UpstreamOutcome>> {
        let id = trim(device_id).to_string();
        self.run(&format!("device:{id}"), move |c| async move {
            let out = c
                .store
                .policy_device_cooldowns()
                .start_upstream_cooldown(&id, fingerprint.as_deref(), None)
                .await?;
            if let Err(e) = sync_cooldown(&c, &id, WINDOW_MS).await {
                let rec = out.as_ref().and_then(|o| o.record.clone());
                committed_cooldown(&c, &id, rec, &e);
            }
            Ok(out)
        })
        .await
    }

    /// `PolicyDeviceCooldownsRepo.hit(deviceId)` (queued, not awaited).
    pub fn cooldown_hit(&self, device_id: &str) {
        let id = trim(device_id).to_string();
        if id.is_empty() {
            return;
        }
        let now = self.ctx.store.now_iso();
        self.spawn(&format!("device:{id}"), move |c| async move {
            c.store.policy_device_cooldowns().hit_at(&id, now).await?;
            let raw = c.store.policy_device_cooldowns().get_raw(&id).await?;
            c.index.apply_cooldown(&id, raw);
            Ok(())
        });
    }

    pub async fn cooldown_remove(&self, device_id: &str) -> Result<bool> {
        let id = trim(device_id).to_string();
        self.run(&format!("device:{id}"), move |c| async move {
            let removed = c.store.policy_device_cooldowns().remove(&id).await?;
            c.index.apply_cooldown(&id, None);
            publish(&c, RISK_COOLDOWNS_PREFIX);
            Ok(removed)
        })
        .await
    }

    pub async fn cooldown_clear(&self) -> Result<u64> {
        self.flush().await;
        let n = self.ctx.store.policy_device_cooldowns().clear().await?;
        self.ctx.index.clear_cooldowns();
        publish(&self.ctx, RISK_COOLDOWNS_PREFIX);
        Ok(n)
    }

    // ------------------------------------------------------------------ refusal_device_blocks

    /// `RefusalDeviceBlocksRepo.block(...)`: timed ban on a raw device id. A committed ban takes
    /// effect in memory even when the index re-read fails (the row the transaction returned).
    pub async fn device_block(&self, input: TimedBlockInput) -> Result<Option<DeviceBanRecord>> {
        let id = trim(&input.device_id).to_string();
        self.run(&format!("device:{id}"), move |c| async move {
            let out = c.store.refusal_device_blocks().block(&input).await?;
            if let Err(e) = sync_device(&c, &id).await {
                if let Some(rec) = &out {
                    // A ban written by `block` is a legacy raw row (no subject columns); keep the
                    // index's raw `identity_value` / `subject_kind` when it already has the row.
                    let prev = c.index.device_row(&id);
                    c.index.apply_device(&id, Some(DeviceRow::from_record(rec, prev.as_ref())));
                }
                tracing::warn!(error = %e, device = %id, "risk writer: ban committed, index re-read failed; applied the committed row");
            }
            Ok(out)
        })
        .await
    }

    /// `RefusalDeviceBlocksRepo.hit(deviceId)` (queued, not awaited).
    pub fn device_hit(&self, device_id: &str) {
        let id = trim(device_id).to_string();
        if id.is_empty() {
            return;
        }
        let now = self.ctx.store.now_iso();
        self.spawn(&format!("device:{id}"), move |c| async move {
            c.store.refusal_device_blocks().hit_at(&id, now).await?;
            sync_device(&c, &id).await
        });
    }

    pub async fn device_remove(&self, device_id: &str) -> Result<bool> {
        let id = trim(device_id).to_string();
        self.run(&format!("device:{id}"), move |c| async move {
            let removed = c.store.refusal_device_blocks().remove(&id).await?;
            c.index.apply_device(&id, None);
            Ok(removed)
        })
        .await
    }

    pub async fn device_clear(&self) -> Result<u64> {
        self.flush().await;
        let n = self.ctx.store.refusal_device_blocks().clear().await?;
        self.ctx.index.clear_devices();
        Ok(n)
    }

    // ------------------------------------------------------------------ refusal_guards

    /// `RefusalGuardsRepo.remember(...)`. A committed fingerprint takes effect in memory even when
    /// the index re-read fails (the `RETURNING` row; its signature from the input).
    pub async fn guard_remember(&self, input: RememberInput) -> Result<Option<GuardRecord>> {
        let fp = trim(&input.fingerprint).to_string();
        self.run(&format!("guard:{fp}"), move |c| async move {
            let sig = crate::fingerprint::decode_signature(input.signature.as_deref());
            let out = c.store.refusal_guards().remember(&input).await?;
            if let Err(e) = sync_guard(&c, &fp).await {
                if let Some(rec) = &out {
                    let now = c.store.now_ms();
                    c.index.apply_guard(&fp, Some((rec.clone(), sig)), now);
                }
                tracing::warn!(error = %e, "risk writer: fingerprint committed, index re-read failed; applied the committed row");
            }
            Ok(out)
        })
        .await
    }

    /// `RefusalGuardsRepo.hit(fp)` (queued, not awaited).
    pub fn guard_hit(&self, fingerprint: &str) {
        let fp = trim(fingerprint).to_string();
        if fp.is_empty() {
            return;
        }
        let now = self.ctx.store.now_iso();
        self.spawn(&format!("guard:{fp}"), move |c| async move {
            if let Some(rec) = c.store.refusal_guards().hit_at(&fp, now).await? {
                c.index.apply_guard_hit(&rec);
            }
            Ok(())
        });
    }

    /// `RefusalGuardsRepo.remove(fp)`.
    pub async fn guard_remove(&self, fingerprint: &str) -> Result<bool> {
        let fp = trim(fingerprint).to_string();
        self.run(&format!("guard:{fp}"), move |c| async move {
            let removed = c.store.refusal_guards().remove(&fp).await?;
            let now = c.store.now_ms();
            c.index.apply_guard(&fp, None, now);
            Ok(removed)
        })
        .await
    }

    pub async fn guard_clear(&self) -> Result<u64> {
        self.flush().await;
        let n = self.ctx.store.refusal_guards().clear().await?;
        self.ctx.index.clear_guards();
        Ok(n)
    }

    // ------------------------------------------------------------------ refusal_session_blocks

    pub async fn session_block(
        &self,
        input: SessionBlockInput,
    ) -> Result<Option<SessionBlockRecord>> {
        let id = trim(&input.session_id).to_string();
        self.run(&format!("session:{id}"), move |c| async move {
            let out = c.store.refusal_session_blocks().block(&input).await?;
            c.index.apply_session(&id, out.clone());
            Ok(out)
        })
        .await
    }

    pub fn session_hit(&self, session_id: &str) {
        let id = trim(session_id).to_string();
        if id.is_empty() {
            return;
        }
        self.spawn(&format!("session:{id}"), move |c| async move {
            let row = c.store.refusal_session_blocks().hit(&id).await?;
            c.index.apply_session(&id, row);
            Ok(())
        });
    }

    pub async fn session_remove(&self, session_id: &str) -> Result<bool> {
        let id = trim(session_id).to_string();
        self.run(&format!("session:{id}"), move |c| async move {
            let removed = c.store.refusal_session_blocks().remove(&id).await?;
            c.index.apply_session(&id, None);
            Ok(removed)
        })
        .await
    }

    pub async fn session_clear(&self) -> Result<u64> {
        self.flush().await;
        let n = self.ctx.store.refusal_session_blocks().clear().await?;
        self.ctx.index.clear_sessions();
        Ok(n)
    }

    /// Subscribe the index to invalidations from peer processes (NOTIFY): a risk prefix from a
    /// peer reloads that table. Local invalidations are ignored (the lane already patched it).
    pub fn listen_for_peers(&self) {
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        use std::time::Duration;
        const DEV: u8 = 1 << 0;
        const GUARD: u8 = 1 << 1;
        const SESS: u8 = 1 << 2;
        const COOL: u8 = 1 << 3;
        const ALL: u8 = DEV | GUARD | SESS | COOL;
        const RETRY_FIRST: Duration = Duration::from_secs(1);
        const RETRY_MAX: Duration = Duration::from_secs(5);

        struct RunningGuard {
            running: Arc<AtomicBool>,
            active: bool,
        }
        impl Drop for RunningGuard {
            fn drop(&mut self) {
                if self.active {
                    self.running.store(false, Ordering::Release);
                }
            }
        }

        let ctx_weak = Arc::downgrade(&self.ctx);
        let handle = tokio::runtime::Handle::try_current().ok();
        let pending = Arc::new(AtomicU8::new(0));
        let running = Arc::new(AtomicBool::new(false));
        self.ctx
            .store
            .cache()
            .register_listener(move |prefixes, origin| {
                if origin == Some(LOCAL_RISK_WRITE_REASON) {
                    return;
                }
                let Some(handle) = handle.clone() else { return };
                let all = origin != Some("remote_invalidation")
                    && origin != Some("self_record_violation");
                let hit = |p: &str| {
                    all || prefixes
                        .iter()
                        .any(|x| p.starts_with(x.as_str()) || x.starts_with(p))
                };
                let mut bits = 0u8;
                if hit(RISK_BANS_DEVICE_PREFIX) {
                    bits |= DEV;
                }
                if hit(RISK_GUARDS_PREFIX) {
                    bits |= GUARD;
                }
                if hit(RISK_BANS_SESSION_PREFIX) {
                    bits |= SESS;
                }
                if hit(RISK_COOLDOWNS_PREFIX) {
                    bits |= COOL;
                }
                if bits == 0 {
                    return;
                }
                pending.fetch_or(bits, Ordering::AcqRel);
                if running.swap(true, Ordering::AcqRel) {
                    return;
                }
                let ctx_weak = ctx_weak.clone();
                let pending = Arc::clone(&pending);
                let running = Arc::clone(&running);
                handle.spawn(async move {
                    let mut guard = RunningGuard {
                        running: Arc::clone(&running),
                        active: true,
                    };
                    let mut retry_delay = RETRY_FIRST;
                    loop {
                        let work = pending.swap(0, Ordering::AcqRel);
                        if work == 0 {
                            guard.active = false;
                            running.store(false, Ordering::Release);
                            if pending.load(Ordering::Acquire) != 0
                                && !running.swap(true, Ordering::AcqRel)
                            {
                                guard.active = true;
                                continue;
                            }
                            return;
                        }
                        let Some(c) = ctx_weak.upgrade() else {
                            return;
                        };
                        let mut failed_bits = 0u8;
                        let mut first_err = None;
                        if work == ALL {
                            if let Err(e) = c.index.load(&c.store).await {
                                failed_bits = ALL;
                                first_err = Some(e);
                                for which in [1u8, 2, 3] {
                                    let _ = match which {
                                        1 => c.index.reload_guards(&c.store).await,
                                        2 => c.index.reload_sessions(&c.store).await,
                                        _ => c.index.reload_cooldowns(&c.store).await,
                                    };
                                }
                            }
                        } else {
                            for (bit, which) in [(DEV, 0u8), (GUARD, 1), (SESS, 2), (COOL, 3)] {
                                if work & bit == 0 {
                                    continue;
                                }
                                let res = match which {
                                    0 => c.index.reload_devices(&c.store).await,
                                    1 => c.index.reload_guards(&c.store).await,
                                    2 => c.index.reload_sessions(&c.store).await,
                                    _ => c.index.reload_cooldowns(&c.store).await,
                                };
                                if let Err(e) = res {
                                    failed_bits |= bit;
                                    if first_err.is_none() {
                                        first_err = Some(e);
                                    }
                                }
                            }
                        }
                        drop(c);
                        if let Some(e) = first_err {
                            tracing::warn!(
                                error = %e,
                                failed_bits,
                                retry_delay_ms = retry_delay.as_millis() as u64,
                                "risk index: peer reload failed"
                            );
                            pending.fetch_or(failed_bits, Ordering::AcqRel);
                            tokio::time::sleep(retry_delay).await;
                            retry_delay = (retry_delay * 2).min(RETRY_MAX);
                        } else {
                            retry_delay = RETRY_FIRST;
                        }
                    }
                });
            });
    }
}

fn publish(c: &Ctx, prefix: &str) {
    c.store.notify_risk_prefixes(&[prefix]);
}

/// A cooldown write committed but [`sync_cooldown`] failed: apply the row the transaction
/// returned (`record` = the committed row, active or raw) so the cooldown blocks the device's
/// next request, and still tell peers (they reload from PG).
fn committed_cooldown(c: &Ctx, id: &str, record: Option<CooldownRecord>, err: &StoreError) {
    if let Some(rec) = record {
        c.index.apply_cooldown(id, Some(rec));
    }
    publish(c, RISK_COOLDOWNS_PREFIX);
    tracing::warn!(error = %err, device = %id, "risk writer: cooldown committed, index sync failed; applied the committed row");
}

async fn sync_cooldown(c: &Ctx, id: &str, window_ms: i64) -> Result<()> {
    let raw: Option<CooldownRecord> = c.store.policy_device_cooldowns().get_raw(id).await?;
    let now_iso = c.store.now_iso();
    c.index.prune_cooldowns(&now_iso, window_ms);
    c.index.apply_cooldown(id, raw);
    if c.index.cooldown_count() as i64 > COOLDOWN_MAX_ROWS + 64 {
        c.index.reload_cooldowns(&c.store).await?;
    }
    publish(c, RISK_COOLDOWNS_PREFIX);
    Ok(())
}

async fn sync_device(c: &Ctx, id: &str) -> Result<()> {
    let row = {
        let conn = c.store.get_conn().await?;
        conn.query_opt(
            "SELECT * FROM refusal_device_blocks WHERE device_id = $1",
            &[&id],
        )
        .await
        .map_err(|e| StoreError::Database(e.to_string()))?
        .as_ref()
        .map(DeviceRow::from_row)
    };
    c.index.apply_device(id, row);
    Ok(())
}

async fn sync_guard(c: &Ctx, fp: &str) -> Result<()> {
    let row = {
        let conn = c.store.get_conn().await?;
        conn.query_opt(&format!("{GUARD_SELECT} WHERE fingerprint = $1"), &[&fp])
            .await
            .map_err(|e| StoreError::Database(e.to_string()))?
    };
    let now = c.store.now_ms();
    let parsed = row.as_ref().map(|r| {
        let rec = GuardRecord {
            fingerprint: r.get("fingerprint"),
            model: r.get("model"),
            first_seen_at: r.get("first_seen_at"),
            last_seen_at: r.get("last_seen_at"),
            hit_count: r.get("hit_count"),
            source_request_id: r.get("source_request_id"),
            error_message: r.get("error_message"),
            preview: r.get("preview"),
            expires_at: r
                .get::<_, Option<String>>("expires_at")
                .filter(|e| !e.is_empty()),
            chunk_signatures: r
                .try_get::<_, Option<String>>("chunk_signatures")
                .ok()
                .flatten()
                .filter(|s| !s.is_empty()),
        };
        (
            rec,
            crate::fingerprint::decode_signature(r.get::<_, Option<&str>>("signature")),
        )
    });
    c.index.apply_guard(fp, parsed, now);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gateway_store::cache::{GatewayCache, GatewayCacheConfig};
    use gateway_store::db::{StoreDatabase, build_pg_pool};
    use gateway_store::traits::CacheInvalidator;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;

    fn test_pg_url() -> Option<String> {
        match std::env::var("VM2API_TEST_PG_URL")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            Some(url) => Some(url),
            None => {
                if std::env::var("CI").is_ok() {
                    panic!("VM2API_TEST_PG_URL is required when CI is set");
                }
                None
            }
        }
    }

    fn rewrite_pg_url(
        base_url: &str,
        schema: &str,
        relay_port: Option<u16>,
    ) -> (String, String, u16) {
        let (scheme, rest) = base_url.split_once("://").expect("pg url scheme");
        let (userinfo, host_and_path) = match rest.rsplit_once('@') {
            Some((u, h)) => (Some(u), h),
            None => (None, rest),
        };
        let (host_port, path_and_query) = host_and_path.split_once('/').expect("pg url host/path");
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (h.to_owned(), p.parse::<u16>().expect("pg url port")),
            None => (host_port.to_owned(), 5432),
        };
        let sep = if path_and_query.contains('?') {
            '&'
        } else {
            '?'
        };
        let auth = userinfo.map(|u| format!("{u}@")).unwrap_or_default();
        let (target_host_port, extra) = match relay_port {
            Some(p) => (format!("127.0.0.1:{p}"), "&sslmode=disable"),
            None => (host_port.to_owned(), ""),
        };
        let out = format!(
            "{scheme}://{auth}{target_host_port}/{path_and_query}{sep}options=-csearch_path%3D{schema}{extra}"
        );
        (out, host, port)
    }

    #[tokio::test]
    async fn v2_p6_stalled_peer_reload_times_out_abandons_conn_and_recovers_pending() {
        let Some(base_url) = test_pg_url() else {
            return;
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!(
            "t_risk_hang_{}_{}",
            std::process::id(),
            nanos % 1_000_000_000
        );
        let admin_pool = build_pg_pool(&base_url, 2).expect("build admin pool");
        {
            let admin = admin_pool.get().await.expect("connect admin");
            admin
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create schema");
        }
        let (schema_url, pg_host, pg_port) = rewrite_pg_url(&base_url, &schema, None);
        let schema_pool = build_pg_pool(&schema_url, 2).expect("build schema pool");
        {
            let c = schema_pool.get().await.expect("connect schema");
            c.batch_execute(
                r#"
                CREATE TABLE refusal_device_blocks (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    fingerprint TEXT,
                    reason TEXT,
                    subject_kind TEXT NOT NULL DEFAULT 'device',
                    identity_value TEXT,
                    session_id TEXT,
                    violations INTEGER NOT NULL DEFAULT 1,
                    expires_at TEXT
                );
                CREATE TABLE risk_device_aliases (
                    alias_key TEXT PRIMARY KEY,
                    device_key TEXT NOT NULL REFERENCES refusal_device_blocks (device_id) ON DELETE CASCADE
                );
                CREATE TABLE refusal_session_blocks (
                    session_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    account_id TEXT,
                    model TEXT,
                    preview TEXT,
                    reason TEXT
                );
                "#,
            )
            .await
            .expect("create tables");
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        let (relay_url, _, _) = rewrite_pg_url(&base_url, &schema, Some(relay_port));

        let stall_once = Arc::new(AtomicBool::new(true));
        let sess_queries = Arc::new(AtomicUsize::new(0));
        let stalled = Arc::new(Notify::new());
        let release_stalled = Arc::new(Notify::new());
        let relay_task = tokio::spawn({
            let stall_once = Arc::clone(&stall_once);
            let sess_queries = Arc::clone(&sess_queries);
            let stalled = Arc::clone(&stalled);
            let release_stalled = Arc::clone(&release_stalled);
            let target = (pg_host, pg_port);
            async move {
                while let Ok((mut client, _)) = listener.accept().await {
                    let stall_once = Arc::clone(&stall_once);
                    let sess_queries = Arc::clone(&sess_queries);
                    let stalled = Arc::clone(&stalled);
                    let release_stalled = Arc::clone(&release_stalled);
                    let target = target.clone();
                    tokio::spawn(async move {
                        let Ok(mut server) = TcpStream::connect(target).await else {
                            return;
                        };
                        let (mut cr, mut cw) = client.split();
                        let (mut sr, mut sw) = server.split();
                        let c2s = async {
                            let mut buf = [0u8; 8192];
                            while let Ok(n) = cr.read(&mut buf).await {
                                if n == 0 {
                                    break;
                                }
                                let chunk = &buf[..n];
                                if chunk
                                    .windows(b"refusal_session_blocks".len())
                                    .any(|w| w == b"refusal_session_blocks")
                                {
                                    sess_queries.fetch_add(1, Ordering::AcqRel);
                                    if stall_once.swap(false, Ordering::AcqRel) {
                                        stalled.notify_one();
                                        release_stalled.notified().await;
                                        break;
                                    }
                                }
                                if sw.write_all(chunk).await.is_err() {
                                    break;
                                }
                            }
                        };
                        let s2c = tokio::io::copy(&mut sr, &mut cw);
                        let _ = tokio::join!(c2s, s2c);
                    });
                }
            }
        });

        let relay_pool = build_pg_pool(&relay_url, 1).expect("build relay pool");
        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = Vm2RiskStore::new(
            StoreDatabase::Postgres(relay_pool.clone()),
            Arc::clone(&cache),
        );
        let index = Arc::new(RiskIndex::new());
        let writer = RiskWriter::start(store, Arc::clone(&index));
        writer.listen_for_peers();

        cache.invalidate_prefixes(
            &[RISK_BANS_SESSION_PREFIX.to_owned()],
            Some("remote_invalidation"),
        );
        tokio::time::timeout(Duration::from_secs(3), stalled.notified())
            .await
            .expect("first session reload did not stall on relay");

        {
            let c = schema_pool.get().await.expect("connect schema for insert");
            c.execute(
                "INSERT INTO refusal_session_blocks (session_id, first_seen_at, last_seen_at, hit_count, reason)
                 VALUES ('sess-after-stall', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'refusal')",
                &[],
            )
            .await
            .expect("insert session block");
            c.execute(
                "INSERT INTO refusal_device_blocks (device_id, first_seen_at, last_seen_at, hit_count, subject_kind, violations, expires_at)
                 VALUES ('dev-after-stall', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'device', 1, '2099-01-01T00:00:00.000Z')",
                &[],
            )
            .await
            .expect("insert device block");
        }

        cache.invalidate_prefixes(
            &[RISK_BANS_DEVICE_PREFIX.to_owned()],
            Some("remote_invalidation"),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let recovered = loop {
            if index.session_count() == 1 && index.device_row("dev-after-stall").is_some() {
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        release_stalled.notify_waiters();
        relay_task.abort();
        drop(writer);
        drop(cache);
        relay_pool.close();
        schema_pool.close();
        if let Ok(admin) = admin_pool.get().await {
            let _ = admin
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
        admin_pool.close();

        assert!(
            recovered,
            "peer reload must time out stalled PG query, abandon bad conn, preserve failed pending bit, and load both sess-after-stall (session_count={}) and dev-after-stall (device_present={})",
            index.session_count(),
            index.device_row("dev-after-stall").is_some(),
        );
        assert_eq!(
            sess_queries.load(Ordering::Acquire),
            2,
            "session reload should retry once after backoff, not tight-loop"
        );
    }

    #[tokio::test]
    async fn v2_p6_failing_device_reload_does_not_starve_session_reload_and_retries_device() {
        let Some(base_url) = test_pg_url() else {
            return;
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!(
            "t_risk_iso_{}_{}",
            std::process::id(),
            nanos % 1_000_000_000
        );
        let admin_pool = build_pg_pool(&base_url, 2).expect("build admin pool");
        {
            let admin = admin_pool.get().await.expect("connect admin");
            admin
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create schema");
        }
        let (schema_url, _, _) = rewrite_pg_url(&base_url, &schema, None);
        let schema_pool = build_pg_pool(&schema_url, 4).expect("build schema pool");
        {
            let c = schema_pool.get().await.expect("connect schema");
            c.batch_execute(
                r#"
                CREATE TABLE refusal_session_blocks (
                    session_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    account_id TEXT,
                    model TEXT,
                    preview TEXT,
                    reason TEXT
                );
                INSERT INTO refusal_session_blocks (session_id, first_seen_at, last_seen_at, hit_count, reason)
                VALUES ('sess-unblocked', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'refusal');
                "#,
            )
            .await
            .expect("create session table");
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = Vm2RiskStore::new(
            StoreDatabase::Postgres(schema_pool.clone()),
            Arc::clone(&cache),
        );
        let index = Arc::new(RiskIndex::new());
        let writer = RiskWriter::start(store, Arc::clone(&index));
        writer.listen_for_peers();

        cache.invalidate_prefixes(
            &[
                RISK_BANS_DEVICE_PREFIX.to_owned(),
                RISK_BANS_SESSION_PREFIX.to_owned(),
            ],
            Some("remote_invalidation"),
        );

        let sess_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let sess_loaded = loop {
            if index.session_count() == 1 {
                break true;
            }
            if tokio::time::Instant::now() >= sess_deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let mut dev_recovered = false;
        if sess_loaded {
            let c = schema_pool.get().await.expect("connect schema for device");
            c.batch_execute(
                r#"
                CREATE TABLE refusal_device_blocks (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    fingerprint TEXT,
                    reason TEXT,
                    subject_kind TEXT NOT NULL DEFAULT 'device',
                    identity_value TEXT,
                    session_id TEXT,
                    violations INTEGER NOT NULL DEFAULT 1,
                    expires_at TEXT
                );
                CREATE TABLE risk_device_aliases (
                    alias_key TEXT PRIMARY KEY,
                    device_key TEXT NOT NULL REFERENCES refusal_device_blocks (device_id) ON DELETE CASCADE
                );
                INSERT INTO refusal_device_blocks (device_id, first_seen_at, last_seen_at, hit_count, subject_kind, violations, expires_at)
                VALUES ('dev-recovered', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'device', 1, '2099-01-01T00:00:00.000Z');
                "#,
            )
            .await
            .expect("create device tables");

            let dev_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            dev_recovered = loop {
                if index.device_row("dev-recovered").is_some() {
                    break true;
                }
                if tokio::time::Instant::now() >= dev_deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
        }

        drop(writer);
        drop(cache);
        schema_pool.close();
        if let Ok(admin) = admin_pool.get().await {
            let _ = admin
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
        admin_pool.close();

        assert!(
            sess_loaded,
            "failing refusal_device_blocks reload must not starve refusal_session_blocks reload"
        );
        assert!(
            dev_recovered,
            "DEV pending bit must remain armed and recover via backoff retry once table is healthy"
        );
    }

    #[tokio::test]
    async fn v2_p6_all_reload_failure_still_refreshes_healthy_tables_and_retries_load() {
        let Some(base_url) = test_pg_url() else {
            return;
        };
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let schema = format!(
            "t_risk_all_{}_{}",
            std::process::id(),
            nanos % 1_000_000_000
        );
        let admin_pool = build_pg_pool(&base_url, 2).expect("build admin pool");
        {
            let admin = admin_pool.get().await.expect("connect admin");
            admin
                .batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .expect("create schema");
        }
        let (schema_url, _, _) = rewrite_pg_url(&base_url, &schema, None);
        let schema_pool = build_pg_pool(&schema_url, 4).expect("build schema pool");
        {
            let c = schema_pool.get().await.expect("connect schema");
            c.batch_execute(
                r#"
                CREATE TABLE refusal_session_blocks (
                    session_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    account_id TEXT,
                    model TEXT,
                    preview TEXT,
                    reason TEXT
                );
                CREATE TABLE policy_device_cooldowns (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    cooldown_expires_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    strike_count BIGINT NOT NULL DEFAULT 0,
                    distinct_fingerprints TEXT,
                    last_category TEXT,
                    last_reason TEXT
                );
                CREATE TABLE refusal_guards (
                    fingerprint TEXT PRIMARY KEY,
                    model TEXT NOT NULL DEFAULT '',
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    error_message TEXT,
                    preview TEXT,
                    expires_at TEXT,
                    signature TEXT
                );
                INSERT INTO refusal_session_blocks (session_id, first_seen_at, last_seen_at, hit_count, reason)
                VALUES ('sess-all-unblocked', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'refusal');
                "#,
            )
            .await
            .expect("create healthy tables");
        }

        let cache = Arc::new(GatewayCache::new(GatewayCacheConfig::default()));
        let store = Vm2RiskStore::new(
            StoreDatabase::Postgres(schema_pool.clone()),
            Arc::clone(&cache),
        );
        let index = Arc::new(RiskIndex::new());
        let writer = RiskWriter::start(store, Arc::clone(&index));
        writer.listen_for_peers();

        cache.invalidate_all_after_reconnect("pg_notify_reconnect");

        let sess_deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let sess_loaded = loop {
            if index.session_count() == 1 {
                break true;
            }
            if tokio::time::Instant::now() >= sess_deadline {
                break false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let loaded_before_fix = index.is_loaded();

        let mut all_recovered = false;
        if sess_loaded {
            let c = schema_pool.get().await.expect("connect schema for device");
            c.batch_execute(
                r#"
                CREATE TABLE refusal_device_blocks (
                    device_id TEXT PRIMARY KEY,
                    first_seen_at TEXT NOT NULL,
                    last_seen_at TEXT NOT NULL,
                    hit_count BIGINT NOT NULL DEFAULT 0,
                    source_request_id TEXT,
                    fingerprint TEXT,
                    reason TEXT,
                    subject_kind TEXT NOT NULL DEFAULT 'device',
                    identity_value TEXT,
                    session_id TEXT,
                    violations INTEGER NOT NULL DEFAULT 1,
                    expires_at TEXT
                );
                CREATE TABLE risk_device_aliases (
                    alias_key TEXT PRIMARY KEY,
                    device_key TEXT NOT NULL REFERENCES refusal_device_blocks (device_id) ON DELETE CASCADE
                );
                INSERT INTO refusal_device_blocks (device_id, first_seen_at, last_seen_at, hit_count, subject_kind, violations, expires_at)
                VALUES ('dev-all-recovered', '2026-12-31T00:00:00.000Z', '2026-12-31T00:00:00.000Z', 1, 'device', 1, '2099-01-01T00:00:00.000Z');
                "#,
            )
            .await
            .expect("create device tables");

            let all_deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            all_recovered = loop {
                if index.is_loaded() && index.device_row("dev-all-recovered").is_some() {
                    break true;
                }
                if tokio::time::Instant::now() >= all_deadline {
                    break false;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
        }

        drop(writer);
        drop(cache);
        schema_pool.close();
        if let Ok(admin) = admin_pool.get().await {
            let _ = admin
                .batch_execute(&format!("DROP SCHEMA IF EXISTS \"{schema}\" CASCADE"))
                .await;
        }
        admin_pool.close();

        assert!(
            sess_loaded,
            "work == ALL failure in load() must still refresh healthy tables in the same round"
        );
        assert!(
            !loaded_before_fix,
            "index.is_loaded() must stay false while load() is failing"
        );
        assert!(
            all_recovered,
            "ALL pending bits must remain armed and complete load() once healthy"
        );
    }
}
