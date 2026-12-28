//! Background batch writers (architecture §5.4). Each one is an in-process accumulator plus a
//! periodic drain task; a failed batch is put back (merged with anything recorded meanwhile) so
//! nothing is lost, like Node's restore-on-failure paths.
//!
//! | writer | Node origin | interval | batch |
//! |---|---|---|---|
//! | [`QuotaFlusher`] | `AccountQuota.flushQuota` → `_applyQuotaBatchToPg` (pool/account-quota.mjs:497-790) | 1 s | accounts/windows by id, ≤500 allocs, 16 rounds |
//! | [`JevUsageAccumulator`] | `JevUsageRepo.record` (5 round trips per call) | 1 s | events + summed totals |
//! | [`LifecycleFlusher`] | `credential-lifecycle-tracker.mjs` flush (structural / deltas / events) | 2.5 s | everything pending |
//!
//! Every flusher has `flush()` (one drain; callers use it at shutdown) and `spawn(interval)`
//! returning a task handle plus a stop sender.

use crate::Store;
use crate::error::Result;
use crate::repos::accounts::{ALLOC_TRIM_EVERY, AllocationInput, PendingAllocation, WindowUpdate};
use crate::repos::credential_lifecycles::{Lifecycle, LifecycleDelta, LifecycleEvent};
use crate::repos::jev_usage::{JevTotals, JevUsageEvent};
use crate::time::shanghai_usage_day;
use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Run `step` every `every` until the stop flag flips, then once more (final drain).
fn spawn_loop<F, Fut>(every: Duration, mut step: F) -> (JoinHandle<()>, watch::Sender<bool>)
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let (tx, mut rx) = watch::channel(false);
    let h = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(every) => step().await,
                r = rx.changed() => {
                    if r.is_err() || *rx.borrow() {
                        step().await;
                        return;
                    }
                }
            }
        }
    });
    (h, tx)
}

// ------------------------------------------------------------------ quota

#[derive(Default)]
struct QuotaState {
    accounts: BTreeMap<String, Map<String, Value>>,
    windows: BTreeMap<String, WindowUpdate>,
    allocs: VecDeque<PendingAllocation>,
    insert_counts: HashMap<String, u32>,
}

/// A timeout or leader change can drop the write future without returning a PG error.
struct QuotaBatch<'a> {
    st: &'a Mutex<QuotaState>,
    accounts: BTreeMap<String, Map<String, Value>>,
    windows: BTreeMap<String, WindowUpdate>,
    allocs: Vec<PendingAllocation>,
    written: bool,
}

impl Drop for QuotaBatch<'_> {
    fn drop(&mut self) {
        if self.written {
            return;
        }
        let mut st = self.st.lock();
        for (id, a) in std::mem::take(&mut self.accounts) {
            st.accounts.entry(id).or_insert(a);
        }
        for (id, w) in std::mem::take(&mut self.windows) {
            st.windows.entry(id).or_insert(w);
        }
        let room = MAX_PENDING_ALLOCS.saturating_sub(st.allocs.len());
        for a in self.allocs.drain(..).rev().take(room) {
            st.allocs.push_front(a);
        }
    }
}

/// Quota write-back for `accounts` / `account_allocations` (`AccountQuota.flushQuota`): the
/// latest state per account wins, windows are merged per account, allocations are capped at
/// 10 000 pending (oldest dropped, like Node) and trimmed every 10 inserts per account.
#[derive(Clone)]
pub struct QuotaFlusher {
    store: Store,
    st: Arc<Mutex<QuotaState>>,
    /// A final drain must see the cancelled job's batch before taking newer rows.
    flushing: Arc<tokio::sync::Mutex<()>>,
}

/// `MAX_PENDING_ALLOCS` (account-quota.mjs:88).
pub const MAX_PENDING_ALLOCS: usize = 10_000;

impl QuotaFlusher {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            st: Arc::default(),
            flushing: Arc::default(),
        }
    }

    /// Mark an account dirty (full object, like `_dirtyAccounts.set(id, clone)`).
    pub fn account(&self, acc: Map<String, Value>) {
        let id = acc
            .get("account_id")
            .map(crate::jscompat_local::to_js_string)
            .unwrap_or_default();
        self.st.lock().accounts.insert(id, acc);
    }

    pub fn window(&self, w: WindowUpdate) {
        self.st.lock().windows.insert(w.account_id.clone(), w);
    }

    pub fn allocation(&self, account_id: &str, alloc: AllocationInput) {
        let mut st = self.st.lock();
        if st.allocs.len() >= MAX_PENDING_ALLOCS {
            st.allocs.pop_front();
        }
        st.allocs.push_back(PendingAllocation {
            account_id: account_id.to_string(),
            sample: alloc,
            id: None,
        });
    }

    pub fn pending(&self) -> (usize, usize, usize) {
        let st = self.st.lock();
        (st.accounts.len(), st.windows.len(), st.allocs.len())
    }

    /// `flushQuota()`: up to 16 rounds; on failure the batch is restored (newer entries win).
    pub async fn flush(&self) -> Result<(usize, usize, usize)> {
        self.write_pending(false).await
    }

    /// For an instance which is no longer the leader. The new one writes the same accounts, and
    /// the rows here could replace newer ones: drop them and write only the allocations.
    pub async fn flush_after_handover(&self) -> Result<(usize, usize, usize)> {
        self.write_pending(true).await
    }

    async fn write_pending(&self, handed_over: bool) -> Result<(usize, usize, usize)> {
        let _flushing = self.flushing.lock().await;
        let repo = self.store.accounts();
        let mut totals = (0, 0, 0);
        for _ in 0..16 {
            let mut trim = Vec::new();
            let mut counts = HashMap::new();
            let mut batch = {
                let mut st = self.st.lock();
                if handed_over {
                    let accounts = std::mem::take(&mut st.accounts).into_keys();
                    let windows = std::mem::take(&mut st.windows).into_keys();
                    let skipped: BTreeSet<String> = accounts.chain(windows).collect();
                    if !skipped.is_empty() {
                        tracing::warn!(
                            accounts = skipped.len(),
                            "account rows not written after the handover"
                        );
                    }
                }
                if st.accounts.is_empty() && st.windows.is_empty() && st.allocs.is_empty() {
                    break;
                }
                let n = st.allocs.len().min(500);
                let allocs: Vec<_> = st.allocs.drain(..n).collect();
                for a in &allocs {
                    let id = &a.account_id;
                    let c = counts
                        .entry(id.clone())
                        .or_insert_with(|| st.insert_counts.get(id).copied().unwrap_or(0));
                    *c += 1;
                    if *c >= ALLOC_TRIM_EVERY {
                        *c = 0;
                        if !trim.contains(id) {
                            trim.push(id.clone());
                        }
                    }
                }
                QuotaBatch {
                    st: &self.st,
                    accounts: std::mem::take(&mut st.accounts),
                    windows: std::mem::take(&mut st.windows),
                    allocs,
                    written: false,
                }
            };
            repo.apply_quota_batch(&batch.accounts, &batch.windows, &mut batch.allocs, &trim)
                .await?;
            batch.written = true;
            self.st.lock().insert_counts.extend(counts);
            totals.0 += batch.accounts.len();
            totals.1 += batch.windows.len();
            totals.2 += batch.allocs.len();
        }
        Ok(totals)
    }

    pub fn spawn(&self, every: Duration) -> (JoinHandle<()>, watch::Sender<bool>) {
        let me = self.clone();
        spawn_loop(every, move || {
            let me = me.clone();
            async move {
                if let Err(e) = me.flush().await {
                    tracing::warn!("quota flush failed: {e}");
                }
            }
        })
    }
}

// ------------------------------------------------------------------ JEV usage

#[derive(Default)]
struct JevState {
    events: Vec<JevUsageEvent>,
    /// Keyed by `period` only: `jev_usage_totals` keeps its upstream `(period)` primary key and
    /// merges both phases (`phase` is a `jev_usage_events` column, migration 037).
    totals: BTreeMap<String, JevTotals>,
}

/// JEV usage accumulator: the review path only appends to memory; once a second one statement
/// inserts the events (`UNNEST`) and adds the summed amounts to `jev_usage_totals` with
/// `ON CONFLICT (period) DO UPDATE SET x = t.x + EXCLUDED.x`. The totals equal Node's
/// per-call additions (integer sums are order independent).
#[derive(Clone)]
pub struct JevUsageAccumulator {
    store: Store,
    st: Arc<Mutex<JevState>>,
}

const JEV_FLUSH_SQL: &str = "WITH ev AS (
  INSERT INTO jev_usage_events (id, created_at, request_id, provider, model, key_fingerprint, phase, http_status,
    outcome, duration_ms, input_tokens, output_tokens, estimated_cost_nano_usd, input_nano_usd_per_token,
    output_nano_usd_per_token, pricing_basis)
  SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[],
    $8::integer[], $9::text[], $10::bigint[], $11::bigint[], $12::bigint[], $13::bigint[], $14::bigint[],
    $15::bigint[], $16::text[])
)
INSERT INTO jev_usage_totals AS t (period, requests, successful, input_tokens, output_tokens,
  unknown_usage_requests, estimated_cost_nano_usd, unknown_cost_requests)
SELECT * FROM UNNEST($17::text[], $18::bigint[], $19::bigint[], $20::bigint[], $21::bigint[],
  $22::bigint[], $23::bigint[], $24::bigint[])
ON CONFLICT (period) DO UPDATE SET
  requests = t.requests + excluded.requests,
  successful = t.successful + excluded.successful,
  input_tokens = t.input_tokens + excluded.input_tokens,
  output_tokens = t.output_tokens + excluded.output_tokens,
  unknown_usage_requests = t.unknown_usage_requests + excluded.unknown_usage_requests,
  estimated_cost_nano_usd = t.estimated_cost_nano_usd + excluded.estimated_cost_nano_usd,
  unknown_cost_requests = t.unknown_cost_requests + excluded.unknown_cost_requests";

fn add_totals(a: &mut JevTotals, b: &JevTotals) {
    a.requests += b.requests;
    a.successful += b.successful;
    a.input_tokens += b.input_tokens;
    a.output_tokens += b.output_tokens;
    a.unknown_usage_requests += b.unknown_usage_requests;
    a.estimated_cost_nano_usd += b.estimated_cost_nano_usd;
    a.unknown_cost_requests += b.unknown_cost_requests;
}

impl JevUsageAccumulator {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            st: Arc::default(),
        }
    }

    /// Queue one JEV call; rejects an unparsable `created_at` like Node (`shanghaiUsageDay`).
    pub fn record(&self, mut e: JevUsageEvent) -> Result<()> {
        let day = shanghai_usage_day(&e.created_at)
            .filter(|d| !d.is_empty() && d != "all")
            .ok_or_else(|| {
                crate::StoreError::Invalid(format!("invalid created_at {:?}", e.created_at))
            })?;
        if e.phase != "shadow" {
            e.phase = "primary".to_string();
        }
        let a = JevTotals::of_event(&e);
        let mut st = self.st.lock();
        for period in ["all".to_string(), day] {
            add_totals(st.totals.entry(period).or_default(), &a);
        }
        st.events.push(e);
        Ok(())
    }

    pub fn pending(&self) -> usize {
        self.st.lock().events.len()
    }

    /// One statement for everything queued; restored on failure.
    pub async fn flush(&self) -> Result<usize> {
        let (events, totals) = {
            let mut st = self.st.lock();
            if st.events.is_empty() {
                return Ok(0);
            }
            (
                std::mem::take(&mut st.events),
                std::mem::take(&mut st.totals),
            )
        };
        let res = self.write(&events, &totals).await;
        match res {
            Ok(()) => {
                // Same bounded prune cadence as the per-call path.
                let _ = self.store.jev_usage().maybe_prune().await;
                Ok(events.len())
            }
            Err(e) => {
                let mut st = self.st.lock();
                let mut ev = events;
                ev.append(&mut st.events);
                st.events = ev;
                for (k, t) in totals {
                    add_totals(st.totals.entry(k).or_default(), &t);
                }
                Err(e)
            }
        }
    }

    async fn write(
        &self,
        events: &[JevUsageEvent],
        totals: &BTreeMap<String, JevTotals>,
    ) -> Result<()> {
        let s = |f: &dyn Fn(&JevUsageEvent) -> String| events.iter().map(f).collect::<Vec<_>>();
        let i =
            |f: &dyn Fn(&JevUsageEvent) -> Option<i64>| events.iter().map(f).collect::<Vec<_>>();
        let ids = s(&|e| e.id.clone());
        let created = s(&|e| e.created_at.clone());
        let req = s(&|e| e.request_id.clone());
        let prov = s(&|e| e.provider.clone());
        let model = s(&|e| e.model.clone());
        let fp = s(&|e| e.key_fingerprint.clone());
        let phase = s(&|e| e.phase.clone());
        let status: Vec<Option<i32>> = events.iter().map(|e| e.http_status).collect();
        let outcome = s(&|e| e.outcome.clone());
        let dur = i(&|e| Some(e.duration_ms));
        let it = i(&|e| e.input_tokens);
        let ot = i(&|e| e.output_tokens);
        let cost = i(&|e| e.estimated_cost_nano_usd);
        let inp = i(&|e| e.input_nano_usd_per_token);
        let outp = i(&|e| e.output_nano_usd_per_token);
        let basis = s(&|e| e.pricing_basis.clone());
        let periods: Vec<String> = totals.keys().cloned().collect();
        let col = |f: fn(&JevTotals) -> i64| totals.values().map(f).collect::<Vec<i64>>();
        let (a, b, c, d, e2, f, g) = (
            col(|t| t.requests),
            col(|t| t.successful),
            col(|t| t.input_tokens),
            col(|t| t.output_tokens),
            col(|t| t.unknown_usage_requests),
            col(|t| t.estimated_cost_nano_usd),
            col(|t| t.unknown_cost_requests),
        );
        let conn = self.store.db().log().await?;
        conn.execute(
            JEV_FLUSH_SQL,
            &[
                &ids, &created, &req, &prov, &model, &fp, &phase, &status, &outcome, &dur, &it,
                &ot, &cost, &inp, &outp, &basis, &periods, &a, &b, &c, &d, &e2, &f, &g,
            ],
        )
        .await?;
        Ok(())
    }

    pub fn spawn(&self, every: Duration) -> (JoinHandle<()>, watch::Sender<bool>) {
        let me = self.clone();
        spawn_loop(every, move || {
            let me = me.clone();
            async move {
                if let Err(e) = me.flush().await {
                    tracing::warn!("jev usage flush failed: {e}");
                }
            }
        })
    }
}

// ------------------------------------------------------------------ credential lifecycles

#[derive(Default)]
struct LifecycleState {
    structural: BTreeMap<String, Lifecycle>,
    deltas: BTreeMap<String, LifecycleDelta>,
    events: Vec<LifecycleEvent>,
    event_keys: std::collections::HashSet<String>,
}

/// A batch being written. Unless the write succeeded, dropping it (error, timeout or abort)
/// restores it like `restoreFailedBatch`: pending structural rows win, deltas are added back,
/// events prepended. A write cut off during its commit may have landed; rows and events are then
/// written again without effect, only deltas would count twice.
struct LifecycleBatch<'a> {
    st: &'a Mutex<LifecycleState>,
    structural: Vec<Lifecycle>,
    deltas: Vec<LifecycleDelta>,
    events: Vec<LifecycleEvent>,
    written: bool,
}

impl Drop for LifecycleBatch<'_> {
    fn drop(&mut self) {
        if self.written {
            return;
        }
        let mut st = self.st.lock();
        for s in self.structural.drain(..) {
            st.structural.entry(s.lifecycle_id.clone()).or_insert(s);
        }
        for d in self.deltas.drain(..) {
            match st.deltas.get_mut(&d.lifecycle_id) {
                Some(cur) => cur.absorb(&d),
                None => {
                    st.deltas.insert(d.lifecycle_id.clone(), d);
                }
            }
        }
        let mut restored = Vec::new();
        for e in self.events.drain(..) {
            if let Some(k) = &e.idempotency_key {
                if !st.event_keys.insert(k.clone()) {
                    continue;
                }
            }
            restored.push(e);
        }
        restored.append(&mut st.events);
        st.events = restored;
    }
}

/// Credential-lifecycle write-back (`credential-lifecycle-tracker.mjs` flush): structural rows
/// (latest wins), additive deltas (merged per lifecycle) and events (deduplicated by
/// idempotency key) written in one transaction every 2.5 s; an unwritten batch is restored
/// ([`LifecycleBatch`]).
#[derive(Clone)]
pub struct LifecycleFlusher {
    store: Store,
    st: Arc<Mutex<LifecycleState>>,
    /// One flush at a time: a batch restored late must not replace what a newer flush wrote.
    flushing: Arc<tokio::sync::Mutex<()>>,
}

impl LifecycleFlusher {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            st: Arc::default(),
            flushing: Arc::default(),
        }
    }

    pub fn structural(&self, rec: &Map<String, Value>) {
        if let Some(l) = Lifecycle::normalize(rec, &self.store.now_iso()) {
            self.st.lock().structural.insert(l.lifecycle_id.clone(), l);
        }
    }

    pub fn delta(&self, d: &Map<String, Value>) {
        if let Some(d) = LifecycleDelta::normalize(d, &self.store.now_iso()) {
            let mut st = self.st.lock();
            match st.deltas.get_mut(&d.lifecycle_id) {
                Some(cur) => cur.absorb(&d),
                None => {
                    st.deltas.insert(d.lifecycle_id.clone(), d);
                }
            }
        }
    }

    pub fn event(&self, e: &Map<String, Value>) {
        if let Some(e) = LifecycleEvent::normalize(e, &self.store.now_iso()) {
            let mut st = self.st.lock();
            if let Some(k) = &e.idempotency_key {
                if !st.event_keys.insert(k.clone()) {
                    return;
                }
            }
            st.events.push(e);
        }
    }

    pub fn pending(&self) -> (usize, usize, usize) {
        let st = self.st.lock();
        (st.structural.len(), st.deltas.len(), st.events.len())
    }

    /// One flush; returns `(structural, deltas, events inserted)`. Cancel safe: an unwritten
    /// batch goes back to the buffer.
    pub async fn flush(&self) -> Result<(usize, usize, u64)> {
        let _flushing = self.flushing.lock().await;
        let mut batch = {
            let mut st = self.st.lock();
            if st.structural.is_empty() && st.deltas.is_empty() && st.events.is_empty() {
                return Ok((0, 0, 0));
            }
            st.event_keys.clear();
            LifecycleBatch {
                st: &self.st,
                structural: std::mem::take(&mut st.structural).into_values().collect(),
                deltas: std::mem::take(&mut st.deltas).into_values().collect(),
                events: std::mem::take(&mut st.events),
                written: false,
            }
        };
        let c = self
            .store
            .credential_lifecycles()
            .flush_batch(&batch.structural, &batch.deltas, &batch.events)
            .await?;
        batch.written = true;
        Ok(c.publish(self.store.cache().as_ref()))
    }

    pub fn spawn(&self, every: Duration) -> (JoinHandle<()>, watch::Sender<bool>) {
        let me = self.clone();
        spawn_loop(every, move || {
            let me = me.clone();
            async move {
                if let Err(e) = me.flush().await {
                    tracing::warn!("credential lifecycle flush failed: {e}");
                }
            }
        })
    }
}
