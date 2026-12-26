//! Seats kept in step with the slots, without anyone opening the panel:
//!
//! * a purchase credited to the host is fetched and confirmed ([`HostSubscription::sync_credit`]);
//! * a stopped CRAG slot gives its H2 seat back at once
//!   ([`HostSubscription::release_stopped_seat`]), and may take a seat again when it is started;
//! * new or renewed rights are given to running CRAG slots that hold no license, longest running
//!   first ([`HostSubscription::settle_seats`], the 15 s leader pass).
//!
//! Only slots whose resolved data plane is CRAG are ever touched: nothing here changes a slot's
//! kernel, and a `cli-node` slot is neither bound nor released.

use super::rights::Confirmed;
use super::{BoxFut, HostSubscription, fail, is_valid_vm_id, vm_id, vm_status};
use crate::error::{CragError, CragResult};
use crate::fsx;
use crate::js;
use crate::license::{LicenseView, SlotLimit};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};

const MAX_RELEASED_BYTES: u64 = 1024 * 1024;
/// Stopped slots one pass releases (each is one Authority call).
const RELEASES_PER_PASS: usize = 5;
/// A running slot that could not be bound is tried again after this long, this many times.
const MATCH_RETRY_MS: i64 = 60_000;
const MATCH_ATTEMPTS: u32 = 10;

/// Progress of handing the current rights to running slots.
#[derive(Debug, Default)]
pub(crate) struct SeatMatch {
    /// The `(slot_limit, expires_at)` being handed out.
    rights: Option<(SlotLimit, u64)>,
    done: bool,
    /// Per slot: failed attempts and the time of the next one.
    failed: HashMap<String, (u32, i64)>,
}

/// The license states a new seat repairs. A slot over the quota already holds a seat.
fn lacks_seat(license: &LicenseView) -> bool {
    !license.valid()
        && matches!(
            license.code(),
            Some("license_required" | "license_payload_key_mismatch" | "license_binding_mismatch")
        )
}

/// A kernel change or a migration is using the slot.
fn in_transition(vm: &Value) -> bool {
    vm.pointer("/kernel_operation/phase")
        .and_then(Value::as_str)
        == Some("pending")
        || js::truthy(vm.get("migration_pending"))
        || matches!(
            vm.pointer("/slot_migration/status").and_then(Value::as_str),
            Some("running" | "needs_attention")
        )
}

impl HostSubscription {
    // ------------------------------------------------------------------ credit

    /// Fetch the host's rights from the Authority and store them. `Ok` = the Authority answered
    /// and this host holds its unexpired rights.
    pub async fn sync_credit(&self) -> CragResult<()> {
        let synced = self
            .exclusive(false, || async {
                self.check_no_intent()?;
                let local = self.read_local_rights()?;
                let confirmed = match local.previous {
                    Some(p) => {
                        self.refresh_expired(&local.host_id, Some(p), false, true)
                            .await?
                    }
                    None => self.adopt_credit(&local.host_id).await?,
                };
                let confirmed =
                    confirmed.ok_or_else(|| fail("crag_subscription_credit_missing", 409))?;
                self.assert_active(Some(&confirmed.previous()))
            })
            .await;
        match synced {
            // The rights are stored; the 15 s job re-delivers them to the guests that missed them.
            Err(e) if e.code == "license_crag_kvm_sync_failed" => Ok(()),
            other => other,
        }
    }

    /// First rights of a host without any: whatever the Authority holds for this device.
    async fn adopt_credit(&self, host_id: &str) -> CragResult<Option<Confirmed>> {
        let key = self.optional_credential(host_id)?;
        let remote = self
            .authority("status", host_id, key.as_deref(), None, false)
            .await?;
        if !js::truthy(remote.get("entitlement")) {
            return Ok(None);
        }
        let next = self.verify_rights(host_id, &remote, None, None)?;
        self.store_adopted(host_id, &next)?;
        if let Err(e) = self.recover_credential(host_id).await {
            tracing::warn!(target: "crag-subscription", code = %e.code, "host credential not registered yet");
        }
        Ok(Some(next))
    }

    /// Store the first entitlement of a host, with its identity and credential.
    pub(crate) fn store_adopted(&self, host_id: &str, next: &Confirmed) -> CragResult<()> {
        self.storage(true)?;
        if !self.host_file_present()? && !self.key_file_present()? {
            self.credential(host_id, true)?;
        } else if !self.host_file_present()? {
            fsx::publish(
                &self.env,
                &self.paths.host_file,
                host_id.as_bytes(),
                0o644,
                true,
            )?;
        }
        fsx::publish(
            &self.env,
            &self.paths.entitlement_file,
            next.code.as_bytes(),
            0o644,
            false,
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ released by a stop

    /// Slots that gave their seat back when they stopped. They held one, so starting them may
    /// take a free seat again without an administrator.
    fn read_released(&self, host_id: &str) -> CragResult<BTreeSet<String>> {
        let raw = self.load(
            &self.paths.released_file,
            Some(0o600),
            MAX_RELEASED_BYTES,
            None,
        )?;
        let Some(saved) = raw.as_deref().and_then(js::parse) else {
            return Ok(BTreeSet::new());
        };
        if saved.get("host_id").and_then(Value::as_str) != Some(host_id) {
            return Ok(BTreeSet::new());
        }
        Ok(saved
            .get("vm_ids")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|id| is_valid_vm_id(id))
            .map(str::to_string)
            .collect())
    }

    fn update_released(
        &self,
        host_id: &str,
        change: impl FnOnce(&mut BTreeSet<String>),
    ) -> CragResult<()> {
        let _g = self.released_lock.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.read_released(host_id)?;
        let mut after = before.clone();
        change(&mut after);
        if after == before {
            return Ok(());
        }
        let v = serde_json::json!({ "host_id": host_id, "vm_ids": after });
        fsx::publish(
            &self.env,
            &self.paths.released_file,
            js::stringify(&v).as_bytes(),
            0o600,
            false,
        )?;
        Ok(())
    }

    /// Whether the slot gave its seat back by stopping and has not taken one since.
    pub fn released_by_stop(&self, id: &str) -> bool {
        fsx::exists(&self.paths.released_file)
            && self
                .identity()
                .and_then(|h| self.read_released(&h))
                .is_ok_and(|s| s.contains(id))
    }

    /// The slot holds a seat again, or is gone.
    pub(crate) fn forget_released(&self, id: &str) {
        if !fsx::exists(&self.paths.released_file) {
            return;
        }
        let r = self.identity().and_then(|h| {
            self.update_released(&h, |s| {
                s.remove(id);
            })
        });
        if let Err(e) = r {
            tracing::warn!(target: "crag-subscription", vm = %id, code = %e.code, "released-seat note not cleared");
        }
    }

    /// A CRAG slot recorded and confirmed stopped gives its H2 seat back, so another slot can
    /// use it. `Ok(false)` = it held none. (With an H1 entitlement only running slots count, so
    /// there is nothing to release.) Starts are held off meanwhile: one that comes later sees the
    /// slot without a license and takes a seat again.
    pub async fn release_stopped_seat(&self, id: &str) -> CragResult<bool> {
        if !self.env.linux || !fsx::exists(&self.paths.entitlement_file) {
            return Ok(false);
        }
        let _starts = self.admission_queue.lock().await;
        let Some(vm) = self.find_target(id).await? else {
            return Ok(false);
        };
        if vm_status(&vm) != "stopped"
            || self.host.resolve_dataplane(&vm) != "crag"
            || !self.host.is_subscription_slot(&vm)
            || in_transition(&vm)
            || self.lock().runtime_reservations.contains(id)
        {
            return Ok(false);
        }
        let host_id = self.identity()?;
        let Some(rights) = self.current(&host_id, None)? else {
            return Ok(false);
        };
        let permit = self.license.release_candidate(&vm, Some(&host_id), true)?;
        if rights.claims.version != 2
            || !permit.is_some_and(|p| rights.claims.roster().iter().any(|e| e.permit_sha256 == p))
        {
            return Ok(false);
        }
        // Noted first: a crash after the release must not leave the slot unable to start.
        self.update_released(&host_id, |s| {
            s.insert(id.to_string());
        })?;
        let r = self
            .release_stopped_binding::<fn() -> BoxFut<'static, bool>>(&vm, None)
            .await;
        match r {
            Ok(r) => Ok(r.released),
            // Other guests missed the new grant; the 15 s job re-delivers it.
            Err(e) if e.code == "license_crag_kvm_sync_failed" => Ok(true),
            Err(e) => Err(e),
        }
    }

    // ------------------------------------------------------------------ the 15 s pass

    /// Finish an interrupted seat release, release the seats of stopped slots, then hand new
    /// rights to running CRAG slots without a license.
    pub async fn settle_seats(&self) -> CragResult<()> {
        if !self.env.linux || !fsx::exists(&self.paths.entitlement_file) {
            return Ok(());
        }
        self.resume_roster_intent().await?;
        if self.release_stopped_seats().await? {
            self.match_running_slots().await?;
        }
        Ok(())
    }

    /// A roster change nobody is running any more: the Authority was unreachable, or the process
    /// died. A teardown that is not proven stays with the delete that resumes it.
    async fn resume_roster_intent(&self) -> CragResult<()> {
        let stale = |i: &Map<String, Value>| match i.get("action").and_then(Value::as_str) {
            Some("bind") => !i.contains_key("reissue"),
            Some("release") => i.get("proven") == Some(&Value::Bool(true)),
            _ => false,
        };
        if self.exclusive_active() || !self.read_roster_intent()?.as_ref().is_some_and(stale) {
            return Ok(());
        }
        self.exclusive(false, || async {
            let Some(intent) = self.read_roster_intent()?.filter(stale) else {
                return Ok(());
            };
            if intent.get("action").and_then(Value::as_str) == Some("bind") {
                return self.clear_roster_intent();
            }
            let host_id = self.identity()?;
            let current = self.current(&host_id, None)?;
            self.sync_roster(&host_id, &intent, current.as_ref(), None)
                .await
                .map(|_| ())
        })
        .await
    }

    /// `false` = more stopped slots are left for the next pass.
    async fn release_stopped_seats(&self) -> CragResult<bool> {
        let rights = self.read_local_rights()?;
        if rights.pending || !rights.claims.as_ref().is_some_and(|c| c.version == 2) {
            return Ok(true);
        }
        let targets = self.host.list_targets().await?;
        // A slot that was deleted or left CRAG no longer takes a seat back by starting.
        self.update_released(&rights.host_id, |s| {
            s.retain(|id| {
                targets
                    .iter()
                    .any(|vm| vm_id(vm) == id && self.host.is_subscription_slot(vm))
            });
        })?;
        let mut released = 0;
        for vm in targets.iter().filter(|vm| vm_status(vm) == "stopped") {
            let id = vm_id(vm);
            if released == RELEASES_PER_PASS {
                return Ok(false);
            }
            if self.host.vm_lock_busy(id) {
                continue;
            }
            match self.release_stopped_seat(id).await {
                Ok(true) => released += 1,
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(target: "crag-subscription", vm = %id, code = %e.code, "stopped slot seat not released");
                    // An unfinished roster change blocks every further one.
                    if self.exclusive_active() || self.check_no_intent().is_err() {
                        return Err(e);
                    }
                }
            }
        }
        Ok(true)
    }

    /// Give running CRAG slots without a license a seat of the current rights, longest running
    /// first. Runs once per rights change (and after a start of this process) until every such
    /// slot is served or the seats are used up.
    async fn match_running_slots(&self) -> CragResult<()> {
        let rights = self.read_local_rights()?;
        let now = self.env.now_ms();
        let Some(claims) = rights
            .claims
            .filter(|c| !rights.pending && (c.expires_at as i64).saturating_mul(1000) > now)
        else {
            return Ok(());
        };
        let key = (claims.slot_limit, claims.expires_at);
        {
            let mut g = self.lock();
            if g.seat_match.rights != Some(key) {
                g.seat_match = SeatMatch {
                    rights: Some(key),
                    ..SeatMatch::default()
                };
            }
            if g.seat_match.done {
                return Ok(());
            }
        }
        let mut waiting: Vec<(i64, String)> = Vec::new();
        let mut unsettled = false;
        for vm in self.host.list_targets().await? {
            if !self.wants_seat(&vm) {
                continue;
            }
            let id = vm_id(&vm).to_string();
            let tried = self.lock().seat_match.failed.get(&id).copied();
            if tried.is_some_and(|(n, _)| n >= MATCH_ATTEMPTS) {
                continue;
            }
            if tried.is_some_and(|(_, next)| now < next) {
                unsettled = true;
                continue;
            }
            match self.host.running_since(&vm).await {
                Some(since) => waiting.push((since, id)),
                None => {
                    self.match_failed(&id, now);
                    unsettled = true;
                }
            }
        }
        waiting.sort();
        for (_, id) in waiting {
            // The slot may have been stopped, licensed or switched since it was listed.
            let Some(vm) = self.find_target(&id).await?.filter(|v| self.wants_seat(v)) else {
                continue;
            };
            if self.host.vm_lock_busy(&id) || self.lock().runtime_reservations.contains(&id) {
                unsettled = true;
                continue;
            }
            match self.bind(&vm).await {
                Ok(seat) => {
                    tracing::info!(target: "crag-subscription", vm = %id, seat, "running CRAG slot bound to the host subscription");
                }
                Err(e) if e.code == "license_crag_kvm_sync_failed" => {}
                Err(e) if e.code == "slot_limit_reached" => {
                    unsettled = false;
                    break;
                }
                Err(e) if stops_matching(&e) => return Err(e),
                Err(e) => {
                    tracing::warn!(target: "crag-subscription", vm = %id, code = %e.code, "running CRAG slot not bound");
                    self.match_failed(&id, now);
                    unsettled = true;
                }
            }
        }
        if !unsettled {
            let mut g = self.lock();
            if g.seat_match.rights == Some(key) {
                g.seat_match.done = true;
            }
        }
        Ok(())
    }

    /// The running slots as the shop shows them: CRAG slots with and without a valid license, and
    /// `cli-node` slots the operator may choose to switch. Read only.
    pub async fn slots_summary(&self) -> CragResult<Value> {
        let targets = self.host.list_targets().await?;
        let mut slots = Vec::new();
        let (mut matched, mut missing, mut cli_node) = (0, 0, 0);
        for vm in targets.iter().filter(|vm| vm_status(vm) == "running") {
            let mut slot = serde_json::json!({
                "vm_id": vm_id(vm),
                "name": vm.get("name").and_then(Value::as_str),
            });
            if self.host.is_subscription_slot(vm) {
                let license = self.license.get_license(vm, true);
                *if license.valid() {
                    &mut matched
                } else {
                    &mut missing
                } += 1;
                slot["dataplane"] = "crag".into();
                slot["matched"] = license.valid().into();
                slot["license_code"] = license.code().filter(|_| !license.valid()).into();
            } else if self.host.is_cli_node_slot(vm) {
                cli_node += 1;
                slot["dataplane"] = "cli-node".into();
                slot["switchable"] = (!in_transition(vm)).into();
            } else {
                continue;
            }
            slots.push(slot);
        }
        let rights = self.read_local_rights()?;
        let active = !rights.pending && self.assert_active(rights.previous.as_ref()).is_ok();
        Ok(serde_json::json!({
            "available_seats": super::rights::available_seats(rights.claims.as_ref(), &Map::new(), active),
            "crag_matched": matched,
            "crag_missing": missing,
            "cli_node": cli_node,
            "slots": slots,
        }))
    }

    fn match_failed(&self, id: &str, now: i64) {
        let mut g = self.lock();
        let e = g.seat_match.failed.entry(id.to_string()).or_default();
        *e = (e.0 + 1, now + MATCH_RETRY_MS);
    }

    /// A running CRAG slot whose license a seat would repair. Never a `cli-node` slot.
    fn wants_seat(&self, vm: &Value) -> bool {
        vm_status(vm) == "running"
            && self.host.resolve_dataplane(vm) == "crag"
            && self.host.is_subscription_slot(vm)
            && !in_transition(vm)
            && lacks_seat(&self.license.get_license(vm, true))
    }
}

/// Failures of the subscription itself: trying the next slot would meet the same one.
fn stops_matching(e: &CragError) -> bool {
    matches!(
        e.code.as_str(),
        "crag_subscription_busy"
            | "crag_subscription_sync_pending"
            | "crag_subscription_authority_unavailable"
            | "host_subscription_inactive"
    )
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{World, slot};
    use serde_json::json;

    /// A credit counts only once the Authority confirmed it: unreachable, or not credited yet,
    /// is a failure that leaves the stored rights alone; the next attempt succeeds.
    #[tokio::test]
    async fn credit_sync_reports_failure_until_the_rights_are_stored() {
        let (world, sub, _, dir) = World::new("credit", vec![]);
        world.offline(true);
        let e = sub.sync_credit().await.unwrap_err();
        assert_eq!(e.code, "crag_subscription_authority_unavailable");
        world.offline(false);
        let e = sub.sync_credit().await.unwrap_err();
        assert_eq!(e.code, "crag_subscription_credit_missing");
        assert!(sub.read_local_rights().unwrap().claims.is_none());

        world.credit(2);
        sub.sync_credit().await.unwrap();
        let limit =
            |s: &super::HostSubscription| s.read_local_rights().unwrap().claims.unwrap().slot_limit;
        assert_eq!(limit(&sub), super::SlotLimit::Count(2));

        world.credit(5);
        world.offline(true);
        assert!(sub.sync_credit().await.is_err());
        assert_eq!(limit(&sub), super::SlotLimit::Count(2));
        world.offline(false);
        sub.sync_credit().await.unwrap();
        assert_eq!(limit(&sub), super::SlotLimit::Count(5));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// New rights go to running CRAG slots without a license, longest running first. A `cli-node`
    /// slot is never bound and never changed, however long it runs and however many seats are free.
    #[tokio::test]
    async fn credited_seats_go_to_the_longest_running_crag_slots_and_never_to_cli_node() {
        let (world, sub, _, dir) = World::new(
            "match",
            vec![
                slot("young", "crag", "running", 300),
                slot("node", "wrap", "running", 1),
                slot("oldest", "crag", "running", 100),
                slot("middle", "crag", "running", 200),
                slot("stopped", "crag", "stopped", 50),
            ],
        );
        let before = world.slots();
        world.credit(2);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["middle", "oldest"]);
        let bound: Vec<String> = world
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("bind:"))
            .collect();
        assert_eq!(bound[..2], ["bind:oldest", "bind:middle"]);

        // The seats are used up: the next pass does not ask again.
        let calls = world.calls().len();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.calls().len(), calls);

        world.credit(10);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["middle", "oldest", "young"]);
        assert!(!world.calls().iter().any(|c| c.contains("node")));
        assert_eq!(world.slots(), before);

        let shown = sub.slots_summary().await.unwrap();
        assert_eq!(shown["available_seats"], 7);
        assert_eq!(shown["crag_matched"], 3);
        assert_eq!(shown["crag_missing"], 0);
        assert_eq!(shown["cli_node"], 1);
        assert_eq!(
            shown["slots"][1],
            json!({ "vm_id": "node", "name": null, "dataplane": "cli-node", "switchable": true })
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Stopping a slot frees its seat for another slot at once; the stopped slot takes a free
    /// seat again when it is started, a slot that never held one does not.
    #[tokio::test]
    async fn stopped_slot_gives_its_seat_back_and_takes_one_again_on_start() {
        let (world, sub, _, dir) = World::new(
            "release",
            vec![
                slot("a", "crag", "running", 1),
                slot("b", "crag", "stopped", 2),
                slot("c", "crag", "stopped", 3),
            ],
        );
        world.credit(1);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["a"]);

        assert!(!sub.release_stopped_seat("a").await.unwrap());
        let running = world.vm("a");
        let e = sub
            .release_stopped_binding::<fn() -> super::BoxFut<'static, bool>>(&running, None)
            .await
            .unwrap_err();
        // The kernel switch stops the slot on this code, then releases again.
        assert_eq!(e.code, "crag_subscription_stop_unconfirmed");
        assert_eq!(world.seated(), ["a"], "a running slot keeps its seat");
        world.set_status("a", "stopped");
        assert!(sub.release_stopped_seat("a").await.unwrap());
        assert!(world.seated().is_empty());
        assert_eq!(sub.slots_summary().await.unwrap()["available_seats"], 1);
        assert!(!sub.release_stopped_seat("a").await.unwrap(), "idempotent");

        let start = |id: &'static str, bind: bool| {
            let (world, sub) = (&world, &sub);
            async move {
                sub.with_runtime_admission(&world.vm(id), false, bind, || async {
                    // Still recorded stopped while it starts: the seat must stay.
                    assert!(!sub.release_stopped_seat(id).await.unwrap());
                    world.set_status(id, "running");
                    json!({ "ok": true })
                })
                .await
            }
        };
        assert_eq!(start("b", true).await["ok"], true);
        assert_eq!(world.seated(), ["b"]);
        assert_eq!(start("a", false).await["ok"], false, "no seat is free");
        assert_eq!(world.seated(), ["b"], "a running slot's seat is not taken");

        world.set_status("b", "stopped");
        assert!(sub.release_stopped_seat("b").await.unwrap());
        assert_eq!(start("c", false).await["code"], "license_required");
        assert_eq!(start("a", false).await["ok"], true);
        assert_eq!(world.seated(), ["a"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The Authority was unreachable while a stopped slot gave its seat back: the 15 s pass
    /// finishes the release, also in a new process, and other slots keep their seats.
    #[tokio::test]
    async fn interrupted_release_is_finished_by_the_next_pass() {
        let (world, sub, clock, dir) = World::new(
            "resume",
            vec![
                slot("a", "crag", "running", 1),
                slot("b", "crag", "running", 2),
            ],
        );
        world.credit(2);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        world.set_status("a", "stopped");
        world.offline(true);
        assert!(sub.release_stopped_seat("a").await.is_err());
        assert_eq!(world.seated(), ["a", "b"]);
        drop(sub);

        world.offline(false);
        let sub = world.process(&dir, clock);
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["b"]);
        assert!(!sub.read_local_rights().unwrap().pending);
        assert!(sub.released_by_stop("a"));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
