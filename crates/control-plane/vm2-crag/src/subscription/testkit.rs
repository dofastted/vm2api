//! A host for tests, in memory: its slots, their license directories and a CRAG Authority that
//! signs an H2 roster (credit, bind, release). Nothing here decides what the subscription does.

use super::{
    BoxFut, HostSubscription, ReadyOpts, RuntimeEntry, RuntimeSnapshot, SnapshotArgs,
    SubscriptionConfig, SubscriptionHost,
};
use crate::env::{HostEnv, ManualClock};
use crate::error::CragResult;
use crate::fetch::{Fetch, FetchError, FetchRequest, FetchResponse};
use crate::license::{
    ActivateOpts, HostClaims, LicenseBackend, LicenseError, LicenseView, RosterEntry, SlotLimit,
    TargetIds,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

pub(crate) const NOW_S: i64 = 1_760_000_000;
const EXPIRES_S: i64 = NOW_S + 30 * 86_400;

#[derive(Clone, Debug)]
pub(crate) enum MockFault {
    Network,
    Http(u16, Option<&'static str>),
}

#[derive(Default)]
struct State {
    slots: Vec<Value>,
    /// Slot license directories: vm id → permit.
    permits: BTreeMap<String, String>,
    /// Slots holding a permit issued for a different controller (`license_binding_mismatch`).
    foreign_permits: std::collections::BTreeSet<String>,
    /// Slots whose permit directory is temporarily unreadable (C-01 guard).
    unreadable_permits: std::collections::BTreeSet<String>,
    /// Remote nodes currently unreachable.
    offline_nodes: std::collections::BTreeSet<String>,
    /// Published remote grants: `(kind, vm_id, force)` where kind is `"cluster"` or `"kvm"`.
    published: Vec<(String, String, bool)>,
    offline: bool,
    slot_limit: u64,
    revision: u64,
    expires_s: Option<i64>,
    roster: Vec<(String, RosterEntry)>,
    issued: u64,
    calls: Vec<String>,
    /// `(action, host_id)` of every Authority call in order.
    call_hosts: Vec<(String, String)>,
    /// Host IDs owned by another machine: Authority rejects any request for them with 403 `auth_forbidden`.
    forbidden_hosts: std::collections::HashSet<String>,
    /// When true, every Authority call returns 403 `auth_forbidden` regardless of `host_id`.
    reject_all_forbidden: bool,
    /// Optional fault injected for all Authority calls (takes precedence over normal answer).
    fault: Option<MockFault>,
}

pub(crate) struct World {
    state: Mutex<State>,
    entitlement_file: PathBuf,
}

fn digest(permit: &str) -> String {
    hex::encode(Sha256::digest(permit.as_bytes()))
}

fn id(vm: &Value) -> String {
    vm["id"].as_str().unwrap().to_string()
}

/// `dataplane` is what the production host resolves: `crag`, or `wrap` for `cli-node`.
pub(crate) fn slot(id: &str, dataplane: &str, status: &str, since: i64) -> Value {
    json!({ "id": id, "status": status, "dataplane": dataplane, "since": since })
}

/// A remote cluster node slot (`runtime_type`: `"docker"` or `"kvm"`).
pub(crate) fn node_slot(
    id: &str,
    node_id: &str,
    runtime_type: &str,
    dataplane: &str,
    status: &str,
    since: i64,
) -> Value {
    json!({
        "id": id,
        "node_id": node_id,
        "runtime": { "type": runtime_type },
        "status": status,
        "dataplane": dataplane,
        "since": since,
    })
}

impl World {
    /// A fresh host with a machine id and no rights, and its subscription.
    pub(crate) fn new(
        name: &str,
        slots: Vec<Value>,
    ) -> (Arc<Self>, Arc<HostSubscription>, Arc<ManualClock>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("vm2-crag-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let machine_id = dir.join("machine-id");
        std::fs::write(&machine_id, [b'1'; 32]).unwrap();
        std::fs::set_permissions(&machine_id, std::fs::Permissions::from_mode(0o644)).unwrap();
        let world = Arc::new(Self {
            state: Mutex::new(State {
                slots,
                ..State::default()
            }),
            entitlement_file: super::files::SubPaths::new(&dir, Some(&dir)).entitlement_file,
        });
        let clock = ManualClock::new(NOW_S * 1000);
        let sub = world.process(&dir, clock.clone());
        sub.storage(true).unwrap();
        (world, sub, clock, dir)
    }

    /// One control-plane process over `dir`.
    pub(crate) fn process(
        self: &Arc<Self>,
        dir: &Path,
        clock: Arc<ManualClock>,
    ) -> Arc<HostSubscription> {
        let none = PathBuf::from("/nonexistent");
        Arc::new(
            HostSubscription::new(
                SubscriptionConfig {
                    project_root: dir.to_path_buf(),
                    kin_data_dir: Some(dir.to_path_buf()),
                    origin: crate::authority::AUTHORITY.into(),
                    sources: crate::host_id::IdentitySources {
                        machine_id_files: Some(vec![dir.join("machine-id")]),
                        net_directory: none.clone(),
                        dmi_uuid_file: none.clone(),
                        cpu_info_file: none.clone(),
                        host_id_mount: none,
                        native_machine_ids: Vec::new(),
                        containerized: false,
                    },
                },
                HostEnv::harness("seats", clock),
                self.clone(),
                self.clone(),
                self.clone(),
            )
            .unwrap(),
        )
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// The Authority now holds rights for `limit` slots of this host.
    pub(crate) fn credit(&self, limit: u64) {
        let mut s = self.state();
        s.slot_limit = limit;
        s.revision += 1;
    }

    pub(crate) fn offline(&self, offline: bool) {
        self.state().offline = offline;
    }

    pub(crate) fn forbid_host(&self, host_id: &str) {
        self.state().forbidden_hosts.insert(host_id.to_string());
    }

    pub(crate) fn reject_all_forbidden(&self, reject: bool) {
        self.state().reject_all_forbidden = reject;
    }

    pub(crate) fn set_fault(&self, fault: Option<MockFault>) {
        self.state().fault = fault;
    }

    pub(crate) fn set_expires_s(&self, expires_s: Option<i64>) {
        self.state().expires_s = expires_s;
    }

    pub(crate) fn call_hosts(&self) -> Vec<(String, String)> {
        self.state().call_hosts.clone()
    }

    pub(crate) fn clear_calls(&self) {
        let mut s = self.state();
        s.calls.clear();
        s.call_hosts.clear();
    }

    pub(crate) fn set_status(&self, vm: &str, status: &str) {
        for v in self.state().slots.iter_mut().filter(|v| v["id"] == vm) {
            v["status"] = status.into();
        }
    }

    pub(crate) fn set_node_offline(&self, node_id: &str, offline: bool) {
        let mut s = self.state();
        if offline {
            s.offline_nodes.insert(node_id.into());
        } else {
            s.offline_nodes.remove(node_id);
        }
    }

    pub(crate) fn remove_slot(&self, vm: &str) {
        let mut s = self.state();
        s.slots.retain(|v| v["id"] != vm);
        s.permits.remove(vm);
        s.foreign_permits.remove(vm);
        s.unreadable_permits.remove(vm);
    }

    pub(crate) fn set_migrating(&self, vm: &str, migrating: bool) {
        for v in self.state().slots.iter_mut().filter(|v| v["id"] == vm) {
            if migrating {
                v["slot_migration"] = json!({ "status": "running" });
            } else if let Some(o) = v.as_object_mut() {
                o.remove("slot_migration");
            }
        }
    }

    pub(crate) fn set_foreign_permit(&self, vm: &str) {
        let mut s = self.state();
        s.permits.remove(vm);
        s.foreign_permits.insert(vm.into());
    }

    pub(crate) fn set_unreadable_permit(&self, vm: &str, unreadable: bool) {
        let mut s = self.state();
        if unreadable {
            s.unreadable_permits.insert(vm.into());
        } else {
            s.unreadable_permits.remove(vm);
        }
    }

    pub(crate) fn published(&self) -> Vec<(String, String, bool)> {
        self.state().published.clone()
    }

    pub(crate) fn clear_published(&self) {
        self.state().published.clear();
    }

    pub(crate) fn slots(&self) -> Vec<Value> {
        self.state().slots.clone()
    }

    pub(crate) fn vm(&self, vm: &str) -> Value {
        self.slots().into_iter().find(|v| v["id"] == vm).unwrap()
    }

    /// The slots the Authority has a seat for.
    pub(crate) fn seated(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.state().roster.iter().map(|r| r.0.clone()).collect();
        ids.sort();
        ids
    }

    /// `action` or `action:<machine code>` of every Authority call so far.
    pub(crate) fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }

    fn claims(code: &str, host_id: &str) -> Option<HostClaims> {
        let v: Value = serde_json::from_str(code).ok()?;
        Some(HostClaims {
            version: 2,
            product: "crag-v2".into(),
            host_id: host_id.into(),
            revision: v["revision"].as_u64()?,
            issued_at: NOW_S as u64,
            expires_at: v["expires_at"].as_u64()?,
            slot_limit: SlotLimit::Count(v["slot_limit"].as_u64()?),
            roster: Some(
                v["roster"]
                    .as_array()?
                    .iter()
                    .map(|e| RosterEntry {
                        seat: e[0].as_u64().unwrap(),
                        permit_sha256: e[1].as_str().unwrap().into(),
                    })
                    .collect(),
            ),
        })
    }
}

impl State {
    fn rights(&self) -> Value {
        if self.slot_limit == 0 {
            return json!({});
        }
        let expires = self.expires_s.unwrap_or(EXPIRES_S);
        let roster: Vec<Value> = self
            .roster
            .iter()
            .map(|(_, e)| json!([e.seat, e.permit_sha256]))
            .collect();
        let code = json!({
            "revision": self.revision, "slot_limit": self.slot_limit,
            "expires_at": expires, "roster": roster,
        });
        json!({
            "entitlement": code.to_string(), "revision": self.revision,
            "expires_at": expires, "slot_limit": self.slot_limit,
        })
    }

    fn answer(&mut self, action: &str, body: &Value) -> Result<Value, (u16, &'static str)> {
        let host_id = body["host_id"].as_str().unwrap_or("");
        if self.reject_all_forbidden || self.forbidden_hosts.contains(host_id) {
            return Err((403, "auth_forbidden"));
        }
        match action {
            "bind" => {
                if self.roster.len() as u64 >= self.slot_limit {
                    return Err((409, "slot_limit_reached"));
                }
                self.issued += 1;
                let machine = body["machine_code"].as_str().unwrap().to_string();
                let permit = format!("{machine}#{}", self.issued);
                let seat = (1..)
                    .find(|n| self.roster.iter().all(|(_, e)| e.seat != *n))
                    .unwrap();
                self.roster.push((
                    machine,
                    RosterEntry {
                        seat,
                        permit_sha256: digest(&permit),
                    },
                ));
                self.revision += 1;
                let mut data = self.rights();
                data["seat"] = seat.into();
                data["slot_permit"] = permit.into();
                Ok(data)
            }
            "release" => {
                self.roster
                    .retain(|(_, e)| body["permit_sha256"] != e.permit_sha256.as_str());
                self.revision += 1;
                Ok(self.rights())
            }
            "claim-by-order" | "redeem" => {
                if self.slot_limit == 0 {
                    self.slot_limit = 2;
                }
                self.revision += 1;
                Ok(self.rights())
            }
            "recover" => Ok(json!({ "recovered": true })),
            _ => Ok(self.rights()),
        }
    }
}

impl Fetch for World {
    fn fetch(
        &self,
        request: FetchRequest,
    ) -> Pin<Box<dyn Future<Output = Result<FetchResponse, FetchError>> + Send + '_>> {
        Box::pin(async move {
            let action = request.url.rsplit('/').next().unwrap().to_string();
            let body: Value = serde_json::from_slice(&request.body.unwrap()).unwrap();
            let mut s = self.state();
            s.calls.push(match body["machine_code"].as_str() {
                Some(m) => format!("{action}:{m}"),
                None => action.clone(),
            });
            s.call_hosts.push((
                action.clone(),
                body["host_id"].as_str().unwrap_or("").to_string(),
            ));
            if let Some(fault) = s.fault.clone() {
                return match fault {
                    MockFault::Network => Err(FetchError::Connect("network unreachable".into())),
                    MockFault::Http(status, code) => {
                        let reply = match code {
                            Some(c) => json!({ "ok": false, "error": { "code": c } }),
                            None => json!({ "ok": false }),
                        };
                        Ok(FetchResponse {
                            status,
                            headers: vec![("content-type".into(), "application/json".into())],
                            body: reply.to_string().into_bytes(),
                        })
                    }
                };
            }
            let (status, reply) = if s.offline {
                (503, json!({}))
            } else {
                match s.answer(&action, &body) {
                    Ok(data) => (200, json!({ "ok": true, "data": data })),
                    Err((st, code)) => (st, json!({ "ok": false, "error": { "code": code } })),
                }
            };
            Ok(FetchResponse {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: reply.to_string().into_bytes(),
            })
        })
    }
}

impl SubscriptionHost for World {
    fn list_targets(&self) -> BoxFut<'_, CragResult<Vec<Value>>> {
        Box::pin(async { Ok(self.slots()) })
    }
    fn assert_ready<'a>(&'a self, _: &'a Value, _: ReadyOpts) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(async { Ok(true) })
    }
    fn is_subscription_slot(&self, vm: &Value) -> bool {
        vm["dataplane"] == "crag"
    }
    fn is_cli_node_slot(&self, vm: &Value) -> bool {
        vm["dataplane"] == "wrap"
    }
    fn publish_kvm_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>> {
        let vm_id = id(vm);
        let node = vm.get("node_id").and_then(Value::as_str).map(str::to_owned);
        Box::pin(async move {
            let mut s = self.state();
            if node.as_deref().is_some_and(|n| s.offline_nodes.contains(n)) {
                return Err(crate::error::CragError::new("node_not_ready", 503));
            }
            s.published.push(("kvm".into(), vm_id, force));
            Ok(true)
        })
    }
    fn block_kvm_binding<'a>(&'a self, _: &'a Value) -> BoxFut<'a, CragResult<bool>> {
        Box::pin(async { Ok(true) })
    }
    fn publish_cluster_binding<'a>(
        &'a self,
        vm: &'a Value,
        force: bool,
    ) -> BoxFut<'a, CragResult<bool>> {
        let vm_id = id(vm);
        let node = vm.get("node_id").and_then(Value::as_str).map(str::to_owned);
        Box::pin(async move {
            let mut s = self.state();
            if node.as_deref().is_some_and(|n| s.offline_nodes.contains(n)) {
                return Err(crate::error::CragError::new("node_not_ready", 503));
            }
            s.published.push(("cluster".into(), vm_id, force));
            Ok(true)
        })
    }
    fn hold_publications(&self) -> Box<dyn FnOnce() + Send> {
        Box::new(|| {})
    }
    fn forget_kvm_publications(&self) {}
    fn running_since<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Option<i64>> {
        Box::pin(async { vm["since"].as_i64() })
    }
    fn vm_lock_busy(&self, _: &str) -> bool {
        false
    }
    fn resolve_dataplane(&self, vm: &Value) -> String {
        vm["dataplane"].as_str().unwrap().into()
    }
    fn runtime_snapshot(&self, _: SnapshotArgs) -> BoxFut<'_, CragResult<RuntimeSnapshot>> {
        Box::pin(async {
            let (vms, offline_nodes) = {
                let s = self.state();
                (s.slots.clone(), s.offline_nodes.clone())
            };
            Ok(RuntimeSnapshot {
                vms: vms
                    .iter()
                    .map(|v| {
                        let node_down = v
                            .get("node_id")
                            .and_then(Value::as_str)
                            .is_some_and(|n| offline_nodes.contains(n));
                        let entry = if node_down {
                            RuntimeEntry {
                                state: "unknown".into(),
                                stopped_confirmed: false,
                                non_crag_confirmed: false,
                                ..RuntimeEntry::default()
                            }
                        } else {
                            RuntimeEntry {
                                state: v["status"].as_str().unwrap().into(),
                                stopped_confirmed: v["status"] == "stopped",
                                non_crag_confirmed: v["dataplane"] != "crag",
                                ..RuntimeEntry::default()
                            }
                        };
                        (id(v), entry)
                    })
                    .collect(),
                raw: Value::Null,
            })
        })
    }
    fn confirm_reclaimable_stop<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool> {
        let vm_id = id(vm);
        Box::pin(async move {
            let s = self.state();
            let Some(v) = s.slots.iter().find(|v| v["id"] == vm_id) else {
                return false;
            };
            let node_down = v
                .get("node_id")
                .and_then(Value::as_str)
                .is_some_and(|n| s.offline_nodes.contains(n));
            !node_down && v["status"] == "stopped"
        })
    }
}

impl LicenseBackend for World {
    fn verify_host_entitlement(
        &self,
        code: &str,
        host_id: &str,
        _: bool,
        _: Option<&Value>,
    ) -> Result<HostClaims, LicenseError> {
        Self::claims(code, host_id).ok_or_else(LicenseError::invalid)
    }
    fn target_ids(&self, _: Option<&Value>, _: bool) -> Result<TargetIds, LicenseError> {
        Ok(TargetIds {
            payload_key_id: "a".repeat(64),
            issuer_id: "b".repeat(64),
        })
    }
    /// Valid while the stored roster names the slot's permit.
    fn get_license(&self, vm: &Value, _: bool) -> LicenseView {
        let vm_id = id(vm);
        let (permit, foreign) = {
            let s = self.state();
            (
                s.permits.get(&vm_id).map(|p| digest(p)),
                s.foreign_permits.contains(&vm_id),
            )
        };
        if foreign {
            return LicenseView::failure(&vm_id, "license_binding_mismatch");
        }
        let roster = std::fs::read_to_string(&self.entitlement_file)
            .ok()
            .and_then(|c| Self::claims(&c, ""));
        match (permit, roster) {
            (Some(p), Some(c)) if c.roster().iter().any(|e| e.permit_sha256 == p) => {
                LicenseView(json!({ "valid": true, "scope": "host" }))
            }
            _ => LicenseView::failure(&vm_id, "license_required"),
        }
    }
    fn prepare_binding(&self, vm: &Value, _: bool) -> Result<String, LicenseError> {
        Ok(id(vm))
    }
    fn activate_binding(
        &self,
        vm: &Value,
        permit: &str,
        _: &ActivateOpts,
    ) -> Result<LicenseView, LicenseError> {
        let vm_id = id(vm);
        let mut s = self.state();
        s.foreign_permits.remove(&vm_id);
        s.permits.insert(vm_id, permit.into());
        Ok(LicenseView(json!({ "valid": true, "scope": "host" })))
    }
    fn release_candidate(
        &self,
        vm: &Value,
        _: Option<&str>,
        _: bool,
    ) -> Result<Option<String>, LicenseError> {
        let vm_id = id(vm);
        let s = self.state();
        if s.unreadable_permits.contains(&vm_id) {
            return Err(LicenseError::invalid());
        }
        if s.foreign_permits.contains(&vm_id) {
            return Err(LicenseError::new("license_binding_mismatch"));
        }
        Ok(s.permits.get(&vm_id).map(|p| digest(p)))
    }
    fn remove_reclaimed_permit(&self, vm: &Value, permit: &str) -> CragResult<bool> {
        let mut s = self.state();
        let held = s.permits.get(&id(vm)).is_some_and(|p| digest(p) == permit);
        if held {
            s.permits.remove(&id(vm));
        }
        Ok(held)
    }
    fn host_package_digest(&self) -> CragResult<String> {
        Ok("c".repeat(64))
    }
    fn standard_enrollment(&self, ids: &TargetIds, _: bool) -> CragResult<Map<String, Value>> {
        let mut m = Map::new();
        m.insert(
            "payload_key_id".into(),
            Value::String(ids.payload_key_id.clone()),
        );
        m.insert(
            "issuer_public_key_id".into(),
            Value::String(ids.issuer_id.clone()),
        );
        Ok(m)
    }
}
