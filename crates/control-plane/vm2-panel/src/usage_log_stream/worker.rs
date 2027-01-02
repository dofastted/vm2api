use super::*;

impl UsageLogStreamHub {
    #[cfg(test)]
    pub fn notify_committed_ids(
        &self,
        ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    ) {
        self.notify_committed_locators(ids, Vec::new(), from_remote, live_recent_fallbacks);
    }

    pub fn notify_committed_locators(
        &self,
        request_ids: Vec<String>,
        row_ids: Vec<String>,
        from_remote: bool,
        live_recent_fallbacks: HashMap<String, Value>,
    ) {
        let n = request_ids.len() + row_ids.len();
        if n == 0 {
            return;
        }
        self.metrics
            .backlog_pending_ids
            .fetch_add(n, Ordering::Relaxed);
        if self
            .ingest_tx
            .try_send(IngestMsg::CommittedLocators {
                request_ids,
                row_ids,
                from_remote,
                live_recent_fallbacks,
            })
            .is_err()
        {
            self.metrics
                .backlog_pending_ids
                .fetch_sub(n, Ordering::Relaxed);
            self.metrics
                .missed_events
                .fetch_add(n as u64, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_queue_overflow");
        }
    }

    pub fn notify_inflight(&self, request_id: String, raw_entry: Value, now_ms: i64) {
        if request_id.is_empty() {
            return;
        }
        if self
            .ingest_tx
            .try_send(IngestMsg::Inflight {
                request_id,
                raw_entry,
                now_ms,
            })
            .is_err()
        {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_inflight_queue_overflow");
        }
    }

    pub fn notify_live_recent(&self, request_id: String, raw_entry: Value, now_ms: i64) {
        if request_id.is_empty() {
            return;
        }
        if self
            .ingest_tx
            .try_send(IngestMsg::LiveRecent {
                request_id,
                raw_entry,
                now_ms,
            })
            .is_err()
        {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch_coalesced("ingest_live_recent_queue_overflow");
        }
    }

    pub async fn flush_pending(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if self.ingest_tx.send(IngestMsg::FlushNow(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub(super) async fn run_worker(
        weak_hub: Weak<Self>,
        store: Store,
        live: Arc<LiveLogs>,
        mut rx: mpsc::Receiver<IngestMsg>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut pending_ids: IndexMap<LogRowLocator, (bool, Option<Value>, usize)> =
            IndexMap::new();
        let mut pending_ids_bytes: usize = 0;
        let mut pending_inflight: IndexMap<String, (Value, i64, usize)> = IndexMap::new();
        let mut pending_inflight_bytes: usize = 0;
        let mut pending_recent: IndexMap<String, (Value, i64, usize)> = IndexMap::new();
        let mut pending_recent_bytes: usize = 0;
        let mut rechecks: HashMap<LogRowLocator, PendingRecheck> = HashMap::new();
        let mut rechecks_bytes: usize = 0;
        let mut batch_deadline: Option<tokio::time::Instant> = None;

        let has_pending = |ids: &IndexMap<LogRowLocator, (bool, Option<Value>, usize)>,
                           inf: &IndexMap<String, (Value, i64, usize)>,
                           rec: &IndexMap<String, (Value, i64, usize)>| {
            !ids.is_empty() || !inf.is_empty() || !rec.is_empty()
        };

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let next_recheck_deadline = rechecks
                .values()
                .map(|r| tokio::time::Instant::from_std(r.due_at))
                .min();
            let sleep_until = match (batch_deadline, next_recheck_deadline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };

            let maybe_msg = match sleep_until {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        msg = rx.recv() => Some(msg),
                        _ = tokio::time::sleep_until(deadline) => None,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        res = shutdown_rx.changed() => {
                            if res.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                            continue;
                        }
                        msg = rx.recv() => Some(msg),
                    }
                }
            };

            let Some(hub) = weak_hub.upgrade() else {
                break;
            };
            let this = hub.as_ref();

            match maybe_msg {
                Some(None) => break, // channel closed
                Some(Some(msg)) => match msg {
                    IngestMsg::CommittedLocators {
                        request_ids,
                        row_ids,
                        from_remote,
                        mut live_recent_fallbacks,
                    } => {
                        let n = request_ids.len() + row_ids.len();
                        this.metrics
                            .backlog_pending_ids
                            .fetch_sub(n, Ordering::Relaxed);
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) && n > 0 {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let mut overflowed = false;
                        let locators = request_ids
                            .into_iter()
                            .filter_map(|id| {
                                let t = js_trim(&id).to_owned();
                                (!t.is_empty()).then_some(LogRowLocator::RequestId(t))
                            })
                            .chain(row_ids.into_iter().filter_map(|id| {
                                let t = js_trim(&id).to_owned();
                                (!t.is_empty()).then_some(LogRowLocator::RowId(t))
                            }));
                        for loc in locators {
                            // Only accept fallbacks explicitly marked `_live_recent_only: true`.
                            let fallback = live_recent_fallbacks
                                .remove(loc.as_str())
                                .filter(is_explicit_live_recent_only);
                            let entry_bytes = loc.key_len()
                                + fallback.as_ref().map_or(0, approx_value_bytes)
                                + 64;
                            if let Some((rem, fb, prev_bytes)) = pending_ids.get_mut(&loc) {
                                *rem = *rem || from_remote;
                                if fb.is_none() && fallback.is_some() {
                                    let added = fallback.as_ref().map_or(0, approx_value_bytes);
                                    *fb = fallback;
                                    *prev_bytes = prev_bytes.saturating_add(added);
                                    pending_ids_bytes = pending_ids_bytes.saturating_add(added);
                                }
                            } else {
                                if pending_ids.len() >= this.cfg.pending_max_entries
                                    || pending_ids_bytes.saturating_add(entry_bytes)
                                        > this.cfg.pending_max_bytes
                                {
                                    overflowed = true;
                                    break;
                                }
                                pending_ids_bytes = pending_ids_bytes.saturating_add(entry_bytes);
                                pending_ids.insert(loc, (from_remote, fallback, entry_bytes));
                            }
                        }
                        if overflowed {
                            let dropped = pending_ids.len().max(1);
                            pending_ids.clear();
                            pending_ids_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_ids_queue_overflow");
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                            continue;
                        }
                        if pending_ids.len() >= this.cfg.batch_max_ids {
                            if !pending_inflight.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_inflight,
                                    &mut pending_inflight_bytes,
                                    true,
                                )
                                .await;
                            }
                            if !pending_recent.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_recent,
                                    &mut pending_recent_bytes,
                                    false,
                                )
                                .await;
                            }
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::Inflight {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if pending_recent.contains_key(&request_id) {
                            continue;
                        }
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let entry_bytes = request_id.len() + approx_value_bytes(&raw_entry) + 64;
                        if let Some((_, _, old_bytes)) = pending_inflight.get(&request_id) {
                            pending_inflight_bytes =
                                pending_inflight_bytes.saturating_sub(*old_bytes);
                        }
                        if (!pending_inflight.contains_key(&request_id)
                            && pending_inflight.len() >= this.cfg.pending_max_entries)
                            || pending_inflight_bytes.saturating_add(entry_bytes)
                                > this.cfg.pending_max_bytes
                        {
                            let dropped = pending_inflight.len().max(1);
                            pending_inflight.clear();
                            pending_inflight_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_inflight_queue_overflow");
                        } else {
                            pending_inflight_bytes =
                                pending_inflight_bytes.saturating_add(entry_bytes);
                            pending_inflight.insert(request_id, (raw_entry, now_ms, entry_bytes));
                        }
                        if pending_inflight.len() >= this.cfg.batch_max_ids {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::LiveRecent {
                        request_id,
                        raw_entry,
                        now_ms,
                    } => {
                        if !has_pending(&pending_ids, &pending_inflight, &pending_recent) {
                            batch_deadline =
                                Some(tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                        let entry_bytes = request_id.len() + approx_value_bytes(&raw_entry) + 64;
                        if let Some((_, _, old_bytes)) = pending_recent.get(&request_id) {
                            pending_recent_bytes = pending_recent_bytes.saturating_sub(*old_bytes);
                        }
                        if (!pending_recent.contains_key(&request_id)
                            && pending_recent.len() >= this.cfg.pending_max_entries)
                            || pending_recent_bytes.saturating_add(entry_bytes)
                                > this.cfg.pending_max_bytes
                        {
                            let dropped = pending_recent.len().max(1);
                            pending_recent.clear();
                            pending_recent_bytes = 0;
                            this.metrics
                                .missed_events
                                .fetch_add(dropped as u64, Ordering::Relaxed);
                            this.reset_epoch_coalesced("pending_recent_queue_overflow");
                        } else {
                            pending_recent_bytes = pending_recent_bytes.saturating_add(entry_bytes);
                            pending_recent.insert(request_id, (raw_entry, now_ms, entry_bytes));
                        }
                        if pending_recent.len() >= this.cfg.batch_max_ids {
                            if !pending_inflight.is_empty() {
                                this.drain_live_phase(
                                    &store,
                                    &mut pending_inflight,
                                    &mut pending_inflight_bytes,
                                    true,
                                )
                                .await;
                            }
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                            batch_deadline =
                                has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                    .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                        }
                    }
                    IngestMsg::FlushNow(done) => {
                        while !pending_inflight.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                        }
                        while !pending_recent.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                        }
                        while !pending_ids.is_empty() {
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                        }
                        batch_deadline = None;
                        let _ = done.send(());
                    }
                },
                None => {
                    let now_inst = Instant::now();
                    if batch_deadline.is_some_and(|d| tokio::time::Instant::now() >= d) {
                        if !pending_inflight.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_inflight,
                                &mut pending_inflight_bytes,
                                true,
                            )
                            .await;
                        }
                        if !pending_recent.is_empty() {
                            this.drain_live_phase(
                                &store,
                                &mut pending_recent,
                                &mut pending_recent_bytes,
                                false,
                            )
                            .await;
                        }
                        if !pending_ids.is_empty() {
                            this.drain_committed_batch(
                                &store,
                                &live,
                                &mut pending_ids,
                                &mut pending_ids_bytes,
                                &mut rechecks,
                                &mut rechecks_bytes,
                            )
                            .await;
                        }
                        batch_deadline =
                            has_pending(&pending_ids, &pending_inflight, &pending_recent)
                                .then(|| tokio::time::Instant::now() + this.cfg.batch_window);
                    }
                    let due_ids: Vec<LogRowLocator> = rechecks
                        .iter()
                        .filter(|(_, r)| r.due_at <= now_inst)
                        .map(|(k, _)| k.clone())
                        .take(this.cfg.batch_max_ids)
                        .collect();
                    if !due_ids.is_empty() {
                        this.process_rechecks(
                            &store,
                            &live,
                            &due_ids,
                            &mut rechecks,
                            &mut rechecks_bytes,
                        )
                        .await;
                    }
                }
            }
        }
    }
}
