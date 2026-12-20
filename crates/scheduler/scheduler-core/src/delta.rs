//! Deduplicating dirty-delta ring for Node single-writer persistence (`/persistence/drain`).
//!
//! Guarantees:
//! - Multiple updates to the same sticky/penalty key coalesce into one latest delta.
//! - Failed DB writes (missing `ack_batch_id`) keep un-ACKed deltas for retry.
//! - Mutations arriving AFTER a drain snapshot carry a newer `rev` and are NOT erased
//!   when the earlier `batch_id` is ACKed.

use compact_str::CompactString;
use parking_lot::Mutex;
use scheduler_proto::{
    AdmissionDelta, AdmissionKey, CredentialHealthDeleteKeyDto, DailySessionCreationDto,
    DrainResponse, NodeKey, NodePenaltyDto, PenaltyDeleteKeyDto, PersistedCredentialHealthDto,
    StickyBindingDto, StickyDeleteKeyDto, StickyResetWatermarkDto,
};
use std::collections::HashMap;

#[derive(Clone, Debug)]
enum StickyDeltaOp {
    Upsert(StickyBindingDto),
    Delete(StickyDeleteKeyDto),
}

#[derive(Clone, Debug)]
enum PenaltyDeltaOp {
    Upsert(NodePenaltyDto),
    Delete(PenaltyDeleteKeyDto),
}

#[derive(Clone, Debug)]
enum CredentialHealthDeltaOp {
    Upsert(PersistedCredentialHealthDto),
    Delete(CredentialHealthDeleteKeyDto),
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CredentialHealthKey {
    codex_grant: scheduler_proto::CodexGrant,
    node_key: NodeKey,
    axis: CompactString,
    scope_kind: CompactString,
    scope_id: CompactString,
}

#[derive(Clone, Debug)]
struct Versioned<T> {
    rev: u64,
    op: T,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct DailyCreationKey {
    platform: CompactString,
    account_key: CompactString,
    day_key: CompactString,
    session_id: CompactString,
}

#[derive(Clone, Debug)]
enum BatchMarker {
    Admission(AdmissionKey, u64),
    Sticky(StickyDeleteKeyDto, u64),
    Penalty(PenaltyDeleteKeyDto, u64),
    ResetWatermark(CompactString, u64),
    DailySessionCreation(DailyCreationKey, u64),
    CredentialHealth(CredentialHealthKey, u64),
}

#[derive(Default)]
struct DeltaState {
    next_rev: u64,
    next_batch_id: u64,
    sticky: HashMap<StickyDeleteKeyDto, Versioned<StickyDeltaOp>>,
    admission: HashMap<AdmissionKey, Versioned<AdmissionDelta>>,
    penalties: HashMap<PenaltyDeleteKeyDto, Versioned<PenaltyDeltaOp>>,
    reset_watermarks: HashMap<CompactString, Versioned<StickyResetWatermarkDto>>,
    daily_session_creations: HashMap<DailyCreationKey, Versioned<DailySessionCreationDto>>,
    credential_health: HashMap<CredentialHealthKey, Versioned<CredentialHealthDeltaOp>>,
    inflight_batches: HashMap<u64, Vec<BatchMarker>>,
}

#[derive(Default)]
pub struct DirtyDeltaRing {
    inner: Mutex<DeltaState>,
}

impl DirtyDeltaRing {
    // A standby has no write authority. Keep the counters monotonic so even
    // an ACK from a previous term cannot match the new leader's first batch.
    pub(crate) fn discard_standby_state(&self) {
        let mut state = self.inner.lock();
        *state = DeltaState {
            next_rev: state.next_rev,
            next_batch_id: state.next_batch_id,
            ..Default::default()
        };
    }

    pub fn new() -> Self {
        Self::default()
    }

    pub fn pending_count(&self) -> usize {
        let g = self.inner.lock();
        g.sticky.len()
            + g.admission.len()
            + g.penalties.len()
            + g.reset_watermarks.len()
            + g.daily_session_creations.len()
            + g.credential_health.len()
    }

    pub(crate) fn record_probe(&self, key: AdmissionKey, timestamp: u64) {
        let expires_at_ms = if timestamp == 0 {
            0
        } else {
            timestamp.saturating_add(crate::admission::PROBE_ONE_MIN_INTERVAL_MS)
        };
        self.record_admission(AdmissionDelta {
            key,
            expires_at_ms,
            link: None,
        });
    }

    pub(crate) fn record_admission(&self, mut op: AdmissionDelta) {
        let mut g = self.inner.lock();
        if matches!(op.key, AdmissionKey::Session(_))
            && let Some(old) = g.admission.get(&op.key)
        {
            op.expires_at_ms = op.expires_at_ms.max(old.op.expires_at_ms);
        }
        g.next_rev += 1;
        let rev = g.next_rev;
        g.admission.insert(op.key.clone(), Versioned { rev, op });
    }

    pub fn record_sticky_upsert(&self, dto: StickyBindingDto) {
        let key = StickyDeleteKeyDto {
            generation: 0,
            api_key_id: dto.api_key_id.clone(),
            scope_kind: dto.scope_kind,
            pool_id: dto.pool_id.clone(),
            model_family: dto.model_family,
            identity_id: dto.identity_id.clone(),
        };
        let mut g = self.inner.lock();
        if let Some(Versioned {
            op: StickyDeltaOp::Upsert(pending),
            ..
        }) = g.sticky.get(&key)
            && dto.is_older_seat_than(pending)
        {
            return;
        }
        g.next_rev += 1;
        let rev = g.next_rev;
        g.sticky.insert(
            key,
            Versioned {
                rev,
                op: StickyDeltaOp::Upsert(dto),
            },
        );
    }

    pub fn record_sticky_delete(&self, delete: StickyDeleteKeyDto) {
        // Coalesce with the pending upsert by identity, retaining the retired
        // generation on the operation even when the upsert never reached PG.
        let key = StickyDeleteKeyDto {
            generation: 0,
            ..delete.clone()
        };
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.sticky.insert(
            key,
            Versioned {
                rev,
                op: StickyDeltaOp::Delete(delete),
            },
        );
    }

    pub fn record_penalty_upsert(&self, dto: NodePenaltyDto) {
        let key = PenaltyDeleteKeyDto {
            codex_grant: dto.codex_grant.clone(),
            node_key: dto.node_key.clone(),
            model_scope: dto.model_scope.clone(),
        };
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.penalties.insert(
            key,
            Versioned {
                rev,
                op: PenaltyDeltaOp::Upsert(dto),
            },
        );
    }

    pub fn record_penalty_delete(&self, key: PenaltyDeleteKeyDto) {
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.penalties.insert(
            key.clone(),
            Versioned {
                rev,
                op: PenaltyDeltaOp::Delete(key),
            },
        );
    }

    pub fn record_reset_watermark(&self, dto: StickyResetWatermarkDto) {
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.reset_watermarks
            .entry(dto.scope_key.clone())
            .and_modify(|cur| {
                let merged_gen = cur.op.reset_generation.max(dto.reset_generation);
                let merged_ts = cur.op.updated_at_ms.max(dto.updated_at_ms);
                cur.rev = rev;
                cur.op.reset_generation = merged_gen;
                cur.op.updated_at_ms = merged_ts;
            })
            .or_insert(Versioned { rev, op: dto });
    }

    pub fn record_daily_session_creation(&self, dto: DailySessionCreationDto) {
        let key = DailyCreationKey {
            platform: dto.platform.clone(),
            account_key: dto.account_key.clone(),
            day_key: dto.day_key.clone(),
            session_id: dto.session_id.clone(),
        };
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.daily_session_creations
            .insert(key, Versioned { rev, op: dto });
    }

    pub fn record_credential_health_upsert(&self, dto: PersistedCredentialHealthDto) {
        let key = CredentialHealthKey {
            codex_grant: dto.codex_grant.clone(),
            node_key: dto.node_key.clone(),
            axis: dto.axis.clone(),
            scope_kind: dto.scope_kind.clone(),
            scope_id: dto.scope_id.clone(),
        };
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.credential_health.insert(
            key,
            Versioned {
                rev,
                op: CredentialHealthDeltaOp::Upsert(dto),
            },
        );
    }

    pub fn record_credential_health_delete(&self, key_dto: CredentialHealthDeleteKeyDto) {
        let key = CredentialHealthKey {
            codex_grant: key_dto.codex_grant.clone(),
            node_key: key_dto.node_key.clone(),
            axis: key_dto.axis.clone(),
            scope_kind: key_dto.scope_kind.clone(),
            scope_id: key_dto.scope_id.clone(),
        };
        let mut g = self.inner.lock();
        g.next_rev += 1;
        let rev = g.next_rev;
        g.credential_health.insert(
            key,
            Versioned {
                rev,
                op: CredentialHealthDeltaOp::Delete(key_dto),
            },
        );
    }

    /// Acknowledge an optional previous `ack_batch_id` and optionally drain up to `max_items`.
    pub fn drain(
        &self,
        max_items: usize,
        ack_batch_id: Option<u64>,
        ack_only: bool,
    ) -> DrainResponse {
        let mut g = self.inner.lock();

        if let Some(bid) = ack_batch_id {
            if let Some(markers) = g.inflight_batches.remove(&bid) {
                for marker in markers {
                    match marker {
                        BatchMarker::Admission(k, rev) => {
                            if g.admission.get(&k).is_some_and(|v| v.rev == rev) {
                                g.admission.remove(&k);
                            }
                        }
                        BatchMarker::Sticky(k, rev) => {
                            if g.sticky.get(&k).is_some_and(|v| v.rev == rev) {
                                g.sticky.remove(&k);
                            }
                        }
                        BatchMarker::Penalty(k, rev) => {
                            if g.penalties.get(&k).is_some_and(|v| v.rev == rev) {
                                g.penalties.remove(&k);
                            }
                        }
                        BatchMarker::ResetWatermark(k, rev) => {
                            if g.reset_watermarks.get(&k).is_some_and(|v| v.rev == rev) {
                                g.reset_watermarks.remove(&k);
                            }
                        }
                        BatchMarker::DailySessionCreation(k, rev) => {
                            if g.daily_session_creations
                                .get(&k)
                                .is_some_and(|v| v.rev == rev)
                            {
                                g.daily_session_creations.remove(&k);
                            }
                        }
                        BatchMarker::CredentialHealth(k, rev) => {
                            if g.credential_health.get(&k).is_some_and(|v| v.rev == rev) {
                                g.credential_health.remove(&k);
                            }
                        }
                    }
                }
            }
        }

        if ack_only || max_items == 0 {
            return DrainResponse {
                ok: true,
                batch_id: None,
                sticky_upserts: Vec::new(),
                sticky_deletes: Vec::new(),
                admission: Vec::new(),
                penalty_upserts: Vec::new(),
                penalty_deletes: Vec::new(),
                sticky_reset_watermarks: Vec::new(),
                daily_session_creations: Vec::new(),
                credential_health_upserts: Vec::new(),
                credential_health_deletes: Vec::new(),
                penalty_revisions: Vec::new(),
                credential_health_revisions: Vec::new(),
                remaining: g.sticky.len()
                    + g.admission.len()
                    + g.penalties.len()
                    + g.reset_watermarks.len()
                    + g.daily_session_creations.len()
                    + g.credential_health.len(),
            };
        }

        let mut sticky_upserts = Vec::new();
        let mut sticky_deletes = Vec::new();
        let mut penalty_upserts = Vec::new();
        let mut penalty_deletes = Vec::new();
        let mut sticky_reset_watermarks = Vec::new();
        let mut daily_session_creations = Vec::new();
        let mut credential_health_upserts = Vec::new();
        let mut credential_health_deletes = Vec::new();
        let mut markers = Vec::new();
        let mut taken = 0usize;

        for (k, v) in &g.sticky {
            if taken >= max_items {
                break;
            }
            match &v.op {
                StickyDeltaOp::Upsert(dto) => sticky_upserts.push(dto.clone()),
                StickyDeltaOp::Delete(dk) => sticky_deletes.push(dk.clone()),
            }
            markers.push(BatchMarker::Sticky(k.clone(), v.rev));
            taken += 1;
        }

        let mut admission = Vec::new();
        for (key, v) in g.admission.iter().take(max_items - taken) {
            admission.push(v.op.clone());
            markers.push(BatchMarker::Admission(key.clone(), v.rev));
            taken += 1;
        }

        // Drain earlier operations first even if the limit splits two aliases
        // across batches. Retain the original revision across the DTO split.
        let mut penalties: Vec<_> = g.penalties.iter().collect();
        penalties.sort_unstable_by_key(|(_, v)| v.rev);
        let mut penalty_revisions = Vec::new();
        let mut delete_revisions = Vec::new();
        for (k, v) in penalties {
            if taken >= max_items {
                break;
            }
            match &v.op {
                PenaltyDeltaOp::Upsert(dto) => {
                    penalty_upserts.push(dto.clone());
                    penalty_revisions.push(v.rev);
                }
                PenaltyDeltaOp::Delete(dk) => {
                    penalty_deletes.push(dk.clone());
                    delete_revisions.push(v.rev);
                }
            }
            markers.push(BatchMarker::Penalty(k.clone(), v.rev));
            taken += 1;
        }

        penalty_revisions.append(&mut delete_revisions);
        for (k, v) in &g.reset_watermarks {
            if taken >= max_items {
                break;
            }
            sticky_reset_watermarks.push(v.op.clone());
            markers.push(BatchMarker::ResetWatermark(k.clone(), v.rev));
            taken += 1;
        }

        for (k, v) in &g.daily_session_creations {
            if taken >= max_items {
                break;
            }
            daily_session_creations.push(v.op.clone());
            markers.push(BatchMarker::DailySessionCreation(k.clone(), v.rev));
            taken += 1;
        }

        let mut health: Vec<_> = g.credential_health.iter().collect();
        health.sort_unstable_by_key(|(_, v)| v.rev);
        let mut credential_health_revisions = Vec::new();
        for (k, v) in health {
            if taken >= max_items {
                break;
            }
            match &v.op {
                CredentialHealthDeltaOp::Upsert(dto) => {
                    credential_health_upserts.push(dto.clone());
                    credential_health_revisions.push(v.rev);
                }
                CredentialHealthDeltaOp::Delete(dk) => {
                    credential_health_deletes.push(dk.clone());
                    delete_revisions.push(v.rev);
                }
            }
            markers.push(BatchMarker::CredentialHealth(k.clone(), v.rev));
            taken += 1;
        }

        credential_health_revisions.append(&mut delete_revisions);
        let batch_id = if markers.is_empty() {
            None
        } else {
            g.next_batch_id += 1;
            let bid = g.next_batch_id;
            // Keep bounded inflight batch history in case old callers crashed without ACK.
            if g.inflight_batches.len() > 64 {
                if let Some(&oldest_bid) = g.inflight_batches.keys().min() {
                    g.inflight_batches.remove(&oldest_bid);
                }
            }
            g.inflight_batches.insert(bid, markers);
            Some(bid)
        };

        let total_pending = g.sticky.len()
            + g.admission.len()
            + g.penalties.len()
            + g.reset_watermarks.len()
            + g.daily_session_creations.len()
            + g.credential_health.len();
        DrainResponse {
            ok: true,
            batch_id,
            sticky_upserts,
            sticky_deletes,
            admission,
            penalty_upserts,
            penalty_deletes,
            sticky_reset_watermarks,
            daily_session_creations,
            credential_health_upserts,
            credential_health_deletes,
            penalty_revisions,
            credential_health_revisions,
            remaining: total_pending.saturating_sub(taken),
        }
    }
}
