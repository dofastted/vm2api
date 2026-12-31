use super::rights::Confirmed;
use super::{BoxFut, HostSubscription, fail, is_valid_vm_id, vm_id, vm_status};
use crate::error::{CragError, CragResult};
use crate::fsx;
use crate::js;
use crate::license::{LicenseView, SlotLimit};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};

const MAX_RELEASED_BYTES: u64 = 1024 * 1024;
const RELEASES_PER_PASS: usize = 5;
const MATCH_RETRY_MS: i64 = 60_000;
const MATCH_ATTEMPTS: u32 = 10;

#[derive(Debug, Default)]
pub(crate) struct SeatMatch {
    rights: Option<(SlotLimit, u64)>,
    done: bool,
    failed: HashMap<String, (u32, i64)>,
}

fn lacks_seat(license: &LicenseView) -> bool {
    !license.valid()
        && matches!(
            license.code(),
            Some("license_required" | "license_payload_key_mismatch" | "license_binding_mismatch")
        )
}

pub(crate) fn in_transition(vm: &Value) -> bool {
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
            Err(e) if e.code == "license_crag_kvm_sync_failed" => Ok(()),
            other => other,
        }
    }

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

    pub fn released_by_stop(&self, id: &str) -> bool {
        fsx::exists(&self.paths.released_file)
            && self
                .identity()
                .and_then(|h| self.read_released(&h))
                .is_ok_and(|s| s.contains(id))
    }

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
        let permit = match self.license.release_candidate(&vm, Some(&host_id), true) {
            Ok(p) => p,
            Err(e) if e.code == "license_binding_mismatch" => return Ok(false),
            Err(e) => return Err(e.into()),
        };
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
            Err(e) if e.code == "license_crag_kvm_sync_failed" => Ok(true),
            Err(e) => Err(e),
        }
    }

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

    async fn release_stopped_seats(&self) -> CragResult<bool> {
        let rights = self.read_local_rights()?;
        if rights.pending || !rights.claims.as_ref().is_some_and(|c| c.version == 2) {
            return Ok(true);
        }
        let targets = self.host.list_targets().await?;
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
                    if self.exclusive_active() || self.check_no_intent().is_err() {
                        return Err(e);
                    }
                }
            }
        }
        loop {
            if self.exclusive_active() || !self.lock().runtime_reservations.is_empty() {
                break;
            }
            let _starts = self.admission_queue.lock().await;
            if self.exclusive_active() || !self.lock().runtime_reservations.is_empty() {
                break;
            }
            let rights = self.read_local_rights()?;
            let Some(claims) = rights.claims.filter(|c| !rights.pending && c.version == 2) else {
                break;
            };
            if claims.roster().is_empty() {
                break;
            }
            let current_targets = self.host.list_targets().await?;
            let (live, unreadable) = self.collect_live_permits(&current_targets, &rights.host_id);
            if unreadable {
                break;
            }
            let orphan = claims
                .roster()
                .iter()
                .find(|entry| !live.contains(&entry.permit_sha256))
                .map(|entry| entry.permit_sha256.clone());
            let Some(permit) = orphan else {
                break;
            };
            if released == RELEASES_PER_PASS {
                return Ok(false);
            }
            let host_id = rights.host_id.clone();
            let outcome = self
                .exclusive(false, move || async move {
                    if !self.lock().runtime_reservations.is_empty() {
                        return Ok(false);
                    }
                    self.check_no_intent()?;
                    let Some(previous) = self.current(&host_id, None)? else {
                        return Ok(false);
                    };
                    if previous.claims.version != 2
                        || !previous
                            .claims
                            .roster()
                            .iter()
                            .any(|e| e.permit_sha256 == permit)
                    {
                        return Ok(false);
                    }
                    let targets_now = self.host.list_targets().await?;
                    let (live_now, unreadable_now) =
                        self.collect_live_permits(&targets_now, &host_id);
                    if unreadable_now || live_now.contains(&permit) {
                        return Ok(false);
                    }
                    let intent = super::roster::release_intent(&host_id, "orphaned-slot", &permit);
                    self.begin_roster_intent(&intent)?;
                    self.sync_roster(&host_id, &intent, Some(&previous), None)
                        .await?;
                    Ok(true)
                })
                .await;
            match outcome {
                Ok(true) => released += 1,
                Ok(false) => break,
                Err(e) if e.code == "license_crag_kvm_sync_failed" => released += 1,
                Err(e) => {
                    tracing::warn!(target: "crag-subscription", code = %e.code, "orphaned seat not released");
                    if self.exclusive_active() || self.check_no_intent().is_err() {
                        return Err(e);
                    }
                    break;
                }
            }
        }
        Ok(true)
    }

    fn collect_live_permits(
        &self,
        targets: &[Value],
        host_id: &str,
    ) -> (std::collections::HashSet<String>, bool) {
        let mut live = std::collections::HashSet::new();
        for target in targets {
            match self.license.release_candidate(target, Some(host_id), true) {
                Ok(Some(p)) => {
                    live.insert(p);
                }
                Ok(None) => {}
                Err(e) if e.code == "license_binding_mismatch" => {}
                Err(_) => return (live, true),
            }
        }
        (live, false)
    }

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

    pub async fn slots_summary(&self) -> CragResult<Value> {
        let targets = self.host.list_targets().await?;
        let mut slots = Vec::new();
        let (mut matched, mut missing, mut cli_node) = (0, 0, 0);
        let mut hosts: std::collections::BTreeMap<String, (Option<String>, usize, usize, usize)> =
            std::collections::BTreeMap::new();
        for vm in targets.iter().filter(|vm| vm_status(vm) == "running") {
            let node_id = vm
                .get("node_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let runtime_type = if super::is_kvm_runtime(vm) {
                "kvm"
            } else {
                "docker"
            };
            let mut slot = serde_json::json!({
                "vm_id": vm_id(vm),
                "name": vm.get("name").and_then(Value::as_str),
                "node_id": node_id,
                "runtime_type": runtime_type,
            });
            let host_key = node_id.clone().unwrap_or_else(|| "local".to_string());
            if self.host.is_subscription_slot(vm) {
                let license = self.license.get_license(vm, true);
                let valid = license.valid();
                let entry = hosts.entry(host_key).or_insert((node_id, 0, 0, 0));
                if valid {
                    matched += 1;
                    entry.1 += 1;
                } else {
                    missing += 1;
                    entry.2 += 1;
                }
                slot["dataplane"] = "crag".into();
                slot["matched"] = valid.into();
                slot["license_code"] = license.code().filter(|_| !valid).into();
            } else if self.host.is_cli_node_slot(vm) {
                cli_node += 1;
                let entry = hosts.entry(host_key).or_insert((node_id, 0, 0, 0));
                entry.3 += 1;
                slot["dataplane"] = "cli-node".into();
                slot["switchable"] = (!in_transition(vm)).into();
            } else {
                continue;
            }
            slots.push(slot);
        }
        let mut by_host: Vec<Value> = Vec::with_capacity(hosts.len());
        if let Some((node_id, crag_matched, crag_missing, cli)) = hosts.remove("local") {
            by_host.push(serde_json::json!({
                "host_key": "local",
                "node_id": node_id,
                "crag_matched": crag_matched,
                "crag_missing": crag_missing,
                "cli_node": cli,
            }));
        }
        for (host_key, (node_id, crag_matched, crag_missing, cli)) in hosts {
            by_host.push(serde_json::json!({
                "host_key": host_key,
                "node_id": node_id,
                "crag_matched": crag_matched,
                "crag_missing": crag_missing,
                "cli_node": cli,
            }));
        }
        let rights = self.read_local_rights()?;
        let active = !rights.pending && self.assert_active(rights.previous.as_ref()).is_ok();
        Ok(serde_json::json!({
            "available_seats": super::rights::available_seats(rights.claims.as_ref(), &Map::new(), active),
            "crag_matched": matched,
            "crag_missing": missing,
            "cli_node": cli_node,
            "by_host": by_host,
            "slots": slots,
        }))
    }

    fn match_failed(&self, id: &str, now: i64) {
        let mut g = self.lock();
        let e = g.seat_match.failed.entry(id.to_string()).or_default();
        *e = (e.0 + 1, now + MATCH_RETRY_MS);
    }

    fn wants_seat(&self, vm: &Value) -> bool {
        vm_status(vm) == "running"
            && self.host.resolve_dataplane(vm) == "crag"
            && self.host.is_subscription_slot(vm)
            && !in_transition(vm)
            && lacks_seat(&self.license.get_license(vm, true))
    }
}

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
    use super::super::testkit::{World, node_slot, slot};
    use serde_json::json;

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
            json!({
                "vm_id": "node",
                "name": null,
                "node_id": null,
                "runtime_type": "docker",
                "dataplane": "cli-node",
                "switchable": true,
            })
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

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

    #[tokio::test]
    async fn cluster_docker_and_kvm_slots_bind_release_recover_and_enforce_quota() {
        let (world, sub, clock, dir) = World::new(
            "cluster-lifecycle",
            vec![
                slot("local-1", "crag", "running", 10),
                node_slot("n1-docker", "node-1", "docker", "crag", "running", 20),
                node_slot("n1-kvm", "node-1", "kvm", "crag", "running", 30),
                node_slot("n2-docker", "node-2", "docker", "crag", "stopped", 40),
            ],
        );
        world.credit(3);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["local-1", "n1-docker", "n1-kvm"]);
        assert!(
            world
                .published()
                .iter()
                .any(|(kind, vm, _)| kind == "cluster" && vm == "n1-docker"),
            "remote docker slot must receive cluster subscription files"
        );
        assert!(
            world
                .published()
                .iter()
                .any(|(kind, vm, _)| kind == "kvm" && vm == "n1-kvm"),
            "remote kvm slot must receive kvm license projection"
        );

        let denied = sub
            .with_runtime_admission(&world.vm("n2-docker"), false, true, || async {
                json!({ "ok": true })
            })
            .await;
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["code"], "license_crag_host_over_quota");
        assert!(
            denied["error"]
                .as_str()
                .is_some_and(|m| m.contains("运行槽位已满")),
            "got: {denied:?}"
        );

        world.set_status("n1-kvm", "stopped");
        assert!(sub.release_stopped_seat("n1-kvm").await.unwrap());
        assert_eq!(world.seated(), ["local-1", "n1-docker"]);
        let started = sub
            .with_runtime_admission(&world.vm("n2-docker"), false, true, || async {
                world.set_status("n2-docker", "running");
                json!({ "ok": true })
            })
            .await;
        assert_eq!(started["ok"], true);
        assert_eq!(world.seated(), ["local-1", "n1-docker", "n2-docker"]);

        let n2 = world.vm("n2-docker");
        let td = sub
            .teardown(&n2, |_| {
                let w = world.clone();
                Box::pin(async move {
                    w.remove_slot("n2-docker");
                    Ok(super::super::roster::TeardownResult {
                        ok: true,
                        teardown_confirmed: true,
                        reclaim_pending: false,
                        extra: serde_json::Map::new(),
                    })
                })
            })
            .await
            .unwrap();
        assert!(td.ok && td.teardown_confirmed);
        assert_eq!(world.seated(), ["local-1", "n1-docker"]);

        // Controller restart recovers seats and reconciles running remote slots.
        world.clear_published();
        drop(sub);
        let sub = world.process(&dir, clock);
        sub.retry_failed_remote_bindings().await.unwrap();
        assert!(
            world
                .published()
                .iter()
                .any(|(kind, vm, _)| kind == "cluster" && vm == "n1-docker"),
            "new controller process must reconcile running remote slot bindings"
        );
        let kvm_restart = sub
            .with_runtime_admission(&world.vm("n1-kvm"), false, false, || async {
                world.set_status("n1-kvm", "running");
                json!({ "ok": true })
            })
            .await;
        assert_eq!(kvm_restart["ok"], true);
        assert_eq!(world.seated(), ["local-1", "n1-docker", "n1-kvm"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn node_offline_and_force_delete_never_over_allocates_or_leaks_seats() {
        let (world, sub, _, dir) = World::new(
            "cluster-offline",
            vec![
                node_slot("n1-docker", "node-1", "docker", "crag", "running", 10),
                node_slot("n1-kvm", "node-1", "kvm", "crag", "running", 20),
                slot("local-extra", "crag", "stopped", 30),
            ],
        );
        world.credit(2);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["n1-docker", "n1-kvm"]);

        world.set_node_offline("node-1", true);
        let denied = sub
            .with_runtime_admission(&world.vm("local-extra"), false, true, || async {
                json!({ "ok": true })
            })
            .await;
        assert_eq!(denied["ok"], false);
        assert_eq!(denied["code"], "license_crag_host_usage_unverified");

        world.clear_published();
        world.credit(3);
        sub.sync_credit().await.unwrap();
        assert!(world.published().is_empty());

        world.set_node_offline("node-1", false);
        sub.retry_failed_remote_bindings().await.unwrap();
        let pubs = world.published();
        assert!(
            pubs.iter()
                .any(|(kind, vm, _)| kind == "cluster" && vm == "n1-docker"),
            "expected retry push to n1-docker, got {pubs:?}"
        );
        assert!(
            pubs.iter()
                .any(|(kind, vm, _)| kind == "kvm" && vm == "n1-kvm"),
            "expected retry push to n1-kvm, got {pubs:?}"
        );

        world.set_node_offline("node-1", true);
        world.remove_slot("n1-kvm");
        world.set_unreadable_permit("n1-docker", true);
        sub.settle_seats().await.unwrap();
        assert_eq!(
            world.seated(),
            ["n1-docker", "n1-kvm"],
            "C-01: unreadable permit on a live slot must suppress orphan reclaim"
        );
        world.set_unreadable_permit("n1-docker", false);
        sub.settle_seats().await.unwrap();
        assert_eq!(
            world.seated(),
            ["n1-docker"],
            "orphaned seat from force-deleted offline node slot must be reclaimed"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn slot_migration_and_controller_change_preserve_quota_integrity() {
        let (world, sub, _, dir) = World::new(
            "cluster-mig-ctrl",
            vec![
                slot("mig-kvm", "crag", "running", 10),
                node_slot(
                    "old-ctrl-stopped",
                    "node-1",
                    "docker",
                    "crag",
                    "stopped",
                    20,
                ),
                node_slot("old-ctrl-running", "node-1", "kvm", "crag", "running", 30),
                slot("new-slot", "crag", "stopped", 40),
            ],
        );
        world.credit(2);
        sub.sync_credit().await.unwrap();
        sub.bind(&world.vm("mig-kvm")).await.unwrap();
        world.set_foreign_permit("old-ctrl-stopped");
        world.set_foreign_permit("old-ctrl-running");

        world.set_status("mig-kvm", "stopped");
        world.set_migrating("mig-kvm", true);
        assert!(!sub.release_stopped_seat("mig-kvm").await.unwrap());
        assert_eq!(world.seated(), ["mig-kvm"]);

        assert!(!sub.release_stopped_seat("old-ctrl-stopped").await.unwrap());
        let old_stopped = world.vm("old-ctrl-stopped");
        let td = sub
            .teardown(&old_stopped, |_| {
                let w = world.clone();
                Box::pin(async move {
                    w.remove_slot("old-ctrl-stopped");
                    Ok(super::super::roster::TeardownResult {
                        ok: true,
                        teardown_confirmed: true,
                        reclaim_pending: false,
                        extra: serde_json::Map::new(),
                    })
                })
            })
            .await
            .unwrap();
        assert!(td.ok);

        world.clear_published();
        sub.settle_seats().await.unwrap();
        assert_eq!(world.seated(), ["mig-kvm", "old-ctrl-running"]);
        assert!(
            world
                .published()
                .iter()
                .any(|(kind, vm, _)| kind == "kvm" && vm == "old-ctrl-running")
        );

        let denied = sub
            .with_runtime_admission(&world.vm("new-slot"), false, true, || async {
                json!({ "ok": true })
            })
            .await;
        assert_eq!(denied["ok"], false);
        assert_eq!(world.seated(), ["mig-kvm", "old-ctrl-running"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn slots_summary_reports_per_host_usage_breakdown() {
        let (world, sub, _, dir) = World::new(
            "cluster-summary",
            vec![
                slot("local-crag", "crag", "running", 10),
                node_slot("n1-docker", "node-1", "docker", "crag", "running", 20),
                node_slot("n1-kvm", "node-1", "kvm", "crag", "running", 30),
                node_slot("n2-cli", "node-2", "docker", "wrap", "running", 40),
            ],
        );
        world.credit(2);
        sub.sync_credit().await.unwrap();
        sub.settle_seats().await.unwrap();

        let shown = sub.slots_summary().await.unwrap();
        assert_eq!(shown["available_seats"], 0);
        assert_eq!(shown["crag_matched"], 2);
        assert_eq!(shown["crag_missing"], 1);
        assert_eq!(shown["cli_node"], 1);
        assert_eq!(shown["slots"][0]["node_id"], json!(null));
        assert_eq!(shown["slots"][0]["runtime_type"], json!("docker"));
        assert_eq!(shown["slots"][1]["node_id"], json!("node-1"));
        assert_eq!(shown["slots"][1]["runtime_type"], json!("docker"));
        assert_eq!(shown["slots"][2]["node_id"], json!("node-1"));
        assert_eq!(shown["slots"][2]["runtime_type"], json!("kvm"));
        assert_eq!(
            shown["by_host"],
            json!([
                { "host_key": "local", "node_id": null, "crag_matched": 1, "crag_missing": 0, "cli_node": 0 },
                { "host_key": "node-1", "node_id": "node-1", "crag_matched": 1, "crag_missing": 1, "cli_node": 0 },
                { "host_key": "node-2", "node_id": "node-2", "crag_matched": 0, "crag_missing": 0, "cli_node": 1 },
            ])
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
