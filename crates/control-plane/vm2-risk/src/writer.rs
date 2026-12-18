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
use gateway_store::vm2_risk_repo::refusal_device_blocks::{
    BanIdentity, DeviceBanRecord, TimedBlockInput, ViolationInput as BanViolation,
};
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

    /// `RefusalDeviceBlocksRepo.recordViolation(identity, ...)` (subject keys + aliases; not on the
    /// fork's request path). Serialised on the session / first device subject lane; vm2-store
    /// additionally holds one advisory lock for all such writes.
    pub async fn device_record_violation(
        &self,
        identity: BanIdentity,
        input: BanViolation,
        accept_sessions: bool,
    ) -> Result<Option<DeviceBanRecord>> {
        let subject = identity
            .device_id
            .clone()
            .or_else(|| identity.machine_id.clone())
            .or_else(|| identity.session_id.clone())
            .unwrap_or_default();
        self.run(&format!("device:{subject}"), move |c| async move {
            let no_session = |r: &DeviceBanRecord| r.subject_kind != "session";
            let accepts: Option<&(dyn Fn(&DeviceBanRecord) -> bool + Sync)> = if accept_sessions {
                None
            } else {
                Some(&no_session)
            };
            let out = c
                .store
                .refusal_device_blocks()
                .record_violation(&identity, &input, accepts)
                .await?;
            // The rows a violation can touch: the session subject, every device subject (keys and
            // aliases) and the legacy raw rows.
            let mut keys = vec![crate::index::session_subject_key(&identity)];
            let subjects = c
                .store
                .refusal_device_blocks()
                .device_subjects(&identity)
                .await?;
            for s in &subjects {
                keys.push(s.key.clone());
                keys.push(s.alias.clone());
                let alias = {
                    let conn = c.store.get_conn().await?;
                    conn.query_opt(
                        "SELECT device_key FROM risk_device_aliases WHERE alias_key = $1",
                        &[&s.alias],
                    )
                    .await
                    .map_err(|e| StoreError::Database(e.to_string()))?
                    .map(|r| r.get::<_, String>(0))
                };
                c.index.apply_alias(&s.alias, alias);
            }
            if let Some(r) = &out {
                keys.push(r.device_id.clone());
            }
            for k in keys.into_iter().filter(|k| !k.is_empty()) {
                sync_device(&c, &k).await?;
            }
            Ok(out)
        })
        .await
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
        let ctx = self.ctx.clone();
        let handle = tokio::runtime::Handle::try_current().ok();
        self.ctx
            .store
            .cache()
            .register_listener(move |prefixes, origin| {
                if origin == Some(LOCAL_RISK_WRITE_REASON) {
                    return;
                }
                let Some(handle) = handle.clone() else { return };
                // A reconnect purge (any other origin) reloads everything.
                let all = origin != Some("remote_invalidation")
                    && origin != Some("self_record_violation");
                let hit = |p: &str| {
                    all || prefixes
                        .iter()
                        .any(|x| p.starts_with(x.as_str()) || x.starts_with(p))
                };
                let (dev, guard, sess, cool) = (
                    hit(RISK_BANS_DEVICE_PREFIX),
                    hit(RISK_GUARDS_PREFIX),
                    hit(RISK_BANS_SESSION_PREFIX),
                    hit(RISK_COOLDOWNS_PREFIX),
                );
                if !(dev || guard || sess || cool) {
                    return;
                }
                let c = ctx.clone();
                handle.spawn(async move {
                    let r = async {
                        if dev && guard && sess && cool {
                            // A full reload (reconnect purge) is a load: it also ends a pending
                            // start-up retry (`index::load_until_ready`).
                            return c.index.load(&c.store).await;
                        }
                        if dev {
                            c.index.reload_devices(&c.store).await?;
                        }
                        if guard {
                            c.index.reload_guards(&c.store).await?;
                        }
                        if sess {
                            c.index.reload_sessions(&c.store).await?;
                        }
                        if cool {
                            c.index.reload_cooldowns(&c.store).await?;
                        }
                        Ok::<(), StoreError>(())
                    }
                    .await;
                    if let Err(e) = r {
                        tracing::warn!(error = %e, "risk index: peer reload failed");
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
