//! Takes back the penalties one refused request wrote, once it is judged a false positive.
//!
//! The rows keep no history, so the store remembers what each ban write found and left. After a
//! restart, or once [`MAX_REQUESTS`] newer requests have written, a penalty simply runs out.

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

/// What a ban row says. `hit_count` and `last_seen_at` are left out: a blocked request moves them.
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

struct BanWrite {
    key: String,
    /// Order among all writes this process made.
    seq: u64,
    /// How much of the row's violation count this request added.
    counted: i32,
    before: Option<BanState>,
    /// What this request itself left.
    after: BanState,
    /// Someone else wrote the row between this request's two writes, so it cannot be put back.
    shared: bool,
}

#[derive(Default)]
struct RequestWrites {
    /// Serialises this request's writes with its lift.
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

    /// `found` is the row as this write met it, `after` as it left it.
    fn record(&mut self, request_id: &str, key: &str, found: Option<BanState>, after: BanState) {
        self.seq += 1;
        let seq = self.seq;
        let counted = after.violations - found.as_ref().map_or(0, |b| b.violations);
        let rows = &mut self.request(request_id).rows;
        // A request that writes a row twice keeps what it found the first time, and that place in
        // the order: whatever came between its two writes counts as written after it.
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

    /// Removes this request's write to `key`, telling whether anyone wrote the row after it.
    fn take(&mut self, request_id: &str, key: &str) -> Option<(BanWrite, bool)> {
        let rows = &mut self.request(request_id).rows;
        let at = rows.iter().position(|w| w.key == key)?;
        let write = rows.swap_remove(at);
        let written_since = self
            .requests
            .values()
            .flat_map(|r| &r.rows)
            .any(|w| w.key == key && w.seq > write.seq);
        Some((write, written_since))
    }

    /// Later writes were stacked on `lifted`; take it out from under them, so that lifting them too
    /// ends where the row was before either.
    fn rebase(&mut self, lifted: &BanWrite) {
        let drop_count =
            |state: &mut BanState| state.violations = (state.violations - lifted.counted).max(1);
        for write in self.requests.values_mut().flat_map(|r| &mut r.rows) {
            if write.key != lifted.key || write.seq < lifted.seq {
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
    /// The row as it is now.
    pub(super) current: Option<BanState>,
    existed: bool,
}

impl LockedRow {
    /// What a new violation escalates from. A first offence that had to queue behind another first
    /// offence still counts from nothing, so racing refusals count once.
    pub(super) fn escalates_from(&self) -> Option<&BanState> {
        self.current.as_ref().filter(|_| self.existed)
    }
}

/// Queues behind other writers of the row, existing or not, and holds it until `tx` ends. Every
/// writer and lift takes the advisory lock before the row lock.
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

/// A request's turn to write bans. Its lift waits until this is dropped.
pub(super) struct BanWriteTurn(Option<OwnedMutexGuard<()>>);

impl RiskSnapshotStore {
    /// `None` when the request has already been judged a false positive: write nothing for it.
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

    /// Call inside the writing transaction, after the write, so that a lift of an earlier request
    /// that waits on the row also sees this one.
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

    /// Undo the identity bans `request_id` wrote and the device cooldown marker of `cooldown`.
    /// Whatever someone else wrote since stays; only this request's violation count comes off it.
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
        let StoreDatabase::Postgres(pool) = &self.db;
        let mut client = pool.get().await.map_err(database_error)?;
        let tx = client.transaction().await.map_err(database_error)?;
        let current = lock_ban_row(&tx, key).await?.current;
        let Some((write, written_since)) = self.ban_journal.lock().take(request_id, key) else {
            return Ok(false);
        };
        // Gone, or removed and made again, or never committed: nothing of this request is in it.
        let Some(current) = current.filter(|c| {
            c.first_seen_at == write.after.first_seen_at && write.before.as_ref() != Some(c)
        }) else {
            return Ok(false);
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
            // A later refusal or a manual ban: it stays, without this request's count.
            let violations = (current.violations - write.counted).max(1);
            tx.execute(
                "UPDATE refusal_device_blocks SET violations = $2 WHERE device_id = $1",
                &[&key, &violations],
            )
            .await
            .map_err(database_error)?;
            self.ban_journal.lock().rebase(&write);
        }
        tx.commit().await.map_err(database_error)?;
        Ok(true)
    }

    async fn lift_cooldown(&self, receipt: &UpstreamMarkerReceipt) -> Result<bool, StoreError> {
        let StoreDatabase::Postgres(pool) = &self.db;
        let mut client = pool.get().await.map_err(database_error)?;
        retract_upstream_marker(&mut client, receipt).await
    }
}
