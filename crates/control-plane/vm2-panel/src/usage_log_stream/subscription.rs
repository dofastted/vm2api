use super::*;

pub struct SubscriberGuard {
    metrics: Arc<UsageLogStreamMetrics>,
    last_seen: Arc<AtomicI64>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl Drop for SubscriberGuard {
    fn drop(&mut self) {
        self.metrics
            .active_subscribers
            .fetch_sub(1, Ordering::AcqRel);
        self.last_seen.store((self.clock)(), Ordering::Release);
    }
}

pub struct UsageLogSubscription {
    pub replay: Vec<PublishedLogEvent>,
    pub prior_inflight: Vec<PublishedLogEvent>,
    pub rx: broadcast::Receiver<BroadcastItem>,
    pub auth_rev_rx: watch::Receiver<u64>,
    pub guard: SubscriberGuard,
}

impl UsageLogStreamHub {
    pub fn subscribe(
        &self,
        after: Option<&str>,
        now_ms: i64,
    ) -> Result<UsageLogSubscription, SnapshotRequired> {
        let mut g = self.ring.lock();
        if g.idle_gap {
            g.reset_for_new_epoch(generate_epoch(), false);
            self.idle_gap_hint.store(false, Ordering::Release);
            self.metrics.ring_len.store(0, Ordering::Relaxed);
            self.metrics.ring_bytes.store(0, Ordering::Relaxed);
            self.metrics.epoch_resets.fetch_add(1, Ordering::Relaxed);
        }
        g.prune(now_ms, &self.cfg);
        self.metrics
            .ring_len
            .store(g.buffer.len(), Ordering::Relaxed);
        self.metrics
            .ring_bytes
            .store(g.total_bytes, Ordering::Relaxed);

        let oldest = g.buffer.front().map_or(0, |e| e.seq);
        let latest = g.latest_seq;
        let err = |message: String| {
            self.metrics.conflict_409.fetch_add(1, Ordering::Relaxed);
            SnapshotRequired {
                message,
                current_epoch: g.epoch.clone(),
                oldest_seq: oldest,
                latest_seq: latest,
            }
        };

        let (replay, prior_inflight) = match after.map(js_trim).filter(|s| !s.is_empty()) {
            None => {
                let prior = g
                    .active_inflight
                    .values()
                    .flat_map(|t| t.versions.iter().cloned())
                    .collect();
                (Vec::new(), prior)
            }
            Some(cursor) => {
                self.metrics.reconnects.fetch_add(1, Ordering::Relaxed);
                let Some((epoch, seq_str)) = cursor.rsplit_once(':') else {
                    return Err(err(format!(
                        "invalid cursor '{cursor}', expected '<epoch>:<seq>'"
                    )));
                };
                let Ok(seq) = seq_str.parse::<u64>() else {
                    return Err(err(format!("invalid sequence in cursor '{cursor}'")));
                };
                if epoch != g.epoch {
                    return Err(err(format!(
                        "cursor epoch '{epoch}' does not match current epoch '{}'",
                        g.epoch
                    )));
                }
                if seq > latest {
                    return Err(err(format!(
                        "cursor seq {seq} is ahead of latest seq {latest}"
                    )));
                }
                if latest > seq && (oldest == 0 || oldest > seq.saturating_add(1)) {
                    return Err(err(format!(
                        "cursor seq {seq} evicted from bounded ring (oldest={oldest}, latest={latest})"
                    )));
                }
                let has_evicted_active_at_or_before_seq = g.evicted_active_overflowed
                    || g.evicted_active_inflight
                        .values()
                        .any(|&first_seq| first_seq <= seq);
                if has_evicted_active_at_or_before_seq || seq < g.inflight_incomplete_until_seq {
                    return Err(err(format!(
                        "in-flight tracking state incomplete for cursor seq {seq}; snapshot required"
                    )));
                }
                let prior = g.prior_inflight_at(seq);
                let replay = g.buffer.iter().filter(|e| e.seq > seq).cloned().collect();
                (replay, prior)
            }
        };

        g.reset_coalesce_active = false;
        g.idle_gap = false;
        self.idle_gap_hint.store(false, Ordering::Release);
        let rx = self.tx.subscribe();
        self.metrics
            .active_subscribers
            .fetch_add(1, Ordering::SeqCst);
        self.last_subscriber_seen_ms.store(now_ms, Ordering::SeqCst);
        drop(g);
        // Pairs with `has_recent_subscribers_or_mark_idle`'s `SeqCst` fence for linearizable subscribe + snapshot.
        std::sync::atomic::fence(Ordering::SeqCst);
        let guard = SubscriberGuard {
            metrics: Arc::clone(&self.metrics),
            last_seen: Arc::clone(&self.last_subscriber_seen_ms),
            clock: Arc::clone(&self.clock),
        };
        Ok(UsageLogSubscription {
            replay,
            prior_inflight,
            rx,
            auth_rev_rx: self.auth_rev_tx.subscribe(),
            guard,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn publish_event(
        &self,
        request_id: String,
        in_flight: bool,
        created_at_ms: i64,
        row_id: String,
        raw_row: Value,
        api_key_owner: Option<String>,
        projected_row: &Value,
        now_ms: i64,
        source_kind: PublishSource,
    ) -> Option<PublishedLogEvent> {
        let projected_json = projected_row.to_string();
        let dedup_key = if !request_id.is_empty() {
            format!("req:{request_id}")
        } else {
            format!("row:{row_id}")
        };
        let version = match self
            .dedup
            .lock()
            .accept(&dedup_key, in_flight, &projected_json)
        {
            Some(v) => v,
            None => {
                self.metrics.deduped_events.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        let approx_bytes =
            projected_json.len().saturating_mul(2) + request_id.len() + row_id.len() + 256;
        if approx_bytes > self.cfg.ring_max_bytes {
            self.metrics.missed_events.fetch_add(1, Ordering::Relaxed);
            self.reset_epoch("ring_oversized_frame");
            return None;
        }
        let published_key_name = projected_row
            .get("keyName")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let event = Arc::new(UsageLogStreamEvent {
            request_id,
            version,
            in_flight,
            created_at_ms,
            row_id,
            raw_row: Arc::new(raw_row),
            api_key_owner,
            published_key_name,
            projected_json: Arc::new(projected_json),
            approx_bytes,
        });

        let (published, tombstone_overflowed) = {
            let mut g = self.ring.lock();
            if g.evicted_active_overflowed {
                (None, true)
            } else {
                g.reset_coalesce_active = false;
                g.latest_seq = g.latest_seq.saturating_add(1);
                let seq = g.latest_seq;
                let cursor = format!("{}:{seq}", g.epoch);
                let ev = PublishedLogEvent {
                    cursor,
                    epoch: g.epoch.clone(),
                    seq,
                    published_at_ms: now_ms,
                    event,
                };
                g.record_inflight_transition(&ev, &self.cfg);
                if g.evicted_active_overflowed {
                    (None, true)
                } else {
                    g.total_bytes = g.total_bytes.saturating_add(ev.event.approx_bytes);
                    g.buffer.push_back(ev.clone());
                    g.prune(now_ms, &self.cfg);
                    self.metrics
                        .ring_len
                        .store(g.buffer.len(), Ordering::Relaxed);
                    self.metrics
                        .ring_bytes
                        .store(g.total_bytes, Ordering::Relaxed);
                    // Send while holding `ring` lock so no `subscribe()` can observe a boundary gap or dup.
                    let _ = self.tx.send(BroadcastItem::Event(ev.clone()));
                    (Some(ev), false)
                }
            }
        };
        if tombstone_overflowed {
            self.reset_epoch_coalesced("inflight_tombstone_overflow");
            return None;
        }
        let published = published?;

        self.metrics
            .published_events
            .fetch_add(1, Ordering::Relaxed);
        match source_kind {
            PublishSource::Inflight => {
                self.metrics
                    .published_inflight
                    .fetch_add(1, Ordering::Relaxed);
            }
            PublishSource::Committed => {
                self.metrics
                    .published_committed
                    .fetch_add(1, Ordering::Relaxed);
            }
            PublishSource::LiveRecentOnly => {
                self.metrics
                    .published_live_recent
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
        Some(published)
    }

    pub fn has_recent_subscribers(&self, now_ms: i64) -> bool {
        if self.subscriber_count() > 0 {
            return true;
        }
        let last = self.last_subscriber_seen_ms.load(Ordering::Acquire);
        last > 0 && now_ms.saturating_sub(last) <= self.cfg.ring_max_age_ms
    }

    /// Pairs `SeqCst` fence with `subscribe()`; re-checks under `ring.lock()` on idle transition
    /// so a concurrent `subscribe()` cannot have its cleared `idle_gap` clobbered.
    pub fn has_recent_subscribers_or_mark_idle(&self) -> bool {
        self.has_recent_subscribers_or_mark_idle_at((self.clock)())
    }

    pub fn has_recent_subscribers_or_mark_idle_at(&self, now_ms: i64) -> bool {
        std::sync::atomic::fence(Ordering::SeqCst);
        if self.has_recent_subscribers(now_ms) {
            return true;
        }
        if self.idle_gap_hint.load(Ordering::Acquire) {
            return false;
        }
        let mut g = self.ring.lock();
        if self.has_recent_subscribers(now_ms) {
            return true;
        }
        g.idle_gap = true;
        self.idle_gap_hint.store(true, Ordering::Release);
        false
    }

    pub fn mark_idle_gap(&self) {
        let _ = self.has_recent_subscribers_or_mark_idle();
    }
}
