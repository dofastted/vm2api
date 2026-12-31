//! Admission against the host rights (`crag-subscription.mjs:1088-1318`, `:1862-1918`):
//! slot-start admission against the running-seat limit (`withRuntimeAdmission`), per-request
//! admission of a host-bound slot (`admitOnce` / `admitInference`), the expired-entitlement
//! refresh, and the forced resync of one slot after CRAG reports `license_invalid`.

use super::rights::{Confirmed, Previous};
use super::{
    HostSubscription, SnapshotArgs, in_exclusive_scope, invalid_rights, is_kvm_runtime, vm_id,
    vm_node, vm_status,
};
use crate::error::{CragError, CragResult};
use crate::fsx;
use crate::license::denied_result;
use serde_json::{Value, json};
use std::future::Future;
use std::time::Duration;

const USAGE_UNVERIFIED_MESSAGE: &str =
    "暂时无法核对宿主机 CRAG 运行额度，请刷新订阅或确认槽位状态后重试。";
const OVER_QUOTA_MESSAGE: &str =
    "宿主订阅的运行槽位已满，无法启动此 CRAG 槽位。请释放运行名额或增加订阅额度。";
const MAX_EXCLUSIVE_WAIT_MS: i64 = 15_000;

/// The admitted start the current task is running (`withCragRuntimeAdmission`'s `lifecycle`
/// AsyncLocalStorage, slot-runtime-admission.mjs:5).
#[derive(Clone, Debug)]
struct AdmittedStart {
    owner: usize,
    id: String,
}

tokio::task_local! {
    static ADMITTED_START: AdmittedStart;
}
const REBINDABLE: [&str; 4] = [
    "license_required",
    "license_crag_host_over_quota",
    "license_payload_key_mismatch",
    "license_binding_mismatch",
];

/// `usageUnverified({ retryable, retryAfterSeconds })`.
pub fn usage_unverified(retryable: bool, retry_after: i64) -> Value {
    let mut d = denied_result(
        "license_crag_host_usage_unverified",
        USAGE_UNVERIFIED_MESSAGE,
    );
    if !retryable {
        return d;
    }
    d["body"]["error"]["details"] = json!({ "retryable": true });
    if retry_after > 0 {
        d["retryAfterSec"] = json!(retry_after);
    }
    d
}

fn over_quota() -> Value {
    denied_result("license_crag_host_over_quota", OVER_QUOTA_MESSAGE)
}

/// `runtimeDenial(denial)`.
fn runtime_denial(d: &Value) -> Value {
    json!({ "ok": false, "status": d["status"], "code": d["body"]["error"]["code"], "error": d["body"]["error"]["message"] })
}

/// Result of `admitOnce`.
#[derive(Clone, Debug, PartialEq)]
pub enum Admit {
    /// `null`: the request may proceed.
    Allowed,
    /// A `cragLicenseDeniedResult`-shaped denial.
    Denied(Value),
    /// `EXCLUSIVE_BUSY`.
    ExclusiveBusy,
}

/// `admissionWaiters--` (crag-subscription.mjs:1223 `finally`), cancellation included.
struct WaiterGuard<'a>(&'a HostSubscription);

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut g = self.0.lock();
        g.admission_waiters = g.admission_waiters.saturating_sub(1);
    }
}

/// `if (reserved) runtimeReservations.delete(vm.id)` (crag-subscription.mjs:1228 `finally`),
/// cancellation included. `reserved` is set by `admit_start` once it took the seat.
struct ReservationGuard<'a> {
    sub: &'a HostSubscription,
    id: String,
    reserved: bool,
}

impl Drop for ReservationGuard<'_> {
    fn drop(&mut self) {
        if self.reserved {
            self.sub.lock().runtime_reservations.remove(&self.id);
        }
    }
}

impl HostSubscription {
    /// `refreshExpired(hostId, previous, background, { forceStatusCheck })`.
    pub async fn refresh_expired(
        &self,
        host_id: &str,
        previous: Option<Previous>,
        background: bool,
        force: bool,
    ) -> CragResult<Option<Confirmed>> {
        let Some(previous) = previous else {
            return Ok(None);
        };
        let as_confirmed = |p: &Previous| Confirmed {
            code: p.code.clone(),
            claims: p.claims.clone(),
            rights: None,
        };
        if !force && (previous.claims.expires_at as i64).saturating_mul(1000) > self.env.now_ms() {
            return Ok(Some(as_confirmed(&previous)));
        }
        let key = self.credential(host_id, false)?;
        let remote = self
            .authority("status", host_id, Some(&key), None, true)
            .await?;
        let confirmed = self.verify_rights(host_id, &remote, Some(&previous), None)?;
        if background {
            if self.exclusive_active() {
                return Ok(None);
            }
            let after = self.read_local_rights()?;
            if !(after.host_id == host_id
                && !after.pending
                && after.previous.as_ref().map(|p| &p.code) == Some(&previous.code))
            {
                return Ok(None);
            }
        }
        if confirmed.code == previous.code {
            return Ok(Some(confirmed));
        }
        if self.current(host_id, None)?.map(|c| c.code) != Some(previous.code.clone()) {
            return Err(invalid_rights());
        }
        self.check_no_intent()?;
        fsx::publish(
            &self.env,
            &self.paths.entitlement_file,
            confirmed.code.as_bytes(),
            0o644,
            false,
        )?;
        if !in_exclusive_scope() {
            self.sync_online_bindings(false).await?;
        }
        Ok(Some(confirmed))
    }

    /// `refreshExpiredEntitlement({ forceStatusCheck })` (the 15 s leader loop and the forced
    /// check before a slot resync). Concurrent callers coalesce onto one probe.
    pub async fn refresh_expired_entitlement(&self, force: bool) -> CragResult<Option<Confirmed>> {
        let Ok(_probe) = self.expiry_probe.try_lock() else {
            let _wait = self.expiry_probe.lock().await;
            return Ok(None);
        };
        if self.exclusive_active() || !fsx::exists(&self.paths.entitlement_file) {
            return Ok(None);
        }
        let local = self.read_local_rights()?;
        let now = self.env.now_ms();
        let (Some(claims), false) = (local.claims.as_ref(), local.pending) else {
            return Ok(None);
        };
        let code = local
            .previous
            .as_ref()
            .map(|p| p.code.clone())
            .unwrap_or_default();
        {
            let mut g = self.lock();
            if force {
                if now < g.last_force_status_probe {
                    return Ok(None);
                }
                g.last_force_status_probe = now + 10_000;
            } else {
                if (claims.expires_at as i64).saturating_mul(1000) > now {
                    return Ok(None);
                }
                if g.last_expiry_probe
                    .as_ref()
                    .is_some_and(|(c, until)| *c == code && now < *until)
                {
                    return Ok(None);
                }
                g.last_expiry_probe = Some((code, now + 30_000));
            }
        }
        let confirmed = self
            .refresh_expired(&local.host_id, local.previous.clone(), true, force)
            .await?;
        if confirmed.is_none() && !force {
            self.lock().last_expiry_probe = None;
        }
        Ok(confirmed)
    }

    /// A slot that gave its seat back by stopping takes one again when it is started, whoever
    /// starts it: `code` (its license check) is one a new seat repairs.
    pub fn rebinds_on_start(&self, id: &str, code: &str) -> bool {
        REBINDABLE.contains(&code) && self.released_by_stop(id)
    }

    fn deny_runtime_license(lic: &crate::license::LicenseView) -> Value {
        json!({ "ok": false, "status": 403, "code": lic.code(), "error": lic.message() })
    }

    /// `withRuntimeAdmission(vm, { install, bindSubscription }, start)`: start a host-bound CRAG
    /// slot only while the running seats stay within the signed limit; reserve the seat for the
    /// duration of `start`.
    ///
    /// A slot whose seat was released when it stopped takes a free seat again as if
    /// `bind_subscription` were set.
    ///
    /// Includes `withCragRuntimeAdmission`'s re-entry rule (slot-runtime-admission.mjs:14-29):
    /// a call made from inside an admitted `start` of the same subscription and the same slot
    /// (the installer's switch → the slot start → its kernel launch, or the CRAG rollback's
    /// restart of the original version) runs `start` directly instead of being refused by its
    /// own reservation (`crag_slot_start_busy`). Only that task's own chain re-enters; any other
    /// task starting the same slot still meets the reservation, and another slot is admitted
    /// (seat limit included) as usual. CRAGFIX 12-12: before this, every `crag-update` /
    /// first CRAG install refused itself and its rollback.
    pub async fn with_runtime_admission<F, Fut>(
        &self,
        vm: &Value,
        install: bool,
        bind_subscription: bool,
        start: F,
    ) -> Value
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Value>,
    {
        let id = vm_id(vm).to_string();
        if self.inside_admitted_start(&id) {
            return start().await;
        }
        if !self.host.has_runtime_inventory() {
            return self.admitted_start(&id, start).await;
        }
        let prefer = !install;
        let lic = self.license.get_license(vm, prefer);
        if lic.valid() && lic.scope() != Some("host") {
            return self.admitted_start(&id, start).await;
        }
        let rebind = |c: Option<&str>| c.is_some_and(|c| REBINDABLE.contains(&c));
        let rebinds = lic
            .code()
            .is_some_and(|c| !lic.valid() && self.rebinds_on_start(&id, c));
        if !lic.valid() && !rebinds && !((bind_subscription || install) && rebind(lic.code())) {
            return Self::deny_runtime_license(&lic);
        }
        {
            let mut g = self.lock();
            if g.admission_waiters >= 32 {
                return json!({ "ok": false, "status": 409, "code": "crag_subscription_busy", "error": "CRAG 启动操作繁忙，请稍后重试。" });
            }
            g.admission_waiters += 1;
        }
        // Node releases both in `finally` (crag-subscription.mjs:1223 / :1228); here the guards
        // also release them when this future is dropped (a request whose client went away), or a
        // cancelled start would keep the slot reserved (`crag_slot_start_busy` for every later
        // start of it, the watchdog's included) and the waiter count would creep up to 32.
        let waiting = WaiterGuard(self);
        let mut reservation = ReservationGuard {
            sub: self,
            id: id.clone(),
            reserved: false,
        };
        let denial: Option<Value> = {
            let _queue = self.admission_queue.lock().await;
            let r = self
                .admit_start(
                    vm,
                    prefer,
                    install,
                    bind_subscription,
                    &mut reservation.reserved,
                )
                .await;
            drop(waiting);
            match r {
                Ok(d) => d,
                Err(e) => {
                    if crate::authority::authority_error_status(&e.code).is_some()
                        || e.code.starts_with("crag_subscription_")
                    {
                        Some(
                            json!({ "ok": false, "status": e.status.unwrap_or(409), "code": e.code, "error": e.message }),
                        )
                    } else {
                        tracing::warn!(target: "crag-admission", vm = %id, code = %e.code, "start admission failed");
                        let mut d = runtime_denial(&usage_unverified(false, 0));
                        d["cause"] = json!({ "code": e.code, "message": e.message.chars().take(300).collect::<String>() });
                        Some(d)
                    }
                }
            }
        };
        let out = match denial {
            Some(d) => d,
            None => self.admitted_start(&id, start).await,
        };
        drop(reservation);
        out
    }

    /// The identity `withCragRuntimeAdmission` compares (`current.admission === admission`):
    /// this subscription instance (one per process).
    fn admission_owner(&self) -> usize {
        self as *const Self as usize
    }

    /// `current?.active && current.admission === admission && current.id === vm.id`.
    fn inside_admitted_start(&self, id: &str) -> bool {
        !id.is_empty()
            && ADMITTED_START
                .try_with(|s| s.owner == self.admission_owner() && s.id == id)
                .unwrap_or(false)
    }

    /// `lifecycle.run({ admission, id, active: true }, start)`: run an admitted `start` with the
    /// re-entry marker set for its own task. A task spawned from inside does not inherit it
    /// (tokio task-locals are per task), which is the narrower half of Node's rule (its
    /// `active = false` in `finally` stops detached continuations after the start returns).
    async fn admitted_start<F, Fut>(&self, id: &str, start: F) -> Value
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Value>,
    {
        if id.is_empty() {
            return start().await;
        }
        let scope = AdmittedStart {
            owner: self.admission_owner(),
            id: id.to_string(),
        };
        ADMITTED_START.scope(scope, start()).await
    }

    async fn admit_start(
        &self,
        vm: &Value,
        prefer: bool,
        install: bool,
        bind_subscription: bool,
        reserved: &mut bool,
    ) -> CragResult<Option<Value>> {
        let rights = self.read_local_rights()?;
        let checked = self.license.get_license(vm, prefer);
        // Read after the license: a stop may have released the seat since the caller looked.
        let bind_subscription = bind_subscription
            || checked
                .code()
                .is_some_and(|c| !checked.valid() && self.rebinds_on_start(vm_id(vm), c));
        let needs_binding =
            REBINDABLE.contains(&checked.code().unwrap_or("")) && (bind_subscription || install);
        if !checked.valid() && !needs_binding {
            return Ok(Some(Self::deny_runtime_license(&checked)));
        }
        if checked.valid() && checked.scope() != Some("host") {
            return Ok(None);
        }
        if rights.claims.is_none() && needs_binding {
            return Ok(Some(
                json!({ "ok": false, "status": 403, "code": "license_required", "error": checked.message() }),
            ));
        }
        self.assert_active(rights.previous.as_ref())?;
        let claims = rights.claims.clone().ok_or_else(CragError::unavailable)?;
        let id = vm_id(vm).to_string();
        if self.lock().runtime_reservations.contains(&id) {
            return Ok(Some(
                json!({ "ok": false, "status": 409, "code": "crag_slot_start_busy", "error": "此 CRAG 槽位正在启动或更新。" }),
            ));
        }
        let runtime = self
            .host
            .runtime_snapshot(SnapshotArgs {
                host_id: Some(rights.host_id.clone()),
                claims: Some(claims.clone()),
                pending: rights.pending,
                host_only: true,
                fresh: true,
                timeout_ms: Some(super::RUNTIME_SNAPSHOT_TIMEOUT_MS),
            })
            .await?;
        if !rights.unchanged(&self.read_local_rights()?) {
            return Ok(Some(runtime_denial(&usage_unverified(false, 0))));
        }
        let mut occupying: std::collections::HashSet<String> =
            self.lock().runtime_reservations.clone();
        let mut uncertain = false;
        for (vid, entry) in &runtime.vms {
            if *vid == id || entry.scope == "independent" || entry.quota_blocked {
                continue;
            }
            if entry.state == "running" {
                occupying.insert(vid.clone());
            } else if !entry.stopped_confirmed && !entry.non_crag_confirmed {
                occupying.insert(vid.clone());
                uncertain = true;
            }
        }
        let limit: Option<u64> = if claims.roster.is_some() {
            Some(claims.slot_limit.h2_cap())
        } else {
            match claims.slot_limit {
                crate::license::SlotLimit::Unlimited => None,
                crate::license::SlotLimit::Count(n) => Some(n),
            }
        };
        let already_running = runtime.get(&id).is_some_and(|e| e.state == "running");
        if !already_running && limit.is_some_and(|l| occupying.len() as u64 >= l) {
            return Ok(Some(runtime_denial(&if uncertain {
                usage_unverified(false, 0)
            } else {
                over_quota()
            })));
        }
        self.lock().runtime_reservations.insert(id.clone());
        *reserved = true;
        if !needs_binding || install || !bind_subscription {
            return Ok(None);
        }
        let previous = rights.previous.clone();
        let host_id = rights.host_id.clone();
        self.exclusive(false, move || async move {
            let prior = self.read_roster_intent()?;
            if prior.as_ref().is_some_and(|p| {
                p.get("action").and_then(Value::as_str) == Some("bind")
                    && !p.contains_key("reissue")
            }) {
                self.clear_roster_intent()?;
            }
            let current = self.read_local_rights()?;
            if current.previous.as_ref().map(|p| &p.code) != previous.as_ref().map(|p| &p.code) {
                return Err(super::sync_pending());
            }
            let prev = previous.ok_or_else(CragError::unavailable)?;
            let pk = self.license.target_ids(Some(vm), true)?.payload_key_id;
            self.bind_for_start(vm, &prev, &host_id, &pk, false, Some(runtime))
                .await?;
            Ok(())
        })
        .await?;
        Ok(None)
    }

    fn live_crag(&self, vm: &Value, health: Option<&Value>) -> bool {
        let variant = health.and_then(|h| h.get("runtime_variant"));
        let live = variant.and_then(Value::as_str) == Some("crag-v2")
            || (variant.is_none_or(Value::is_null)
                && health
                    .and_then(|h| h.get("dataplane"))
                    .and_then(Value::as_str)
                    == Some("crag"));
        live || self.host.resolve_dataplane(vm) == "crag"
    }

    /// `admitOnce({ vm, routing, health })`.
    pub async fn admit_once(&self, vm: &Value, health: Option<&Value>) -> Admit {
        if vm_id(vm).is_empty() || !self.live_crag(vm, health) {
            return Admit::Allowed;
        }
        let host_id = self.identity().ok();
        match self.admit_once_inner(vm, host_id.as_deref()).await {
            Ok(a) => a,
            Err(_) => Admit::Denied(usage_unverified(false, 0)),
        }
    }

    async fn admit_once_inner(&self, vm: &Value, host_id: Option<&str>) -> CragResult<Admit> {
        let local_kvm = !vm_node(vm) && is_kvm_runtime(vm);
        if self.license.release_candidate(vm, host_id, true)?.is_none() {
            if is_kvm_runtime(vm)
                && vm_status(vm) == "running"
                && self.license.get_license(vm, true).valid()
            {
                let published = self.host.publish_kvm_binding(vm, false).await?;
                if !published && local_kvm {
                    return Ok(Admit::Denied(usage_unverified(false, 0)));
                }
            }
            return Ok(Admit::Allowed);
        }
        let rights = self.read_local_rights()?;
        if rights.claims.is_none() {
            return Ok(Admit::Denied(usage_unverified(false, 0)));
        }
        if local_kvm && self.lock().exclusive.as_ref().is_some_and(|e| e.mutating) {
            return Ok(Admit::ExclusiveBusy);
        }
        let lic = self.license.get_license(vm, true);
        if !lic.valid() {
            if local_kvm {
                let _ = self.host.block_kvm_binding(vm).await;
            }
            return Ok(Admit::Denied(denied_result(
                lic.code().unwrap_or("license_invalid"),
                lic.message(),
            )));
        }
        if lic.scope() != Some("host") {
            return Ok(Admit::Denied(usage_unverified(false, 0)));
        }
        if local_kvm {
            match self.host.publish_kvm_binding(vm, false).await {
                Ok(true) => {}
                Ok(false) => return Ok(Admit::Denied(usage_unverified(false, 0))),
                Err(_) => {
                    return Ok(Admit::Denied(denied_result(
                        "license_crag_kvm_sync_failed",
                        "KVM 槽授权未同步，请检查 guest 状态后重试。",
                    )));
                }
            }
            if !rights.unchanged(&self.read_local_rights()?) {
                return Ok(Admit::Denied(usage_unverified(false, 0)));
            }
        }
        if vm_node(vm) && vm_status(vm) == "running" {
            let r = if is_kvm_runtime(vm) {
                self.host.publish_kvm_binding(vm, false).await
            } else {
                self.host.publish_cluster_binding(vm, false).await
            };
            match r {
                Ok(false) => return Ok(Admit::Denied(usage_unverified(false, 0))),
                Ok(true) => {}
                Err(_) => {
                    return Ok(Admit::Denied(denied_result(
                        "license_crag_slot_sync_failed",
                        "槽位授权未同步，请检查槽位连接后重试。",
                    )));
                }
            }
            if !rights.unchanged(&self.read_local_rights()?) {
                return Ok(Admit::Denied(usage_unverified(false, 0)));
            }
        }
        Ok(Admit::Allowed)
    }

    fn exclusive_wait_budget_ms(&self, slot_wait_deadline_ms: Option<i64>) -> i64 {
        match slot_wait_deadline_ms {
            None => MAX_EXCLUSIVE_WAIT_MS,
            Some(d) => {
                let remaining = d - self.env.now_ms();
                if remaining > 0 {
                    MAX_EXCLUSIVE_WAIT_MS.min(remaining)
                } else {
                    MAX_EXCLUSIVE_WAIT_MS
                }
            }
        }
    }

    /// Wait (bounded) until the in-flight exclusive operation settled the rights.
    async fn rights_settled_within(&self, budget_ms: i64) -> bool {
        let rx = self
            .lock()
            .exclusive
            .as_ref()
            .map(|e| e.rights_settled.clone());
        let Some(mut rx) = rx else { return true };
        if budget_ms <= 0 {
            return false;
        }
        let wait = async {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_millis(budget_ms as u64), wait)
            .await
            .is_ok()
    }

    /// `admitInference({ vm, routing, health, slotWaitDeadlineMs })`: an operation still changing
    /// the host rights is waited for (bounded by the request's slot budget), once.
    pub async fn admit_inference(
        &self,
        vm: &Value,
        health: Option<&Value>,
        slot_wait_deadline_ms: Option<i64>,
    ) -> Admit {
        let first = self.admit_once(vm, health).await;
        if first != Admit::ExclusiveBusy {
            return first;
        }
        if in_exclusive_scope() {
            return Admit::Denied(usage_unverified(false, 0));
        }
        let budget = self.exclusive_wait_budget_ms(slot_wait_deadline_ms);
        let retry_after = ((budget + 999) / 1000).max(1);
        if !self.rights_settled_within(budget).await {
            return Admit::Denied(usage_unverified(true, retry_after));
        }
        match self.admit_once(vm, health).await {
            Admit::ExclusiveBusy => Admit::Denied(usage_unverified(true, retry_after)),
            other => other,
        }
    }

    /// `resyncSlotBinding({ vm, routing, health, slotWaitDeadlineMs })` → `{ ok, reason }`.
    pub async fn resync_slot_binding(
        &self,
        vm: &Value,
        health: Option<&Value>,
        slot_wait_deadline_ms: Option<i64>,
    ) -> Value {
        if vm_id(vm).is_empty() {
            return json!({ "ok": false, "reason": "missing_vm" });
        }
        if !self.live_crag(vm, health) {
            return json!({ "ok": false, "reason": "not_crag" });
        }
        let mutating = self.lock().exclusive.as_ref().is_some_and(|e| e.mutating);
        if mutating && !in_exclusive_scope() {
            let budget = self.exclusive_wait_budget_ms(slot_wait_deadline_ms);
            if !self.rights_settled_within(budget).await {
                return json!({ "ok": false, "reason": "exclusive_busy" });
            }
        }
        let _ = self.refresh_expired_entitlement(true).await;
        let host_id = self.identity().ok();
        let local_kvm = !vm_node(vm) && is_kvm_runtime(vm);
        let host_sub = host_id.is_some()
            && self
                .license
                .release_candidate(vm, host_id.as_deref(), true)
                .map(|p| p.is_some())
                .unwrap_or(false);
        let lic = self.license.get_license(vm, true);
        if !lic.valid() {
            if local_kvm && host_sub {
                let _ = self.host.block_kvm_binding(vm).await;
            }
            return json!({ "ok": false, "reason": lic.code().unwrap_or("license_invalid") });
        }
        let r: CragResult<Value> = async {
            if local_kvm {
                let synced = self.host.publish_kvm_binding(vm, true).await?;
                return Ok(json!({ "ok": synced, "reason": if synced { "synced" } else { "not_running" } }));
            }
            if vm_node(vm) && vm_status(vm) == "running" && (is_kvm_runtime(vm) || host_sub) {
                let synced = if is_kvm_runtime(vm) {
                    self.host.publish_kvm_binding(vm, true).await?
                } else {
                    self.host.publish_cluster_binding(vm, true).await?
                };
                return Ok(json!({ "ok": synced, "reason": if synced { "synced" } else { "not_running" } }));
            }
            Ok(json!({ "ok": true, "reason": "host_mounted" }))
        }
        .await;
        r.unwrap_or_else(|e| json!({ "ok": false, "reason": e.code }))
    }
}
