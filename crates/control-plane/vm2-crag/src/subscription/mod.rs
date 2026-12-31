//! Host subscription (`vm/crag-subscription.mjs`, `createCragSubscription`): one paid
//! entitlement per host (CRAGH1 = seat counter, CRAGH2 = signed roster of slot permits), the
//! Authority protocol, redemption with crash-safe intents, the seat roster (bind / release /
//! reclaim — the H2 rule: a seat is released only after a confirmed teardown), and slot-start
//! admission against the host's running-seat limit.
//!
//! Everything that touches slots, guests or package trust is behind two seams:
//! [`SubscriptionHost`] (targets, readiness, guest publication, runtime inventory, vm locks) and
//! [`crate::license::LicenseBackend`] (entitlement / permit verification and the slot license
//! directory). The panel package wires both.

pub mod admission;
pub mod files;
pub mod redeem;
pub mod rights;
pub mod roster;
pub mod seats;
pub mod status;
#[cfg(test)]
pub(crate) mod testkit;

use crate::authority::{AuthorityClient, MAX_CRAG_HOST_ENTITLEMENT_BYTES};
use crate::env::HostEnv;
use crate::error::{CragError, CragResult};
use crate::fetch::Fetch;
use crate::fsx;
use crate::host_id::IdentitySources;
use crate::license::{HostClaims, LicenseBackend};
use files::SubPaths;
use serde_json::{Map, Value};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

pub use files::DeviceIdentity;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Options of `assertReady(vm, opts)` / `isSlotEnabled(vm, opts)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadyOpts {
    pub allow_prepared: bool,
    pub reclaim: bool,
}

/// What `runtimeInventory.snapshot()` returns per slot (only the fields admission reads).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeEntry {
    pub state: String,
    pub stopped_confirmed: bool,
    pub non_crag_confirmed: bool,
    pub quota_blocked: bool,
    pub scope: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct RuntimeSnapshot {
    pub vms: Vec<(String, RuntimeEntry)>,
    /// The whole snapshot as the panel shows it (`status().runtime`).
    pub raw: Value,
}

impl RuntimeSnapshot {
    pub fn get(&self, id: &str) -> Option<&RuntimeEntry> {
        self.vms.iter().find(|(k, _)| k == id).map(|(_, v)| v)
    }
}

pub(crate) const RUNTIME_SNAPSHOT_TIMEOUT_MS: u64 = 8000;

/// Arguments of `runtimeInventory.snapshot(...)`.
#[derive(Clone, Debug, Default)]
pub struct SnapshotArgs {
    pub host_id: Option<String>,
    pub claims: Option<HostClaims>,
    pub pending: bool,
    pub host_only: bool,
    pub fresh: bool,
    pub timeout_ms: Option<u64>,
}

/// The slot side of the subscription (server.mjs:2084 wiring).
pub trait SubscriptionHost: Send + Sync {
    /// `listTargets()`.
    fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>>;
    /// `getTarget(id)`; `None` = not configured (fall back to `listTargets().find`).
    fn get_target<'a>(&'a self, id: &'a str) -> Option<BoxFut<'a, CragResult<Option<Value>>>> {
        let _ = id;
        None
    }
    /// `assertReady(vm, opts)`: `Ok(false)` = not ready; `Err(crag_subscription_target_unready)` too.
    fn assert_ready<'a>(&'a self, vm: &'a Value, opts: ReadyOpts) -> BoxFut<'a, CragResult<bool>>;
    /// `isSlotEnabled(vm, opts)`; `None` = not configured.
    fn is_slot_enabled<'a>(
        &'a self,
        vm: &'a Value,
        opts: ReadyOpts,
    ) -> Option<BoxFut<'a, CragResult<bool>>> {
        let _ = (vm, opts);
        None
    }
    /// Whether `isLocalCragSlot` is configured (server.mjs passes it).
    fn has_local_crag_slot_filter(&self) -> bool {
        false
    }
    /// `isLocalCragSlot(vm)`.
    fn is_local_crag_slot(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// Whether `isSubscriptionSlot` is configured.
    fn has_subscription_slot_filter(&self) -> bool {
        false
    }
    /// `isSubscriptionSlot(vm)`.
    fn is_subscription_slot(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// A `cli-node` slot, which an operator may switch to CRAG.
    fn is_cli_node_slot(&self, vm: &Value) -> bool {
        let _ = vm;
        false
    }
    /// Whether `isSlotEnabled` is configured.
    fn has_slot_enabled_probe(&self) -> bool {
        false
    }
    /// `publishKvmBinding(projectRoot, vm, { force })`.
    fn publish_kvm_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>>;
    /// `blockKvmBinding(projectRoot, vm)`.
    fn block_kvm_binding<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, CragResult<bool>>;
    /// `publishClusterBinding(projectRoot, vm, null, { force })`.
    fn publish_cluster_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>>;
    /// `holdKvmCragSubscriptionPublications(projectRoot)` → release.
    fn hold_publications(&self) -> Box<dyn FnOnce() + Send>;
    /// Drop this process's record of what it delivered to local KVM guests, so the next delivery
    /// checks each guest's own state (another process may have fenced it since).
    fn forget_kvm_publications(&self);
    /// When the slot's container was last started (ms), `None` when it is not confirmed running.
    fn running_since<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<i64>> {
        let _ = vm;
        Box::pin(async { None })
    }
    /// `vmLockBusy(<project>/vms/<id>.json)`.
    fn vm_lock_busy(&self, vm_id: &str) -> bool;
    /// `resolveKernelDataplane(vm, routing)`.
    fn resolve_dataplane(&self, vm: &Value) -> String;
    /// `runtimeInventory` present?
    fn has_runtime_inventory(&self) -> bool {
        true
    }
    /// `runtimeInventory.snapshot(args)`.
    fn runtime_snapshot(&self, args: SnapshotArgs) -> BoxFut<'_, CragResult<RuntimeSnapshot>>;
    /// `runtimeInventory.confirmReclaimableStop(vm)`.
    fn confirm_reclaimable_stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool>;
}

/// `createCragSubscription(options)` minus the seams.
#[derive(Clone, Debug)]
pub struct SubscriptionConfig {
    pub project_root: PathBuf,
    /// `KIN_DATA_DIR`.
    pub kin_data_dir: Option<PathBuf>,
    pub origin: String,
    pub sources: IdentitySources,
}

/// The in-flight exclusive operation (`exclusiveState`).
#[derive(Debug)]
pub(crate) struct ExclusiveState {
    pub mutating: bool,
    pub rights_settled: tokio::sync::watch::Receiver<bool>,
}

#[derive(Debug, Default)]
pub(crate) struct Inner {
    pub exclusive: Option<ExclusiveState>,
    pub runtime_reservations: std::collections::HashSet<String>,
    pub admission_waiters: u32,
    pub last_expiry_probe: Option<(String, i64)>,
    pub last_force_status_probe: i64,
    /// Running local KVM slots whose guest is not confirmed on the current host grant (#4793).
    pub kvm_sync: std::collections::BTreeMap<String, KvmSync>,
    /// Every running local KVM slot must be checked against its guest on the next retry pass
    /// (set by `recover()`: startup, leader takeover, panel resume).
    pub kvm_reconcile_due: bool,
    /// Last slot that finished or exhausted its full budget; the next pass starts after it.
    pub kvm_sync_cursor: Option<String>,
    /// Running remote cluster slots (Docker or KVM) whose latest host grant push failed or is
    /// unverified after startup/takeover.
    pub remote_sync_pending: std::collections::BTreeSet<String>,
    /// Every running remote cluster slot must be pushed on the next retry pass.
    pub remote_reconcile_due: bool,
    /// Last remote slot tried in a retry pass; the next pass starts after it.
    pub remote_sync_cursor: Option<String>,
    /// Which rights were handed to running slots without a license.
    pub seat_match: seats::SeatMatch,
}

/// Why a running local KVM slot's guest is not confirmed on the current host grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvmSyncState {
    /// Not checked since this process became leader; the guest may hold a fence left by
    /// another process.
    Unverified,
    /// The last delivery failed or did not reach the guest.
    Failed,
    /// Blocked because the slot's license was not valid; re-delivered once it is.
    Blocked,
}

impl KvmSyncState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
        }
    }
}

/// One entry of [`HostSubscription::kvm_sync_pending`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvmSync {
    pub state: KvmSyncState,
    /// The failure code (`Failed`), else the state name.
    pub code: String,
}

tokio::task_local! {
    /// `exclusiveScope` (AsyncLocalStorage): set while an exclusive work body runs.
    pub(crate) static IN_EXCLUSIVE: bool;
}

pub(crate) fn in_exclusive_scope() -> bool {
    IN_EXCLUSIVE.try_with(|v| *v).unwrap_or(false)
}

pub struct HostSubscription {
    pub(crate) env: HostEnv,
    pub(crate) paths: SubPaths,
    pub(crate) sources: IdentitySources,
    pub(crate) project_root: PathBuf,
    pub(crate) authority: AuthorityClient,
    pub(crate) host: Arc<dyn SubscriptionHost>,
    pub(crate) license: Arc<dyn LicenseBackend>,
    pub(crate) inner: Mutex<Inner>,
    /// Read-modify-write of `released-seats.json`.
    pub(crate) released_lock: Mutex<()>,
    /// Admission FIFO (`admissionQueue`).
    pub(crate) admission_queue: tokio::sync::Mutex<()>,
    /// Shared credential recovery (`credentialRecovery`).
    pub(crate) recovery_lock: tokio::sync::Mutex<()>,
    /// The in-flight expiry probe (`expiryProbe`).
    pub(crate) expiry_probe: tokio::sync::Mutex<()>,
}

impl std::fmt::Debug for HostSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostSubscription")
            .field("project_root", &self.project_root)
            .finish()
    }
}

/// `fail(code, status)` helpers used across the module.
pub(crate) fn fail(code: &str, status: u16) -> CragError {
    CragError::new(code, status)
}
pub(crate) fn invalid_rights() -> CragError {
    fail("crag_subscription_invalid_entitlement", 502)
}
pub(crate) fn host_package_unready() -> CragError {
    fail("crag_subscription_host_package_unready", 409)
}
pub(crate) fn host_package_changed() -> CragError {
    fail("crag_subscription_host_package_changed", 409)
}
pub(crate) fn host_identity_changed() -> CragError {
    fail("crag_subscription_host_identity_changed", 409)
}
pub(crate) fn sync_pending() -> CragError {
    fail("crag_subscription_sync_pending", 409)
}
pub(crate) fn target_unready() -> CragError {
    fail("crag_subscription_target_unready", 409)
}

/// `isDigest(value)`: 64 lower-case hex.
pub fn is_digest(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `validOrderId(value)`: `/^[0-9a-zA-Z_-]{1,64}$/`.
pub fn valid_order_id(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl HostSubscription {
    pub fn new(
        cfg: SubscriptionConfig,
        env: HostEnv,
        fetch: Arc<dyn Fetch>,
        host: Arc<dyn SubscriptionHost>,
        license: Arc<dyn LicenseBackend>,
    ) -> CragResult<Self> {
        let authority = AuthorityClient::new(&cfg.origin, fetch)?;
        Ok(Self {
            paths: SubPaths::new(&cfg.project_root, cfg.kin_data_dir.as_deref()),
            sources: cfg.sources,
            project_root: cfg.project_root,
            env,
            authority,
            host,
            license,
            inner: Mutex::new(Inner {
                // A new process knows nothing about the local KVM guests or remote cluster slots
                // it did not deliver to.
                kvm_reconcile_due: true,
                remote_reconcile_due: true,
                ..Inner::default()
            }),
            released_lock: Mutex::new(()),
            admission_queue: tokio::sync::Mutex::new(()),
            recovery_lock: tokio::sync::Mutex::new(()),
            expiry_probe: tokio::sync::Mutex::new(()),
        })
    }

    pub fn paths(&self) -> &SubPaths {
        &self.paths
    }
    pub fn env(&self) -> &HostEnv {
        &self.env
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn exclusive_active(&self) -> bool {
        self.lock().exclusive.is_some()
    }

    /// `recoverCredential(hostId)`: prove ownership with the stored entitlement and have the
    /// Authority replace a lost/rejected credential. `Ok(None)` = nothing to prove it with.
    /// Concurrent callers share one recovery (`credentialRecovery`).
    pub async fn recover_credential(&self, host_id: &str) -> CragResult<Option<String>> {
        let _guard = self.recovery_lock.lock().await;
        let entitlement = self.load(
            &self.paths.entitlement_file,
            Some(0o644),
            MAX_CRAG_HOST_ENTITLEMENT_BYTES as u64,
            None,
        )?;
        let Some(entitlement) = entitlement else {
            return Ok(None);
        };
        let replacement = crate::js::b64url(&self.env.random_bytes(32));
        let mut extra = Map::new();
        extra.insert("entitlement".into(), Value::String(entitlement));
        self.authority
            .call("recover", host_id, Some(&replacement), Some(&extra))
            .await?;
        fsx::publish(
            &self.env,
            &self.paths.key_file,
            replacement.as_bytes(),
            0o600,
            false,
        )?;
        Ok(Some(replacement))
    }

    /// `ensureCredential(hostId)`.
    pub async fn ensure_credential(&self, host_id: &str) -> CragResult<()> {
        if self.key_file_present()? || !self.host_file_present()? {
            return Ok(());
        }
        self.recover_credential(host_id).await.map(|_| ())
    }

    /// `authority(action, hostId, key, extra, allowRecovery)`: one Authority call; on
    /// `auth_forbidden` with a key, recover the credential once and retry once.
    pub async fn authority(
        &self,
        action: &str,
        host_id: &str,
        key: Option<&str>,
        extra: Option<&Map<String, Value>>,
        allow_recovery: bool,
    ) -> CragResult<Value> {
        let mut error = match self.authority.call(action, host_id, key, extra).await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if error.code == "auth_forbidden" && allow_recovery && key.is_some_and(|k| !k.is_empty()) {
            let replacement = match self.recover_credential(host_id).await {
                Ok(r) => r,
                Err(recovery_error) => {
                    error.recovery = Some(
                        match recovery_error.code.as_str() {
                            "auth_forbidden" => "host_id_collision",
                            "crag_subscription_authority_unavailable" => "unavailable",
                            _ => "failed",
                        }
                        .to_string(),
                    );
                    return Err(error);
                }
            };
            if let Some(r) = replacement {
                return Box::pin(self.authority(action, host_id, Some(&r), extra, false)).await;
            }
            error.recovery = Some("not_activated".into());
        }
        Err(error)
    }

    /// `exclusive(work, { blockBefore })`: one host-rights operation at a time (a second one is
    /// refused with 409 `crag_subscription_busy`, not queued). KVM guest publication is held for
    /// the body; afterwards every running local KVM binding is re-delivered.
    pub async fn exclusive<T, F, Fut>(&self, block_before: bool, work: F) -> CragResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = CragResult<T>>,
    {
        let (settle_rights_tx, rights_rx) = tokio::sync::watch::channel(false);
        {
            let mut g = self.lock();
            if g.exclusive.is_some() {
                return Err(fail("crag_subscription_busy", 409));
            }
            g.exclusive = Some(ExclusiveState {
                mutating: true,
                rights_settled: rights_rx,
            });
        }
        let release = self.host.hold_publications();
        let result = IN_EXCLUSIVE
            .scope(true, async {
                if block_before {
                    self.block_kvm_bindings().await?;
                }
                work().await
            })
            .await;
        release();
        if let Some(st) = self.lock().exclusive.as_mut() {
            st.mutating = false;
        }
        let _ = settle_rights_tx.send(true);
        let mut failure = result.as_ref().err().cloned();
        if let Err(e) = self.restore_kvm_bindings().await {
            failure.get_or_insert(e);
        }
        let _ = self.push_remote_online_bindings().await;
        self.lock().exclusive = None;
        match failure {
            Some(e) => Err(e),
            None => result,
        }
    }

    /// `listTargets()` + `getTarget(id)` fallback.
    pub(crate) async fn find_target(&self, id: &str) -> CragResult<Option<Value>> {
        if let Some(f) = self.host.get_target(id) {
            return f.await;
        }
        let all = self.host.list_targets().await?;
        Ok(all
            .into_iter()
            .find(|vm| vm.get("id").and_then(Value::as_str) == Some(id)))
    }
}

/// `vm.id` as a string ("" when absent).
pub(crate) fn vm_id(vm: &Value) -> &str {
    vm.get("id").and_then(Value::as_str).unwrap_or("")
}

/// `vm.node_id` truthy.
pub(crate) fn vm_node(vm: &Value) -> bool {
    crate::js::truthy(vm.get("node_id"))
}

/// `isKvmRuntime(vm)` (runtime-kind.mjs): `vm.runtime.type || vm.runtime_type` normalizes to `kvm`
/// (`kvm` / `qemu` / `libvirt`).
pub fn is_kvm_runtime(vm: &Value) -> bool {
    let pick = |v: Option<&Value>| -> Option<String> {
        v.filter(|x| crate::js::truthy(Some(x))).map(|x| match x {
            Value::String(s) => s.clone(),
            other => crate::js::stringify(other),
        })
    };
    let raw = pick(vm.get("runtime").and_then(|r| r.get("type")))
        .or_else(|| pick(vm.get("runtime_type")))
        .unwrap_or_default();
    matches!(
        crate::host_id::js_trim(&raw).to_lowercase().as_str(),
        "kvm" | "qemu" | "libvirt"
    )
}

/// `isValidVmId(id)` (vm-file.mjs:32).
pub fn is_valid_vm_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && !is_reserved_vm_id(id)
}

/// `isReservedVmId(id)`.
pub fn is_reserved_vm_id(id: &str) -> bool {
    let s = id.to_lowercase();
    s.is_empty()
        || ["active", "create", "create-options", "import", "package"].contains(&s.as_str())
        || s.ends_with("-chat")
}

/// `isCragOrderVmId(id)`.
pub fn is_crag_order_vm_id(id: &str) -> bool {
    id.encode_utf16().count() <= 131 && is_valid_vm_id(id)
}

pub(crate) fn vm_status(vm: &Value) -> &str {
    vm.get("status").and_then(Value::as_str).unwrap_or("")
}
