use super::RiskSnapshotStore;
use crate::db::StoreDatabase;
use crate::error::StoreError;
use crate::vm2_risk_repo::RISK_COOLDOWNS_PREFIX;
use crate::vm2_risk_repo::policy_device_cooldowns::{
    UpstreamMarkerReceipt, retract_upstream_marker,
};
use deadpool_postgres::Transaction;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::OwnedMutexGuard;

const MAX_REQUESTS: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct BanState {
    first_seen_at: String,
    source_request_id: Option<String>,
    fingerprint: Option<String>,
    reason: Option<String>,
    session_id: Option<String>,
    pub(super) violations: i32,
    expires_at: Option<String>,
}

impl BanState {
    pub(super) fn is_permanent(&self) -> bool {
        self.expires_at.as_deref().is_none_or(str::is_empty)
    }
}

#[derive(Clone)]
struct BanWrite {
    key: String,
    seq: u64,
    counted: i32,
    before: Option<BanState>,
    after: BanState,
    shared: bool,
}

#[derive(Default)]
struct RequestWrites {
    turn: Arc<tokio::sync::Mutex<()>>,
    lifted: bool,
    rows: Vec<BanWrite>,
}

#[derive(Default)]
pub(super) struct BanJournal {
    requests: HashMap<String, RequestWrites>,
    order: VecDeque<String>,
    seq: u64,
}

impl BanJournal {
    fn request(&mut self, request_id: &str) -> &mut RequestWrites {
        if !self.requests.contains_key(request_id) {
            while self.order.len() >= MAX_REQUESTS {
                if let Some(oldest) = self.order.pop_front() {
                    self.requests.remove(&oldest);
                }
            }
            self.order.push_back(request_id.to_owned());
        }
        self.requests.entry(request_id.to_owned()).or_default()
    }

    fn record(&mut self, request_id: &str, key: &str, found: Option<BanState>, after: BanState) {
        self.seq += 1;
        let seq = self.seq;
        let counted = after.violations - found.as_ref().map_or(0, |b| b.violations);
        let rows = &mut self.request(request_id).rows;
        match rows.iter_mut().find(|w| w.key == key) {
            Some(written) => {
                written.counted += counted;
                if found.as_ref() == Some(&written.after) {
                    written.after = after;
                } else {
                    written.shared = true;
                }
            }
            None => rows.push(BanWrite {
                key: key.to_owned(),
                seq,
                counted,
                before: found,
                after,
                shared: false,
            }),
        }
    }

    fn peek(&self, request_id: &str, key: &str) -> Option<(BanWrite, bool)> {
        let write = self
            .requests
            .get(request_id)?
            .rows
            .iter()
            .find(|w| w.key == key)?
            .clone();
        let written_since = self
            .requests
            .values()
            .flat_map(|r| &r.rows)
            .any(|w| w.key == key && w.seq > write.seq);
        Some((write, written_since))
    }

    fn remove(&mut self, request_id: &str, key: &str) -> Option<BanWrite> {
        let rows = &mut self.requests.get_mut(request_id)?.rows;
        let at = rows.iter().position(|w| w.key == key)?;
        Some(rows.swap_remove(at))
    }

    fn rebase(&mut self, lifted: &BanWrite, up_to: u64) {
        let drop_count =
            |state: &mut BanState| state.violations = (state.violations - lifted.counted).max(1);
        for write in self.requests.values_mut().flat_map(|r| &mut r.rows) {
            if write.key != lifted.key || write.seq <= lifted.seq || write.seq > up_to {
                continue;
            }
            if write.before.as_ref() == Some(&lifted.after) {
                write.before = lifted.before.clone();
            } else if let Some(before) = write.before.as_mut() {
                drop_count(before);
            }
            drop_count(&mut write.after);
        }
    }
}

fn database_error(error: impl std::fmt::Display) -> StoreError {
    StoreError::Database(error.to_string())
}

async fn read_ban_row(tx: &Transaction<'_>, key: &str) -> Result<Option<BanState>, StoreError> {
    let row = tx
        .query_opt(
            "SELECT first_seen_at, source_request_id, fingerprint, reason, session_id, violations,
                    expires_at
             FROM refusal_device_blocks WHERE device_id = $1 FOR UPDATE",
            &[&key],
        )
        .await
        .map_err(database_error)?;
    Ok(row.map(|r| BanState {
        first_seen_at: r.get(0),
        source_request_id: r.get(1),
        fingerprint: r.get(2),
        reason: r.get(3),
        session_id: r.get(4),
        violations: r.get(5),
        expires_at: r.get(6),
    }))
}

pub(super) struct LockedRow {
    pub(super) current: Option<BanState>,
    existed: bool,
}

impl LockedRow {
    /// First offences queued behind another first offence still count from 0 so racing refusals count once.
    pub(super) fn escalates_from(&self) -> Option<&BanState> {
        self.current.as_ref().filter(|_| self.existed)
    }
}

/// Every writer and lift must take the advisory lock before the row lock.
pub(super) async fn lock_ban_row(tx: &Transaction<'_>, key: &str) -> Result<LockedRow, StoreError> {
    let existed = tx
        .query_opt(
            "SELECT 1 FROM refusal_device_blocks WHERE device_id = $1",
            &[&key],
        )
        .await
        .map_err(database_error)?
        .is_some();
    tx.execute(
        "SELECT pg_advisory_xact_lock(hashtext('risk:ban-row'), hashtext($1))",
        &[&key],
    )
    .await
    .map_err(database_error)?;
    let current = read_ban_row(tx, key).await?;
    Ok(LockedRow { current, existed })
}

pub(super) struct BanWriteTurn(Option<OwnedMutexGuard<()>>);

impl RiskSnapshotStore {
    pub(super) async fn ban_write_turn(&self, request_id: &str) -> Option<BanWriteTurn> {
        if request_id.is_empty() {
            return Some(BanWriteTurn(None));
        }
        let turn = Arc::clone(&self.ban_journal.lock().request(request_id).turn);
        let held = turn.lock_owned().await;
        if self.ban_journal.lock().request(request_id).lifted {
            return None;
        }
        Some(BanWriteTurn(Some(held)))
    }

    /// Must be called inside the writing tx after the write so waiting lifts see it.
    pub(super) async fn journal_ban_write(
        &self,
        tx: &Transaction<'_>,
        turn: &BanWriteTurn,
        request_id: &str,
        key: &str,
        found: Option<BanState>,
    ) -> Result<(), StoreError> {
        if turn.0.is_none() {
            return Ok(());
        }
        if let Some(after) = read_ban_row(tx, key).await? {
            self.ban_journal
                .lock()
                .record(request_id, key, found, after);
        }
        Ok(())
    }

    pub(super) async fn lift_refusal(
        &self,
        request_id: &str,
        cooldown: Option<&UpstreamMarkerReceipt>,
    ) -> Result<bool, StoreError> {
        let request_id = request_id.trim();
        let mut changed = false;
        let mut failed = None;
        if !request_id.is_empty() {
            let turn = Arc::clone(&self.ban_journal.lock().request(request_id).turn);
            let _held = turn.lock_owned().await;
            let keys: Vec<String> = {
                let mut journal = self.ban_journal.lock();
                let request = journal.request(request_id);
                request.lifted = true;
                request.rows.iter().map(|w| w.key.clone()).collect()
            };
            for key in keys {
                match self.lift_ban_row(request_id, &key).await {
                    Ok(lifted) => changed |= lifted,
                    Err(error) => failed = Some(error),
                }
            }
        }
        if let Some(receipt) = cooldown {
            match self.lift_cooldown(receipt).await {
                Ok(lifted) => changed |= lifted,
                Err(error) => failed = Some(error),
            }
        }
        if changed {
            let _ = self.refresh_all().await;
            let prefixes = vec![
                "risk:bans:device:".to_string(),
                "risk:bans:session:".to_string(),
                RISK_COOLDOWNS_PREFIX.to_string(),
            ];
            let _ = self
                .cache
                .invalidate_prefixes_async(&prefixes, Some("self_record_violation"))
                .await;
            self.cache
                .publish_invalidation(&prefixes, Some(&self.db))
                .await;
        }
        failed.map_or(Ok(changed), Err)
    }

    async fn lift_ban_row(&self, request_id: &str, key: &str) -> Result<bool, StoreError> {
        enum LiftOutcome {
            Missing,
            Stale,
            Committed {
                write: BanWrite,
                still_ours: bool,
                rebase_up_to: u64,
            },
        }
        let StoreDatabase::Postgres(pool) = &self.db;
        let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        let client = tokio::time::timeout_at(deadline, pool.get())
            .await
            .map_err(|_| StoreError::Timeout("refusal lift PG checkout timed out".into()))?
            .map_err(database_error)?;
        let mut client = crate::db::InUse::new(client);
        let outcome = tokio::time::timeout_at(deadline, async {
            let tx = client.transaction().await.map_err(database_error)?;
            let current = lock_ban_row(&tx, key).await?.current;
            let Some((write, written_since)) = self.ban_journal.lock().peek(request_id, key) else {
                tx.rollback().await.map_err(database_error)?;
                return Ok(LiftOutcome::Missing);
            };
            let Some(current) = current.filter(|c| {
                c.first_seen_at == write.after.first_seen_at && write.before.as_ref() != Some(c)
            }) else {
                tx.rollback().await.map_err(database_error)?;
                return Ok(LiftOutcome::Stale);
            };
            let still_ours = !written_since
                && !write.shared
                && current.source_request_id.as_deref() == Some(request_id)
                && current == write.after;
            if still_ours {
                match &write.before {
                    None => {
                        tx.execute(
                            "DELETE FROM refusal_device_blocks WHERE device_id = $1",
                            &[&key],
                        )
                        .await
                    }
                    Some(b) => {
                        tx.execute(
                            "UPDATE refusal_device_blocks SET source_request_id = $2, fingerprint = $3,
                                reason = $4, session_id = $5, violations = $6, expires_at = $7
                             WHERE device_id = $1",
                            &[
                                &key,
                                &b.source_request_id,
                                &b.fingerprint,
                                &b.reason,
                                &b.session_id,
                                &b.violations,
                                &b.expires_at,
                            ],
                        )
                        .await
                    }
                }
                .map_err(database_error)?;
            } else {
                let violations = (current.violations - write.counted).max(1);
                tx.execute(
                    "UPDATE refusal_device_blocks SET violations = $2 WHERE device_id = $1",
                    &[&key, &violations],
                )
                .await
                .map_err(database_error)?;
            }
            let rebase_up_to = self.ban_journal.lock().seq;
            tx.commit().await.map_err(database_error)?;
            Ok::<LiftOutcome, StoreError>(LiftOutcome::Committed {
                write,
                still_ours,
                rebase_up_to,
            })
        })
        .await
        .map_err(|_| StoreError::Timeout("refusal lift PG transaction timed out".into()))??;
        drop(client.release());
        match outcome {
            LiftOutcome::Missing => Ok(false),
            LiftOutcome::Stale => {
                self.ban_journal.lock().remove(request_id, key);
                Ok(false)
            }
            LiftOutcome::Committed {
                write,
                still_ours,
                rebase_up_to,
            } => {
                let mut journal = self.ban_journal.lock();
                journal.remove(request_id, key);
                if !still_ours {
                    journal.rebase(&write, rebase_up_to);
                }
                Ok(true)
            }
        }
    }

    async fn lift_cooldown(&self, receipt: &UpstreamMarkerReceipt) -> Result<bool, StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let deadline = tokio::time::Instant::now() + crate::db::LOCKED_QUERY_TIMEOUT;
        let client = tokio::time::timeout_at(deadline, pool.get())
            .await
            .map_err(|_| StoreError::Timeout("cooldown lift PG checkout timed out".into()))?
            .map_err(database_error)?;
        let mut client = crate::db::InUse::new(client);
        let lifted =
            tokio::time::timeout_at(deadline, retract_upstream_marker(&mut client, receipt))
                .await
                .map_err(|_| {
                    StoreError::Timeout("cooldown lift PG transaction timed out".into())
                })??;
        drop(client.release());
        Ok(lifted)
    }
}
