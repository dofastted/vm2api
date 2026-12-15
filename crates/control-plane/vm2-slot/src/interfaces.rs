//! Interfaces later packages implement (architecture §8.3, §8.8). Nothing in
//! this crate calls Docker, QEMU, SSH or PG directly; the slot actor drives
//! these traits and this crate supplies the byte-exact inputs.
//!
//! **Driver layer (S3 Docker, S4 KVM, S10 cluster)**
//! * [`SlotDriver`] — container lifecycle and file pushes. `destroy` must
//!   confirm with an Engine API 404 (not "Docker unreachable") —
//!   [`crate::teardown::destroy_slot`]; `recreate_reasons` is
//!   [`crate::recreate::recreate_reasons`] (port of
//!   `vm-runtime.mjs:960/1212/2040-2126`), which never returns an image reason
//!   for an unpinned KVM runner (compat point 8, DIFFERENCES.md D10). Container
//!   specs come from [`crate::spec::build_spec`]; Engine calls go through
//!   [`crate::docker_api::DockerApi`].
//! * [`AgentTransport`] — kin-slot-agent over `kvm/agent.sock` (frames from
//!   [`crate::protocols::agent_request_line`], replies matched by id).
//! * Host identity sampling with Node's `load()` safety checks feeds
//!   [`crate::host_identity::device_identity`].
//!
//! **Store layer (vm2-store)**
//! * [`crate::vm_file::VmWriteHook`] — write-through of every vm.json write
//!   to PG `vms` (`vm_json` = full text, plus the derived columns of
//!   `buildSafeVmRowParams`); deletes go through [`VmMirror::delete`] with the
//!   persistent retry queue (`vm-db-sync.mjs:215`); startup reconcile keeps
//!   Node's rule "file missing + row present → rebuild the file" — trashed
//!   slots live outside `vms/` and their rows are deleted, so they never
//!   resurrect.
//! * [`crate::slot_code::SlotIdentityRepo`] — `slot_identities` +
//!   `settings.slot_code_seq`, inside one transaction per `ensure_slot`.
//! * [`ProxyStore`] — `proxies` rows (JSON objects, `bound_vm_id` encoded by
//!   [`crate::exit::encode_bound_vm_ids`]) and `settings.proxy_pool_config`.
//! * [`SettingsStore`] — `slot_machine_profile_pepper` (created once, ≥ 32
//!   chars, `setIfAbsent`), consumed by [`crate::machine_profile`].

use std::future::Future;

use crate::jscompat_local::json::{JsObject, JsValue};
use crate::naming::InspectInfo;
use crate::state::LifecycleOp;

/// One file projected into a slot (bytes + owner + mode), e.g. kernel.json.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Projection {
    /// Path relative to the slot's run dir / home on the host side.
    pub rel_path: String,
    pub bytes: Vec<u8>,
    pub mode: u32,
    pub owner: Option<(u32, u32)>,
}

/// Why an existing container must be rebuilt — see [`crate::recreate`].
pub use crate::recreate::RecreateReason;

/// Stop grace (`docker stop -t`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopGrace {
    Docker,
    Kvm,
}

/// Result of a confirmed teardown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destroyed {
    Removed,
    Absent,
}

/// Container driver (DockerLocal, KvmLocal, Remote).
pub trait SlotDriver: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;
    fn inspect(
        &self,
        vm: &JsValue,
    ) -> impl Future<Output = Result<Option<InspectInfo>, Self::Error>> + Send;
    /// Pure decision; implementations delegate to [`crate::recreate::recreate_reasons`].
    fn recreate_reasons(
        &self,
        current: Option<&crate::recreate::InspectedContainer>,
        desired: &crate::recreate::Desired,
        ctx: &crate::recreate::RecreateCtx<'_>,
    ) -> Result<Vec<RecreateReason>, crate::recreate::RecreateError>;
    fn ensure_running(
        &self,
        vm: &JsValue,
        recreate: bool,
    ) -> impl Future<Output = Result<InspectInfo, Self::Error>> + Send;
    fn stop(
        &self,
        vm: &JsValue,
        grace: StopGrace,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn destroy(&self, vm: &JsValue) -> impl Future<Output = Result<Destroyed, Self::Error>> + Send;
    fn exec(
        &self,
        vm: &JsValue,
        argv: &[String],
    ) -> impl Future<Output = Result<(i32, Vec<u8>, Vec<u8>), Self::Error>> + Send;
    fn push(
        &self,
        vm: &JsValue,
        files: &[Projection],
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

/// kin-slot-agent transport (custom-erofs KVM, cluster relay).
pub trait AgentTransport: Send + Sync {
    type Error: std::error::Error + Send + Sync + 'static;
    /// Send one request line, return the reply object with the same id.
    fn call(
        &self,
        line: &str,
        id: &str,
        timeout_ms: u64,
    ) -> impl Future<Output = Result<JsObject, Self::Error>> + Send;
}

/// PG `vms` mirror deletes (writes go through [`crate::vm_file::VmWriteHook`]).
pub trait VmMirror: Send + Sync {
    fn delete(&self, slot_id: &str) -> Result<(), String>;
}

/// `proxies` table + pool config.
pub trait ProxyStore: Send + Sync {
    fn load_rows(&self) -> Result<Vec<JsObject>, String>;
    /// Persist changed rows (Node `save()` diffs rows against the last write).
    fn save_rows(&self, rows: &[JsObject]) -> Result<(), String>;
    fn pool_config(&self) -> Result<JsObject, String>;
}

/// `settings` key/value access for this crate's keys.
pub trait SettingsStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<JsValue>, String>;
    /// Insert only when absent; returns the stored value (winner of a race).
    fn set_if_absent(&self, key: &str, value: JsValue) -> Result<JsValue, String>;
}

/// The lifecycle operations a panel route or background job hands to the slot actor.
pub fn op_name(op: &LifecycleOp) -> &'static str {
    match op {
        LifecycleOp::Create { .. } => "create",
        LifecycleOp::Start => "start",
        LifecycleOp::Stop => "stop",
        LifecycleOp::Recover => "recover",
        LifecycleOp::Restart => "restart",
        LifecycleOp::Reload => "reload",
        LifecycleOp::Delete => "delete",
        LifecycleOp::Reset => "reset",
        LifecycleOp::Migrate => "migrate",
    }
}
