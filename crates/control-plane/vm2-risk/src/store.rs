//! The risk state the gate reads and writes, as two traits so the gate can run against the real
//! [`RiskIndex`] / [`RiskWriter`] pair or a scripted fake (the R5 verdict-level differential test).
//!
//! The reads are what Node's gate calls on its repos (`devices.get`, `repo.get`, `repo.nearest`,
//! `cooldowns.get`); the writes are the ones `commitProtocolBlock` (intercept-gate.mjs:238) makes
//! (`cooldowns.hit`, `devices.hit`, `repo.hit`, `repo.remember`, `cooldowns.recordViolation`,
//! `devices.block`). Nothing else on the request path touches risk state.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gateway_store::vm2_risk_repo::policy_device_cooldowns::{
    CooldownRecord, ViolationInput as CooldownViolation, ViolationOutcome,
};
use gateway_store::vm2_risk_repo::refusal_device_blocks::{DeviceBanRecord, TimedBlockInput};
use gateway_store::vm2_risk_repo::refusal_guards::{GuardRecord, RememberInput};

use crate::index::{GuardLookup, RiskIndex};
use crate::writer::{Result, RiskWriter};

/// A boxed `Send` future (the write side must be object safe: the gate holds `Arc<dyn RiskStore>`).
pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The lookups of the gate (all in memory for the real store).
pub trait RiskReads: Send + Sync {
    /// `RefusalDeviceBlocksRepo.get(deviceId)`: a running timed ban.
    fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord>;
    /// Stores without an authoritative emptiness check always run matching.
    fn has_guard_records(&self) -> bool {
        true
    }
    fn has_guard_signatures(&self) -> bool {
        true
    }
    /// `RefusalGuardsRepo.get(fingerprint)`.
    fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup;
    /// `RefusalGuardsRepo.nearest(signature, threshold)`.
    fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)>;
    /// `PolicyDeviceCooldownsRepo.get(deviceId)`: the record only while cooling down.
    fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord>;
}

/// The writes of `commitProtocolBlock`. Counters are fire-and-forget (Node ignores their errors).
pub trait RiskWrites: Send + Sync {
    fn cooldown_hit(&self, device_id: &str);
    fn device_hit(&self, device_id: &str);
    fn guard_hit(&self, fingerprint: &str);
    fn guard_remember(&self, input: RememberInput) -> BoxFut<'_, Result<Option<GuardRecord>>>;
    fn cooldown_record_violation(
        &self,
        input: CooldownViolation,
    ) -> BoxFut<'_, Result<ViolationOutcome>>;
    fn device_block(&self, input: TimedBlockInput) -> BoxFut<'_, Result<Option<DeviceBanRecord>>>;
}

/// Both halves (what the gate needs).
pub trait RiskStore: RiskReads + RiskWrites {}
impl<T: RiskReads + RiskWrites + ?Sized> RiskStore for T {}

impl<T: RiskReads + ?Sized> RiskReads for Arc<T> {
    fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord> {
        (**self).device_get(device_id, now_ms)
    }
    fn has_guard_records(&self) -> bool {
        (**self).has_guard_records()
    }
    fn has_guard_signatures(&self) -> bool {
        (**self).has_guard_signatures()
    }
    fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup {
        (**self).guard_get(fingerprint, now_ms)
    }
    fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)> {
        (**self).guard_nearest(signature, threshold, now_ms)
    }
    fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord> {
        (**self).cooldown_get(device_id, now_iso)
    }
}

impl RiskReads for RiskIndex {
    fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord> {
        RiskIndex::device_get(self, device_id, now_ms)
    }
    fn has_guard_records(&self) -> bool {
        RiskIndex::has_guard_records(self)
    }
    fn has_guard_signatures(&self) -> bool {
        RiskIndex::has_guard_signatures(self)
    }
    fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup {
        RiskIndex::guard_get(self, fingerprint, now_ms)
    }
    fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)> {
        RiskIndex::guard_nearest(self, signature, threshold, now_ms)
    }
    fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord> {
        RiskIndex::cooldown_get(self, device_id, now_iso)
    }
}

impl RiskWrites for RiskWriter {
    fn cooldown_hit(&self, device_id: &str) {
        RiskWriter::cooldown_hit(self, device_id)
    }
    fn device_hit(&self, device_id: &str) {
        RiskWriter::device_hit(self, device_id)
    }
    fn guard_hit(&self, fingerprint: &str) {
        RiskWriter::guard_hit(self, fingerprint)
    }
    fn guard_remember(&self, input: RememberInput) -> BoxFut<'_, Result<Option<GuardRecord>>> {
        Box::pin(RiskWriter::guard_remember(self, input))
    }
    fn cooldown_record_violation(
        &self,
        input: CooldownViolation,
    ) -> BoxFut<'_, Result<ViolationOutcome>> {
        Box::pin(RiskWriter::cooldown_record_violation(self, input))
    }
    fn device_block(&self, input: TimedBlockInput) -> BoxFut<'_, Result<Option<DeviceBanRecord>>> {
        Box::pin(RiskWriter::device_block(self, input))
    }
}

/// The production store: reads from the writer's [`RiskIndex`], writes through its lanes.
#[derive(Clone)]
pub struct RiskBackend {
    pub writer: RiskWriter,
}

impl RiskBackend {
    pub fn new(writer: RiskWriter) -> Self {
        Self { writer }
    }
    pub fn index(&self) -> &Arc<RiskIndex> {
        self.writer.index()
    }
}

impl RiskReads for RiskBackend {
    fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord> {
        self.index().device_get(device_id, now_ms)
    }
    fn has_guard_records(&self) -> bool {
        self.index().has_guard_records()
    }
    fn has_guard_signatures(&self) -> bool {
        self.index().has_guard_signatures()
    }
    fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup {
        self.index().guard_get(fingerprint, now_ms)
    }
    fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)> {
        self.index().guard_nearest(signature, threshold, now_ms)
    }
    fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord> {
        self.index().cooldown_get(device_id, now_iso)
    }
}

impl RiskWrites for RiskBackend {
    fn cooldown_hit(&self, device_id: &str) {
        self.writer.cooldown_hit(device_id)
    }
    fn device_hit(&self, device_id: &str) {
        self.writer.device_hit(device_id)
    }
    fn guard_hit(&self, fingerprint: &str) {
        self.writer.guard_hit(fingerprint)
    }
    fn guard_remember(&self, input: RememberInput) -> BoxFut<'_, Result<Option<GuardRecord>>> {
        Box::pin(self.writer.guard_remember(input))
    }
    fn cooldown_record_violation(
        &self,
        input: CooldownViolation,
    ) -> BoxFut<'_, Result<ViolationOutcome>> {
        Box::pin(self.writer.cooldown_record_violation(input))
    }
    fn device_block(&self, input: TimedBlockInput) -> BoxFut<'_, Result<Option<DeviceBanRecord>>> {
        Box::pin(self.writer.device_block(input))
    }
}
