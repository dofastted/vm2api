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

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait RiskReads: Send + Sync {
    fn device_get(&self, device_id: &str, now_ms: i64) -> Option<DeviceBanRecord>;
    /// Stores without an authoritative emptiness check always run matching.
    fn has_guard_records(&self) -> bool {
        true
    }
    fn has_guard_signatures(&self) -> bool {
        true
    }
    fn guard_get(&self, fingerprint: &str, now_ms: i64) -> GuardLookup;
    fn guard_nearest(
        &self,
        signature: &[u32],
        threshold: f64,
        now_ms: i64,
    ) -> Option<(GuardRecord, f64)>;
    fn cooldown_get(&self, device_id: &str, now_iso: &str) -> Option<CooldownRecord>;
}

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
