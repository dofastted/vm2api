//! Only the live recipients of one committed reservation batch can join.
//! Collect arrivals during SQL round trips without a batch timer.
use super::{RequestHold, StoreError, db_error};
use deadpool_postgres::Client;
use parking_lot::Mutex;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Microseconds on this process's monotonic clock. Only values logged by one
/// process are comparable; they order events when the wall clock is stepped.
pub(super) fn mono_us() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u64
}

pub(super) fn log_durable(op_id: &str, began_us: u64) {
    tracing::debug!(target:"gateway_dispatch::intent_durable", %op_id, began_us, mono_us=mono_us());
}

pub(in crate::auth) enum Checkout {
    Single(Client),
    Shared(Arc<Group>, String),
    Recorded(String, Outcome),
}

impl From<Client> for Checkout {
    fn from(db: Client) -> Self {
        Self::Single(db)
    }
}

impl Checkout {
    pub(super) fn shared(
        db: Client,
        request: String,
        key: &str,
        owner: &str,
        handoff: Option<Arc<super::Lane>>,
    ) -> Self {
        Self::Shared(
            Arc::new(Group {
                key: key.to_owned(),
                owner: owner.to_owned(),
                handoff,
                collecting: Mutex::new(Some(Collecting {
                    db: Some(db),
                    intents: Vec::new(),
                })),
            }),
            request,
        )
    }
}

pub(in crate::auth) enum Outcome {
    Armed,
    Rejected,
    Uncertain,
}

// A registration is not permission to dispatch. Only the ingress future
// holds a strong reference. Recheck it *after* the prepare COMMIT and BEGIN
// of the separate intent transaction, before taking the SQL snapshot.
pub(super) struct Registration {
    pub scheduler: String,
    pub live: std::sync::Weak<()>,
}

pub(super) async fn record(
    db: &mut Client,
    key: &str,
    owner: &str,
    batch: &[(&RequestHold, &Registration)],
) -> Result<(Vec<Checkout>, bool), StoreError> {
    let tx = db.transaction().await.map_err(db_error)?;
    let (ops, schedulers): (Vec<_>, Vec<_>) = batch
        .iter()
        .filter(|(_, r)| r.live.strong_count() != 0)
        .map(|(h, r)| (h.op_id.as_str(), r.scheduler.as_str()))
        .unzip();
    let (rows, reusable) = if ops.is_empty() {
        tx.rollback().await.map_err(db_error)?;
        (Vec::new(), false)
    } else {
        let (rows, uncertain) = commit(tx, key, owner, &ops, &schedulers).await?;
        (rows, !uncertain)
    };
    let receipts = batch
        .iter()
        .map(|(h, r)| Checkout::Recorded(r.scheduler.clone(), outcome(&rows, &h.op_id, !reusable)))
        .collect();
    Ok((receipts, reusable))
}

fn outcome(rows: &[tokio_postgres::Row], op: &str, uncertain: bool) -> Outcome {
    if !rows.iter().any(|r| r.get::<_, &str>(0) == op) {
        Outcome::Rejected
    } else if uncertain {
        Outcome::Uncertain
    } else {
        Outcome::Armed
    }
}

struct Intent {
    op: String,
    scheduler: String,
    reply: oneshot::Sender<Outcome>,
}

struct Collecting {
    db: Option<Client>,
    intents: Vec<Intent>,
}

pub(in crate::auth) struct Group {
    key: String,
    owner: String,
    handoff: Option<Arc<super::Lane>>,
    collecting: Mutex<Option<Collecting>>,
}

impl Group {
    pub(super) fn join(
        self: &Arc<Self>,
        hold: &RequestHold,
        scheduler: &str,
    ) -> Result<Option<oneshot::Receiver<Outcome>>, StoreError> {
        if hold.owner != self.owner || hold.key_id != self.key {
            return Err(db_error("intent owner mismatch"));
        }
        let (rx, db) = {
            let mut lock = self.collecting.lock();
            let Some(batch) = lock.as_mut() else {
                return Ok(None);
            };
            let (reply, rx) = oneshot::channel();
            batch.intents.push(Intent {
                op: hold.op_id.clone(),
                scheduler: scheduler.to_owned(),
                reply,
            });
            (rx, batch.db.take())
        };
        if let Some(db) = db {
            let group = self.clone();
            tokio::spawn(async move {
                if let Err(e) = group.write(db).await {
                    // Close late joiners on every error, including a lost BEGIN.
                    group.collecting.lock().take();
                    tracing::warn!(target:"gateway_dispatch::intent","intent batch failed: {e}");
                }
            });
        }
        Ok(Some(rx))
    }

    async fn write(&self, mut db: Client) -> Result<(), StoreError> {
        // Only siblings of this one reservation can join.
        // A delayed sibling arriving during UPDATE/COMMIT can reuse the
        // same checkout. Never wait for absent callers or retry an intent.
        loop {
            let tx = db.transaction().await.map_err(db_error)?;
            let mut intents = {
                let mut lock = self.collecting.lock();
                let batch = lock
                    .as_mut()
                    .ok_or_else(|| db_error("intent batch closed"))?;
                std::mem::take(&mut batch.intents)
            };
            intents.retain(|i| !i.reply.is_closed());
            let submitted = !intents.is_empty();
            if !submitted {
                drop(tx);
            } else if self.commit(tx, intents).await? {
                // Do not submit additional SQL on a broken connection.
                self.collecting.lock().take();
                return Ok(());
            }
            let mut lock = self.collecting.lock();
            if lock.as_ref().is_none_or(|b| b.intents.is_empty()) {
                lock.take();
                drop(lock);
                // Never pass on a checkout with a queued rollback, a lost
                // COMMIT or a sibling still waiting for its own intent.
                if submitted && let Some(lane) = &self.handoff {
                    lane.offer_intent(db);
                }
                return Ok(());
            }
            tracing::debug!(target:"gateway_dispatch::intent_reuse",source="late_sibling");
        }
    }

    async fn commit(
        &self,
        tx: deadpool_postgres::Transaction<'_>,
        intents: Vec<Intent>,
    ) -> Result<bool, StoreError> {
        let ops: Vec<_> = intents.iter().map(|i| i.op.as_str()).collect();
        let schedulers: Vec<_> = intents.iter().map(|i| i.scheduler.as_str()).collect();
        let (rows, uncertain) = commit(tx, &self.key, &self.owner, &ops, &schedulers).await?;
        for i in intents {
            let _ = i.reply.send(outcome(&rows, &i.op, uncertain));
        }
        Ok(uncertain)
    }
}

async fn commit(
    tx: deadpool_postgres::Transaction<'_>,
    key: &str,
    owner: &str,
    ops: &[&str],
    schedulers: &[&str],
) -> Result<(Vec<tokio_postgres::Row>, bool), StoreError> {
    let began = mono_us();
    let setup =
        tx.batch_execute("SET LOCAL synchronous_commit=on; SET LOCAL statement_timeout='3s'");
    let update = async {
        if let ([op], [scheduler]) = (ops, schedulers) {
            let stmt = tx
                .prepare_cached(
                    "UPDATE request_quota_holds h SET prepare_until=NULL,
                     dispatch_intent_at=clock_timestamp(), scheduler_request_id=$2
                     WHERE h.op_id=$1 AND h.api_key_id=$3 AND h.owner_id=$4
                     AND h.prepare_until>clock_timestamp() AND h.terminal_delta IS NULL
                     AND h.scheduler_request_id IS NULL AND h.dispatch_intent_at IS NULL
                     RETURNING h.op_id",
                )
                .await?;
            return tx.query(&stmt, &[op, scheduler, &key, &owner]).await;
        }
        let stmt = tx
            .prepare_cached(
                "UPDATE request_quota_holds h SET prepare_until=NULL,
                 dispatch_intent_at=clock_timestamp(), scheduler_request_id=i.scheduler
                 FROM unnest($1::text[],$2::text[]) AS i(op,scheduler)
                 WHERE h.op_id=i.op AND h.api_key_id=$3 AND h.owner_id=$4
                 AND h.prepare_until>clock_timestamp() AND h.terminal_delta IS NULL
                 AND h.scheduler_request_id IS NULL AND h.dispatch_intent_at IS NULL
                 RETURNING h.op_id",
            )
            .await?;
        tx.query(&stmt, &[&ops, &schedulers, &key, &owner]).await
    };
    let (_, rows) = tokio::try_join!(biased;setup,update).map_err(db_error)?;
    let uncertain = match tx.commit().await {
        Ok(()) => false,
        Err(e) if e.as_db_error().is_some() => return Err(db_error(e)),
        Err(_) => true,
    };
    tracing::debug!(target:"gateway_dispatch::intent_batch",size=rows.len(),uncertain);
    if !uncertain {
        for row in &rows {
            log_durable(row.get(0), began);
        }
    }
    Ok((rows, uncertain))
}
