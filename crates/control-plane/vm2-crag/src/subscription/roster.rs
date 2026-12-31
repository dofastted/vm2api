//! The H2 seat roster (`crag-subscription.mjs:1772-1860`, `:1963-2228`, `:2322-2429`, `:2827-2923`):
//! crash-safe roster intents, deferred releases, bind / reissue, start-time reclaim of a confirmed
//! stopped seat, guest (re)publication, and teardown.
//!
//! **H2 rule**: a slot's seat is released at the Authority only after its teardown is confirmed
//! (`teardownConfirmed === true`, which the execution layer sets only when the Engine API answers
//! 404 for the container). A failed destroy returns with the intent still `proven: false` (the host
//! stays `sync_pending` and the next delete resumes it); an unconfirmed one fails with
//! `crag_subscription_teardown_unconfirmed`; an error never reaches the release. Start-time reclaim
//! and the release on a stop (`seats.rs`) take a seat only from a slot whose stop is confirmed, and
//! (deviation, DIFFERENCES.md) never treat a slot whose permit cannot be read as an orphan.

use super::files::MAX_DEFERRED_RELEASE_BYTES;
use super::rights::{Confirmed, LocalRights, Previous};
use super::{
    BoxFut, HostSubscription, Inner, KvmSync, KvmSyncState, RuntimeSnapshot, SnapshotArgs, fail,
    invalid_rights, is_digest, is_kvm_runtime, is_valid_vm_id, sync_pending, vm_id, vm_node,
    vm_status,
};
use crate::error::{CragError, CragResult};
use crate::fsx;
use crate::js;
use crate::license::{ActivateOpts, LicenseView};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

const MAX_DEFERRED_RELEASES: usize = 10_000;
/// Longest one slot may take in a KVM guest retry pass (a local agent RPC times out at 10 s).
pub const KVM_SYNC_SLOT_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);
/// Longest a retry pass starts new slots for (the 15 s job is cut at 30 s).
pub const KVM_SYNC_PASS_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

impl Inner {
    /// A renewal can be cancelled after the new grant is saved. Transfer the takeover check
    /// to per-guest entries before the first delivery so the next pass can finish it.
    fn reconcile_kvm_targets(&mut self, targets: &[Value]) {
        self.kvm_sync
            .retain(|id, _| targets.iter().any(|vm| vm_id(vm) == id));
        if self.kvm_reconcile_due {
            for vm in targets {
                self.kvm_sync
                    .entry(vm_id(vm).to_string())
                    .or_insert(KvmSync {
                        state: KvmSyncState::Unverified,
                        code: KvmSyncState::Unverified.as_str().into(),
                    });
            }
            self.kvm_reconcile_due = false;
            self.remote_reconcile_due = true;
        }
    }

    fn reconcile_remote_targets(&mut self, targets: &[Value]) {
        self.remote_sync_pending
            .retain(|id| targets.iter().any(|vm| vm_id(vm) == id));
        if self.remote_reconcile_due || self.kvm_reconcile_due {
            for vm in targets {
                self.remote_sync_pending.insert(vm_id(vm).to_string());
            }
            self.remote_reconcile_due = false;
        }
    }
}

fn sha_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

fn s<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    m.get(k).and_then(Value::as_str)
}

/// `destroy(requireConfirmation)` result (`destroySlot` / `teardownSlot`).
#[derive(Clone, Debug, PartialEq)]
pub struct TeardownResult {
    pub ok: bool,
    /// Set only when the container is confirmed gone (Engine API 404).
    pub teardown_confirmed: bool,
    pub reclaim_pending: bool,
    /// The rest of the result object (action, runtime, error …), passed through.
    pub extra: Map<String, Value>,
}

/// `{ seat, activated }` of a bind.
#[derive(Clone, Debug, PartialEq)]
pub struct Bound {
    pub seat: u64,
    pub activated: Option<LicenseView>,
}

/// Options of `bindTarget`.
#[derive(Clone, Copy, Default)]
pub struct BindOpts<'a> {
    pub reissue_seat: Option<u64>,
    pub install: bool,
    pub allow_reissue: bool,
    /// `checkTarget()` → the re-resolved target (shop activation), run after the Authority's
    /// bind reply and before the permit is written.
    pub check_target: Option<&'a (dyn Fn() -> BoxFut<'a, CragResult<Value>> + Send + Sync)>,
}

/// `releaseStoppedBinding` result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Released {
    pub released: bool,
    pub stopped: bool,
    pub reclaim_supported: bool,
    pub reclaim_pending: bool,
}

impl HostSubscription {
    // ------------------------------------------------------------------ intents

    /// `readRosterIntent()`.
    pub fn read_roster_intent(&self) -> CragResult<Option<Map<String, Value>>> {
        let raw = self.load(&self.paths.roster_intent_file, Some(0o600), 1024, None)?;
        match raw {
            None => Ok(None),
            Some(r) => match js::parse(&r) {
                Some(Value::Object(m)) => Ok(Some(m)),
                // JSON.parse of a non-object still "succeeds"; property reads on it yield undefined.
                Some(_) => Ok(Some(Map::new())),
                None => Err(CragError::raw("SyntaxError", "roster intent is not JSON")),
            },
        }
    }

    /// `checkNoIntent()`.
    pub fn check_no_intent(&self) -> CragResult<()> {
        let p = &self.paths;
        if self.read_roster_intent()?.is_some()
            || self
                .load(
                    &p.intent_file,
                    Some(0o600),
                    super::files::MAX_REDEEM_INTENT_BYTES,
                    None,
                )?
                .is_some()
            || self.load(&p.marker, Some(0o644), 32, None)?.is_some()
        {
            return Err(sync_pending());
        }
        Ok(())
    }

    /// `beginRosterIntent(intent)`.
    pub fn begin_roster_intent(&self, intent: &Map<String, Value>) -> CragResult<()> {
        fsx::publish(
            &self.env,
            &self.paths.roster_intent_file,
            js::stringify(&Value::Object(intent.clone())).as_bytes(),
            0o600,
            true,
        )?;
        fsx::publish(&self.env, &self.paths.marker, b"pending\n", 0o644, false)?;
        Ok(())
    }

    /// `clearRosterIntent()`.
    pub fn clear_roster_intent(&self) -> CragResult<()> {
        fsx::remove(&self.paths.marker)?;
        fsx::remove(&self.paths.roster_intent_file)?;
        Ok(())
    }

    // ------------------------------------------------------------------ deferred releases (H1)

    /// `readDeferredReleases(hostId)` → entries `{ vm_id, permit_sha256, proven }`.
    pub fn read_deferred_releases(&self, host_id: &str) -> CragResult<Vec<Map<String, Value>>> {
        let raw = self.load(
            &self.paths.deferred_release_file,
            Some(0o600),
            MAX_DEFERRED_RELEASE_BYTES,
            None,
        )?;
        let Some(raw) = raw else {
            return Ok(Vec::new());
        };
        let invalid = || fail("crag_subscription_invalid_reclaim", 409);
        let saved = js::parse(&raw)
            .ok_or_else(|| CragError::raw("SyntaxError", "deferred releases are not JSON"))?;
        let Some(o) = saved.as_object() else {
            return Err(invalid());
        };
        let entries = o.get("entries").and_then(Value::as_array);
        if o.get("version").and_then(Value::as_f64) != Some(1.0)
            || o.len() != 3
            || !o
                .get("host_id")
                .and_then(Value::as_str)
                .is_some_and(is_digest)
            || entries.is_none_or(|e| e.len() > MAX_DEFERRED_RELEASES)
        {
            return Err(invalid());
        }
        if o.get("host_id").and_then(Value::as_str) != Some(host_id) {
            return Err(super::host_identity_changed());
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for e in entries.into_iter().flatten() {
            let Some(m) = e.as_object() else {
                return Err(invalid());
            };
            let permit = s(m, "permit_sha256").unwrap_or("");
            if m.len() != 3
                || !s(m, "vm_id").is_some_and(super::is_crag_order_vm_id)
                || !is_digest(permit)
                || !m.get("proven").is_some_and(Value::is_boolean)
                || !seen.insert(permit.to_string())
            {
                return Err(invalid());
            }
            out.push(m.clone());
        }
        Ok(out)
    }

    fn write_deferred_releases(
        &self,
        host_id: &str,
        entries: Vec<Map<String, Value>>,
    ) -> CragResult<()> {
        if !entries.is_empty() {
            let v = serde_json::json!({ "version": 1, "host_id": host_id, "entries": entries.into_iter().map(Value::Object).collect::<Vec<_>>() });
            fsx::publish(
                &self.env,
                &self.paths.deferred_release_file,
                js::stringify(&v).as_bytes(),
                0o600,
                false,
            )?;
        } else if fsx::exists(&self.paths.deferred_release_file) {
            fsx::remove(&self.paths.deferred_release_file)?;
        }
        Ok(())
    }

    /// `saveDeferredRelease(hostId, vmId, permit, proven)`.
    pub fn save_deferred_release(
        &self,
        host_id: &str,
        vm: &str,
        permit: &str,
        proven: bool,
    ) -> CragResult<()> {
        let mut entries = self.read_deferred_releases(host_id)?;
        let index = entries
            .iter()
            .position(|e| s(e, "permit_sha256") == Some(permit));
        if let Some(i) = index {
            if s(&entries[i], "vm_id") != Some(vm) {
                return Err(fail("crag_subscription_invalid_reclaim", 409));
            }
        }
        let mut entry = Map::new();
        entry.insert("vm_id".into(), Value::String(vm.into()));
        entry.insert("permit_sha256".into(), Value::String(permit.into()));
        entry.insert("proven".into(), Value::Bool(proven));
        match index {
            Some(i) => entries[i] = entry,
            None => {
                if entries.len() >= MAX_DEFERRED_RELEASES {
                    return Err(fail("crag_subscription_reclaim_limit", 409));
                }
                entries.push(entry);
            }
        }
        self.write_deferred_releases(host_id, entries)
    }

    /// `removeDeferredRelease(hostId, vmId, permit)`.
    pub fn remove_deferred_release(&self, host_id: &str, vm: &str, permit: &str) -> CragResult<()> {
        let entries = self.read_deferred_releases(host_id)?;
        self.write_deferred_releases(
            host_id,
            entries
                .into_iter()
                .filter(|e| s(e, "vm_id") != Some(vm) || s(e, "permit_sha256") != Some(permit))
                .collect(),
        )
    }

    // ------------------------------------------------------------------ roster sync

    /// `publishInstallBinding(vm, slotPermit, seat, { claims, code })`.
    pub(crate) fn publish_install_binding(
        &self,
        vm: &Value,
        permit: &str,
        seat: u64,
        confirmed: &Confirmed,
    ) -> CragResult<LicenseView> {
        let opts = ActivateOpts {
            seat: Some(seat),
            verified_rights: Some(confirmed.claims.clone()),
            prefer_installed: false,
            candidate_entitlement: Some(confirmed.code.clone()),
        };
        self.license.activate_binding(vm, permit, &opts)?;
        fsx::publish(
            &self.env,
            &self.paths.entitlement_file,
            confirmed.code.as_bytes(),
            0o644,
            false,
        )?;
        let opts = ActivateOpts {
            candidate_entitlement: None,
            ..opts
        };
        Ok(self.license.activate_binding(vm, permit, &opts)?)
    }

    /// `syncRoster(hostId, intent, previous, vm)`: apply a roster intent at the Authority.
    pub async fn sync_roster(
        &self,
        host_id: &str,
        intent: &Map<String, Value>,
        previous: Option<&Previous>,
        vm: Option<&Value>,
    ) -> CragResult<Confirmed> {
        let action = s(intent, "action").unwrap_or("");
        let Some(previous) = previous else {
            return Err(CragError::unavailable());
        };
        if s(intent, "host_id") != Some(host_id)
            || !["upgrade", "bind", "release"].contains(&action)
        {
            return Err(CragError::unavailable());
        }
        let release = action == "release";
        if release
            && (!s(intent, "permit_sha256").is_some_and(is_digest)
                || !intent.get("vm_id").is_some_and(Value::is_string)
                || intent.get("proven") != Some(&Value::Bool(true)))
        {
            return Err(CragError::unavailable());
        }
        fsx::publish(&self.env, &self.paths.marker, b"pending\n", 0o644, false)?;
        let extra = release.then(|| {
            let mut m = Map::new();
            m.insert(
                "vm_id".into(),
                intent.get("vm_id").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "permit_sha256".into(),
                intent.get("permit_sha256").cloned().unwrap_or(Value::Null),
            );
            m
        });
        let key = self.credential(host_id, false)?;
        let data = self
            .authority(
                if action == "bind" { "status" } else { action },
                host_id,
                Some(&key),
                extra.as_ref(),
                true,
            )
            .await?;
        let confirmed = self.verify_rights(host_id, &data, Some(previous), vm)?;
        let next = &confirmed.claims;
        if next.version != 2
            || (release
                && next
                    .roster()
                    .iter()
                    .any(|e| Some(e.permit_sha256.as_str()) == s(intent, "permit_sha256")))
        {
            return Err(invalid_rights());
        }
        if action == "bind" {
            if let Some(re) = intent.get("reissue") {
                let r = re.as_object().cloned().unwrap_or_default();
                let seat = r.get("seat").and_then(js::safe_time);
                let rvm = s(&r, "vm_id").unwrap_or("");
                let digests = [
                    s(&r, "permit_sha256"),
                    s(&r, "payload_key_id"),
                    s(&r, "machine_sha256"),
                ];
                if !r.get("vm_id").is_some_and(Value::is_string)
                    || !is_valid_vm_id(rvm)
                    || seat.is_none_or(|x| x == 0)
                    || !digests.iter().all(|d| d.is_some_and(is_digest))
                {
                    return Err(CragError::unavailable());
                }
                let seat = seat.unwrap_or(0) as u64;
                let entry = next.roster().iter().find(|e| e.seat == seat);
                if let Some(entry) = entry.filter(|e| Some(e.permit_sha256.as_str()) != digests[0])
                {
                    let _ = entry;
                    let changed = || fail("crag_subscription_target_changed", 409);
                    let target = self.find_target(rvm).await?;
                    let Some(target) = target.filter(|t| vm_id(t) == rvm) else {
                        return Err(changed());
                    };
                    if Some(
                        self.license
                            .target_ids(Some(&target), false)?
                            .payload_key_id
                            .as_str(),
                    ) != digests[1]
                    {
                        return Err(changed());
                    }
                    let machine_code = self.license.prepare_binding(&target, false)?;
                    if Some(sha_hex(&machine_code).as_str()) != digests[2] {
                        return Err(changed());
                    }
                    let mut req = Map::new();
                    req.insert("machine_code".into(), Value::String(machine_code));
                    req.insert(
                        "payload_key_id".into(),
                        Value::String(digests[1].unwrap_or("").into()),
                    );
                    let key = self.credential(host_id, false)?;
                    let binding = self
                        .authority("bind", host_id, Some(&key), Some(&req), true)
                        .await?;
                    if !crate::license::token::int_eq_json(seat, binding.get("seat"))
                        || binding.get("entitlement").and_then(Value::as_str)
                            != Some(confirmed.code.as_str())
                    {
                        return Err(invalid_rights());
                    }
                    let permit = binding
                        .get("slot_permit")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    self.publish_install_binding(&target, permit, seat, &confirmed)?;
                    self.clear_roster_intent()?;
                    return Ok(confirmed);
                }
            }
        }
        fsx::publish(
            &self.env,
            &self.paths.entitlement_file,
            confirmed.code.as_bytes(),
            0o644,
            false,
        )?;
        if release && intent.get("reclaim") == Some(&Value::Bool(true)) {
            let rvm = s(intent, "vm_id").unwrap_or("");
            if let Some(target) = self.find_target(rvm).await?.filter(|t| vm_id(t) == rvm) {
                self.license
                    .remove_reclaimed_permit(&target, s(intent, "permit_sha256").unwrap_or(""))?;
            }
        }
        if release && fsx::exists(&self.paths.deferred_release_file) {
            self.remove_deferred_release(
                host_id,
                s(intent, "vm_id").unwrap_or(""),
                s(intent, "permit_sha256").unwrap_or(""),
            )?;
        }
        self.clear_roster_intent()?;
        Ok(confirmed)
    }

    fn reserved(&self, id: &str) -> bool {
        self.lock().runtime_reservations.contains(id)
    }

    /// `replayDeferredReleases(hostId, previous)`: release seats whose teardown was proven.
    pub async fn replay_deferred_releases(
        &self,
        host_id: &str,
        previous: Option<&Previous>,
    ) -> CragResult<Option<Confirmed>> {
        let entries = self.read_deferred_releases(host_id)?;
        let Some(prev0) = previous.filter(|p| p.claims.version == 2) else {
            return Ok(None);
        };
        let mut previous = prev0.clone();
        let mut confirmed: Option<Confirmed> = None;
        let mut blocked = false;
        for entry in entries {
            if entry.get("proven") != Some(&Value::Bool(true)) {
                continue;
            }
            let permit = s(&entry, "permit_sha256").unwrap_or("").to_string();
            let evm = s(&entry, "vm_id").unwrap_or("").to_string();
            if !previous
                .claims
                .roster()
                .iter()
                .any(|i| i.permit_sha256 == permit)
            {
                self.remove_deferred_release(host_id, &evm, &permit)?;
                continue;
            }
            if let Some(target) = self.find_target(&evm).await? {
                let tid = vm_id(&target).to_string();
                if self.reserved(&tid) || self.host.vm_lock_busy(&tid) {
                    continue;
                }
                let Ok(current) = self.license.release_candidate(&target, Some(host_id), true)
                else {
                    continue;
                };
                if current.as_deref() == Some(permit.as_str())
                    && !self.host.confirm_reclaimable_stop(&target).await
                {
                    continue;
                }
                if self.reserved(&tid) || self.host.vm_lock_busy(&tid) {
                    continue;
                }
            }
            self.check_no_intent()?;
            if !blocked {
                self.block_kvm_bindings().await?;
                blocked = true;
            }
            if self.current(host_id, None)?.map(|c| c.code) != Some(previous.code.clone()) {
                return Err(sync_pending());
            }
            let mut intent = Map::new();
            intent.insert("host_id".into(), Value::String(host_id.into()));
            intent.insert("action".into(), Value::String("release".into()));
            for (k, v) in &entry {
                intent.insert(k.clone(), v.clone());
            }
            intent.insert("reclaim".into(), Value::Bool(true));
            intent.insert("deferred".into(), Value::Bool(true));
            self.begin_roster_intent(&intent)?;
            let c = self
                .sync_roster(host_id, &intent, Some(&previous), None)
                .await?;
            previous = c.previous();
            confirmed = Some(c);
        }
        Ok(confirmed)
    }

    /// `reclaimStoppedSeat(vm, rights, runtime)`: take a seat back from a slot whose stop is
    /// confirmed (or that is confirmed not to run CRAG), else from an orphaned roster entry.
    pub async fn reclaim_stopped_seat(
        &self,
        vm: &Value,
        rights: &LocalRights,
        runtime: &RuntimeSnapshot,
    ) -> CragResult<Confirmed> {
        let host_id = rights.host_id.as_str();
        let Some(previous) = rights.previous.clone() else {
            return Err(CragError::unavailable());
        };
        let Some(claims) = rights.claims.clone() else {
            return Err(CragError::unavailable());
        };
        let replayed = self
            .replay_deferred_releases(host_id, Some(&previous))
            .await?;
        if let Some(r) = replayed {
            if r.claims.roster().len() < claims.roster().len() {
                return Ok(r);
            }
        }
        let targets = self.host.list_targets().await?;
        let mut live: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unreadable = false;
        for target in &targets {
            let permit = match self.license.release_candidate(target, Some(host_id), true) {
                Ok(p) => p,
                // A permit belonging to a previous controller does not occupy a seat on this host
                // and must not block orphan cleanup.
                Err(e) if e.code == "license_binding_mismatch" => None,
                Err(_) => {
                    unreadable = true;
                    None
                }
            };
            if let Some(p) = &permit {
                live.insert(p.clone());
            }
            let Some(permit) =
                permit.filter(|p| claims.roster().iter().any(|e| e.permit_sha256 == *p))
            else {
                continue;
            };
            let tid = vm_id(target).to_string();
            if tid == vm_id(vm) || self.reserved(&tid) {
                continue;
            }
            if super::seats::in_transition(target) || self.host.vm_lock_busy(&tid) {
                continue;
            }
            let entry = runtime.get(&tid);
            let non_crag = entry.is_some_and(|e| e.non_crag_confirmed);
            let stopped = vm_status(target) == "stopped"
                && entry.is_some_and(|e| e.stopped_confirmed)
                && self.host.confirm_reclaimable_stop(target).await;
            if !stopped && !non_crag {
                continue;
            }
            if self.reserved(&tid) || self.host.vm_lock_busy(&tid) {
                continue;
            }
            if self.current(host_id, None)?.map(|c| c.code) != Some(previous.code.clone()) {
                return Err(sync_pending());
            }
            let intent = release_intent(host_id, &tid, &permit);
            self.begin_roster_intent(&intent)?;
            return self
                .sync_roster(host_id, &intent, Some(&previous), None)
                .await;
        }
        // Deviation (DIFFERENCES.md): an unreadable permit is "unknown", never "orphaned".
        if !unreadable {
            for entry in claims.roster() {
                if live.contains(&entry.permit_sha256) {
                    continue;
                }
                let intent = release_intent(host_id, "orphaned-slot", &entry.permit_sha256);
                self.begin_roster_intent(&intent)?;
                return self
                    .sync_roster(host_id, &intent, Some(&previous), None)
                    .await;
            }
        }
        Err(fail("slot_limit_reached", 409))
    }

    /// `bindForStart(vm, previous, hostId, payloadKeyId, options, runtime)`.
    pub async fn bind_for_start(
        &self,
        vm: &Value,
        previous: &Previous,
        host_id: &str,
        payload_key_id: &str,
        install: bool,
        runtime: Option<RuntimeSnapshot>,
    ) -> CragResult<Bound> {
        let machine_code = self.license.prepare_binding(vm, !install)?;
        let opts = BindOpts {
            install,
            allow_reissue: true,
            ..Default::default()
        };
        match self
            .bind_target(vm, host_id, previous, &machine_code, payload_key_id, opts)
            .await
        {
            Ok(b) => return Ok(b),
            Err(e) => {
                if e.code != "slot_limit_reached"
                    || previous.claims.version != 2
                    || !self.reserved(vm_id(vm))
                {
                    return Err(e);
                }
            }
        }
        let rights = self.read_local_rights()?;
        if rights.previous.as_ref().map(|p| &p.code) != Some(&previous.code) {
            return Err(sync_pending());
        }
        let runtime = match runtime {
            Some(r) => r,
            None => {
                self.host
                    .runtime_snapshot(SnapshotArgs {
                        host_id: Some(rights.host_id.clone()),
                        claims: rights.claims.clone(),
                        pending: rights.pending,
                        host_only: true,
                        fresh: true,
                        timeout_ms: Some(super::RUNTIME_SNAPSHOT_TIMEOUT_MS),
                    })
                    .await?
            }
        };
        if self.read_local_rights()?.previous.map(|p| p.code)
            != rights.previous.as_ref().map(|p| p.code.clone())
        {
            return Err(sync_pending());
        }
        let reclaimed = self.reclaim_stopped_seat(vm, &rights, &runtime).await?;
        self.bind_target(
            vm,
            host_id,
            &reclaimed.previous(),
            &machine_code,
            payload_key_id,
            opts,
        )
        .await
    }

    /// `assertActive(previous)`.
    pub fn assert_active(&self, previous: Option<&Previous>) -> CragResult<()> {
        match previous {
            Some(p) if (self.env.now_s().max(0) as u64) < p.claims.expires_at => Ok(()),
            _ => Err(fail("host_subscription_inactive", 409)),
        }
    }

    /// `bindTarget(vm, hostId, previous, machineCode, payloadKeyId, opts)`.
    pub async fn bind_target(
        &self,
        vm: &Value,
        host_id: &str,
        previous: &Previous,
        machine_code: &str,
        payload_key_id: &str,
        opts: BindOpts<'_>,
    ) -> CragResult<Bound> {
        self.assert_active(Some(previous))?;
        let reissue = opts.reissue_seat.is_some();
        let prefer_installed = !opts.install;
        let issuer_id = self
            .license
            .target_ids(Some(vm), prefer_installed)?
            .issuer_id;
        let roster = previous.claims.version == 2;
        if roster {
            let mut intent = Map::new();
            intent.insert("host_id".into(), Value::String(host_id.into()));
            intent.insert("action".into(), Value::String("bind".into()));
            if let Some(seat) = opts.reissue_seat {
                let permit = self
                    .license
                    .release_candidate(vm, Some(host_id), prefer_installed)?;
                if !previous
                    .claims
                    .roster()
                    .iter()
                    .any(|e| e.seat == seat && Some(&e.permit_sha256) == permit.as_ref())
                {
                    return Err(invalid_rights());
                }
                intent.insert(
                    "reissue".into(),
                    serde_json::json!({
                        "vm_id": vm_id(vm),
                        "seat": seat,
                        "permit_sha256": permit,
                        "payload_key_id": payload_key_id,
                        "machine_sha256": sha_hex(machine_code),
                    }),
                );
            }
            self.begin_roster_intent(&intent)?;
        }
        let requested: CragResult<Value> = async {
            let key = self.credential(host_id, false)?;
            let mut request = Map::new();
            request.insert("machine_code".into(), Value::String(machine_code.into()));
            request.insert(
                "payload_key_id".into(),
                Value::String(payload_key_id.into()),
            );
            if reissue {
                request.insert("reissue".into(), Value::Bool(true));
            }
            match self
                .authority("bind", host_id, Some(&key), Some(&request), true)
                .await
            {
                Ok(d) => Ok(d),
                Err(error) => {
                    if !opts.allow_reissue
                        || opts.install
                        || reissue
                        || !["payload_key_conflict", "host_binding_conflict"]
                            .contains(&error.code.as_str())
                    {
                        return Err(error);
                    }
                    if !vm_node(vm)
                        && error.code == "payload_key_conflict"
                        && self.license.get_license(vm, true).code()
                            != Some("license_payload_key_mismatch")
                    {
                        return Err(error);
                    }
                    request.insert("reissue".into(), Value::Bool(true));
                    self.authority("bind", host_id, Some(&key), Some(&request), true)
                        .await
                }
            }
        }
        .await;
        let data = match requested {
            Ok(d) => d,
            Err(error) => {
                const CLEARS: [&str; 7] = [
                    "slot_limit_reached",
                    "host_binding_conflict",
                    "host_subscription_inactive",
                    "not_found",
                    "auth_forbidden",
                    "payload_key_unknown",
                    "payload_key_conflict",
                ];
                if roster && (!reissue || CLEARS.contains(&error.code.as_str())) {
                    self.clear_roster_intent()?;
                }
                return Err(error);
            }
        };
        let mut committed = false;
        let outcome: CragResult<Bound> = async {
            let seat = data
                .get("seat")
                .filter(|v| js::is_integer(v))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            if seat <= 0.0 || opts.reissue_seat.is_some_and(|r| seat != r as f64) {
                return Err(invalid_rights());
            }
            let seat = seat as u64;
            let mut vm = vm.clone();
            if let Some(check) = opts.check_target {
                vm = check().await?;
            }
            let actual = self.license.target_ids(Some(&vm), prefer_installed)?;
            if actual.payload_key_id != payload_key_id || actual.issuer_id != issuer_id {
                return Err(fail("crag_subscription_target_changed", 409));
            }
            let permit = data
                .get("slot_permit")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut options = ActivateOpts {
                seat: Some(seat),
                prefer_installed,
                ..Default::default()
            };
            if roster {
                let confirmed = self.verify_rights(
                    host_id,
                    &data,
                    Some(previous),
                    if opts.install { None } else { Some(&vm) },
                )?;
                if opts.install {
                    let activated = self.publish_install_binding(&vm, &permit, seat, &confirmed)?;
                    self.clear_roster_intent()?;
                    return Ok(Bound {
                        seat,
                        activated: Some(activated),
                    });
                }
                options.verified_rights = Some(confirmed.claims.clone());
                let first = ActivateOpts {
                    candidate_entitlement: Some(confirmed.code.clone()),
                    ..options.clone()
                };
                self.license.activate_binding(&vm, &permit, &first)?;
                fsx::publish(
                    &self.env,
                    &self.paths.entitlement_file,
                    confirmed.code.as_bytes(),
                    0o644,
                    false,
                )?;
                committed = true;
            } else if data.get("entitlement").and_then(Value::as_str)
                != Some(previous.code.as_str())
            {
                return Err(invalid_rights());
            }
            let activated = self.license.activate_binding(&vm, &permit, &options)?;
            if roster {
                self.clear_roster_intent()?;
            }
            Ok(Bound {
                seat,
                activated: Some(activated),
            })
        }
        .await;
        if outcome.is_err() && roster && !reissue && !committed {
            self.clear_roster_intent()?;
        }
        if outcome.is_ok() {
            self.forget_released(vm_id(vm));
        }
        outcome
    }

    // ------------------------------------------------------------------ guest publication

    async fn kvm_bindings(&self) -> CragResult<Vec<Value>> {
        if !self.env.linux {
            return Ok(Vec::new());
        }
        let host = self.load(&self.paths.host_file, Some(0o644), 65, None)?;
        let Some(host) = host
            .map(|h| crate::host_id::js_trim(&h).to_string())
            .filter(|h| !h.is_empty())
        else {
            return Ok(Vec::new());
        };
        let targets = self
            .host
            .list_targets()
            .await
            .map_err(|_| super::target_unready())?;
        Ok(targets
            .into_iter()
            .filter(|vm| {
                if vm_node(vm) || !is_kvm_runtime(vm) || vm_status(vm) != "running" {
                    return false;
                }
                // A damaged permit must not leave a previously published guest grant usable.
                self.license
                    .release_candidate(vm, Some(&host), true)
                    .map(|p| p.is_some())
                    .unwrap_or(true)
            })
            .collect())
    }

    /// `blockKvmBindings()`.
    pub(crate) async fn block_kvm_bindings(&self) -> CragResult<()> {
        for vm in self.kvm_bindings().await? {
            self.host.block_kvm_binding(&vm).await?;
        }
        Ok(())
    }

    /// `restoreKvmBindings()`. It checks every running local KVM guest, so it also settles a
    /// pending startup / takeover reconciliation.
    pub(crate) async fn restore_kvm_bindings(&self) -> CragResult<()> {
        let targets = self.kvm_bindings().await?;
        self.lock().reconcile_kvm_targets(&targets);
        let mut failed = false;
        for vm in &targets {
            if self.sync_kvm_binding(vm).await.is_err() {
                failed = true;
            }
        }
        if failed {
            return Err(fail("license_crag_kvm_sync_failed", 503));
        }
        Ok(())
    }

    /// Deliver the current host grant to one running local KVM guest (or block it when the slot's
    /// license is not valid) and record the outcome (#4793). Only a delivery the projection
    /// confirmed (`Ok(true)`: the guest holds the current files and no `sync-pending` fence)
    /// clears the slot's entry; a delivery that did not reach the guest (`Ok(false)`) or failed
    /// stays `Failed`, a block stays `Blocked` so the slot is re-delivered once its license is
    /// valid again.
    async fn sync_kvm_binding(&self, vm: &Value) -> CragResult<bool> {
        let id = vm_id(vm).to_string();
        let lic = self.license.get_license(vm, true);
        let deliver = lic.valid() && lic.scope() == Some("host");
        let r = if deliver {
            self.host.publish_kvm_binding(vm, false).await
        } else {
            self.host.block_kvm_binding(vm).await
        };
        let next = match &r {
            Ok(true) if deliver => None,
            Ok(_) if !deliver => Some(KvmSync {
                state: KvmSyncState::Blocked,
                code: lic.code().unwrap_or("license_invalid").to_string(),
            }),
            Ok(_) => Some(KvmSync {
                state: KvmSyncState::Failed,
                code: "crag_subscription_projection_not_delivered".into(),
            }),
            Err(e) => Some(KvmSync {
                state: KvmSyncState::Failed,
                code: e.code.clone(),
            }),
        };
        self.record_kvm_sync(id, next);
        r
    }

    fn record_kvm_sync(&self, id: String, next: Option<KvmSync>) {
        match next {
            None => {
                self.lock().kvm_sync.remove(&id);
            }
            Some(entry) => {
                if entry.state == KvmSyncState::Failed {
                    tracing::warn!(target: "crag-subscription", vm = %id, code = %entry.code, "KVM guest license sync failed");
                }
                self.lock().kvm_sync.insert(id, entry);
            }
        }
    }

    /// Running local KVM slots whose guest is not confirmed on the current host grant.
    pub fn kvm_sync_pending(&self) -> std::collections::BTreeMap<String, KvmSync> {
        self.lock().kvm_sync.clone()
    }

    /// The 15 s leader job's pass over [`Self::kvm_sync_pending`] (#4793): nothing else touches a
    /// guest fenced by a failed delivery until the host rights change again. After startup or a
    /// leader takeover (`recover()`) every running local KVM guest is checked first, since the
    /// failures another process recorded are gone. Each slot gets at most
    /// [`KVM_SYNC_SLOT_BUDGET`], the pass [`KVM_SYNC_PASS_BUDGET`]. A guest cut short by the
    /// pass deadline gets the first full budget next time.
    pub async fn retry_failed_kvm_bindings(&self) -> CragResult<()> {
        {
            let g = self.lock();
            if g.exclusive.is_some() || (!g.kvm_reconcile_due && g.kvm_sync.is_empty()) {
                return Ok(());
            }
        }
        let targets = self.kvm_bindings().await?;
        let order: Vec<String> = {
            let mut g = self.lock();
            g.reconcile_kvm_targets(&targets);
            let ids: Vec<String> = g.kvm_sync.keys().cloned().collect();
            let at = g
                .kvm_sync_cursor
                .as_ref()
                .and_then(|c| ids.iter().position(|id| id > c))
                .unwrap_or(0);
            ids[at..].iter().chain(&ids[..at]).cloned().collect()
        };
        let started = tokio::time::Instant::now();
        for id in order {
            let left = KVM_SYNC_PASS_BUDGET.saturating_sub(started.elapsed());
            if left.is_zero() || self.exclusive_active() {
                break;
            }
            let Some(vm) = targets.iter().find(|vm| vm_id(vm) == id) else {
                continue;
            };
            let blocked = self
                .lock()
                .kvm_sync
                .get(&id)
                .is_some_and(|e| e.state == KvmSyncState::Blocked);
            if blocked {
                let lic = self.license.get_license(vm, true);
                if !(lic.valid() && lic.scope() == Some("host")) {
                    continue;
                }
            }
            let budget = left.min(KVM_SYNC_SLOT_BUDGET);
            let timed_out = tokio::time::timeout(budget, self.sync_kvm_binding(vm))
                .await
                .is_err();
            if !timed_out || budget == KVM_SYNC_SLOT_BUDGET {
                self.lock().kvm_sync_cursor = Some(id.clone());
            }
            if timed_out {
                self.record_kvm_sync(
                    id,
                    Some(KvmSync {
                        state: KvmSyncState::Failed,
                        code: "crag_subscription_projection_timeout".into(),
                    }),
                );
            }
        }
        Ok(())
    }

    async fn remote_bindings(&self) -> Vec<Value> {
        let Ok(Some(host)) = self.load(&self.paths.host_file, Some(0o644), 65, None) else {
            return Vec::new();
        };
        let host = crate::host_id::js_trim(&host).to_string();
        if host.is_empty() {
            return Vec::new();
        }
        let Ok(targets) = self.host.list_targets().await else {
            return Vec::new();
        };
        targets
            .into_iter()
            .filter(|vm| {
                vm_node(vm)
                    && vm_status(vm) == "running"
                    && self
                        .license
                        .release_candidate(vm, Some(&host), true)
                        .map(|p| p.is_some())
                        .unwrap_or(false)
            })
            .collect()
    }

    /// Push the current host grant to one running remote slot and track failed deliveries so the
    /// 15 s refresh loop can retry once the node returns online.
    async fn sync_remote_binding(&self, vm: &Value) -> CragResult<bool> {
        let id = vm_id(vm).to_string();
        let lic = self.license.get_license(vm, true);
        if !lic.valid() || lic.scope() != Some("host") {
            self.lock().remote_sync_pending.remove(&id);
            return Ok(false);
        }
        let r = if is_kvm_runtime(vm) {
            self.host.publish_kvm_binding(vm, false).await
        } else {
            self.host.publish_cluster_binding(vm, false).await
        };
        match &r {
            Ok(true) => {
                self.lock().remote_sync_pending.remove(&id);
            }
            Ok(false) => {
                self.lock().remote_sync_pending.insert(id.clone());
                tracing::warn!(target: "crag-subscription", vm = %id, "remote slot license sync did not deliver; queued for retry");
            }
            Err(e) => {
                self.lock().remote_sync_pending.insert(id.clone());
                tracing::warn!(target: "crag-subscription", vm = %id, code = %e.code, "remote slot license sync failed; queued for retry");
            }
        }
        r
    }

    /// Running remote node slots whose latest host grant push has not succeeded yet.
    pub fn remote_sync_pending(&self) -> Vec<String> {
        self.lock().remote_sync_pending.iter().cloned().collect()
    }

    /// `pushRemoteOnlineBindings()` (best effort; failures are queued for periodic retry).
    pub(crate) async fn push_remote_online_bindings(&self) -> CragResult<()> {
        let targets = self.remote_bindings().await;
        self.lock().reconcile_remote_targets(&targets);
        for vm in &targets {
            let _ = self.sync_remote_binding(vm).await;
        }
        Ok(())
    }

    /// Retry pending or startup-unverified host grant pushes to running remote cluster slots
    /// (Docker and KVM) so slots on nodes that were offline during a renewal/rebind or across a
    /// controller restart converge without manual intervention.
    pub async fn retry_failed_remote_bindings(&self) -> CragResult<()> {
        {
            let g = self.lock();
            if g.exclusive.is_some()
                || (!g.remote_reconcile_due
                    && !g.kvm_reconcile_due
                    && g.remote_sync_pending.is_empty())
            {
                return Ok(());
            }
        }
        let targets = self.remote_bindings().await;
        let order: Vec<String> = {
            let mut g = self.lock();
            g.reconcile_remote_targets(&targets);
            let ids: Vec<String> = g.remote_sync_pending.iter().cloned().collect();
            let at = g
                .remote_sync_cursor
                .as_ref()
                .and_then(|c| ids.iter().position(|id| id > c))
                .unwrap_or(0);
            ids[at..].iter().chain(&ids[..at]).cloned().collect()
        };
        let started = tokio::time::Instant::now();
        for id in order {
            let left = KVM_SYNC_PASS_BUDGET.saturating_sub(started.elapsed());
            if left.is_zero() || self.exclusive_active() {
                break;
            }
            let Some(vm) = targets.iter().find(|vm| vm_id(vm) == id) else {
                continue;
            };
            let budget = left.min(KVM_SYNC_SLOT_BUDGET);
            let timed_out = tokio::time::timeout(budget, self.sync_remote_binding(vm))
                .await
                .is_err();
            if !timed_out || budget == KVM_SYNC_SLOT_BUDGET {
                self.lock().remote_sync_cursor = Some(id.clone());
            }
            if timed_out {
                self.lock().remote_sync_pending.insert(id.clone());
                tracing::warn!(target: "crag-subscription", vm = %id, "remote slot license sync timed out; queued for retry");
            }
        }
        Ok(())
    }

    /// `syncOnlineBindings({ throwOnLocalFailure })`.
    pub(crate) async fn sync_online_bindings(
        &self,
        throw_on_local_failure: bool,
    ) -> CragResult<()> {
        if let Err(e) = self.restore_kvm_bindings().await {
            if throw_on_local_failure {
                return Err(e);
            }
        }
        self.push_remote_online_bindings().await
    }

    // ------------------------------------------------------------------ teardown (H2)

    /// `teardown(vm, destroy)`: destroy a slot; when it holds a host-subscription seat, release
    /// that seat only after the destroy is confirmed.
    pub async fn teardown<D>(&self, vm: &Value, destroy: D) -> CragResult<TeardownResult>
    where
        D: FnOnce(bool) -> BoxFut<'static, CragResult<TeardownResult>> + Send,
    {
        let result = self.teardown_seat(vm, destroy).await;
        if result.as_ref().is_ok_and(|r| r.ok) {
            // A slot created later under the same id did not hold the seat.
            self.forget_released(vm_id(vm));
        }
        result
    }

    async fn teardown_seat<D>(&self, vm: &Value, destroy: D) -> CragResult<TeardownResult>
    where
        D: FnOnce(bool) -> BoxFut<'static, CragResult<TeardownResult>> + Send,
    {
        if !self.env.linux {
            return destroy(false).await;
        }
        let looked = (|| {
            let host_id = self.identity()?;
            let previous = self.current(&host_id, None)?;
            Ok::<_, CragError>((host_id, previous))
        })();
        let (host_id, previous) = match looked {
            Ok(x) => x,
            Err(e) => {
                if !fsx::exists(&self.paths.entitlement_file) {
                    return destroy(false).await;
                }
                return Err(e);
            }
        };
        let Some(previous) = previous else {
            return destroy(false).await;
        };
        let permit = match self.license.release_candidate(vm, Some(&host_id), true) {
            Ok(p) => p,
            // A slot carrying a permit from another controller does not hold a seat on this host;
            // allow teardown to proceed cleanly instead of blocking delete with 403.
            Err(e) if e.code == "license_binding_mismatch" => None,
            Err(e) => return Err(e.into()),
        };
        let id = vm_id(vm).to_string();
        if previous.claims.version == 1 {
            let Some(permit) = permit else {
                return destroy(false).await;
            };
            return self
                .exclusive(false, move || async move {
                    self.check_no_intent()?;
                    if self.current(&host_id, None)?.map(|c| c.code) != Some(previous.code.clone())
                    {
                        return Err(sync_pending());
                    }
                    self.save_deferred_release(&host_id, &id, &permit, false)?;
                    let mut result = destroy(true).await?;
                    if !result.ok {
                        return Ok(result);
                    }
                    if !result.teardown_confirmed {
                        return Err(fail("crag_subscription_teardown_unconfirmed", 409));
                    }
                    self.save_deferred_release(&host_id, &id, &permit, true)?;
                    result.reclaim_pending = true;
                    Ok(result)
                })
                .await;
        }
        let prior = self.read_roster_intent()?;
        if permit.is_none() && prior.as_ref().and_then(|p| s(p, "vm_id")) != Some(id.as_str()) {
            return destroy(false).await;
        }
        self.exclusive(false, move || async move {
            let saved = self.read_roster_intent()?;
            if let Some(sv) = &saved {
                if s(sv, "action") != Some("release")
                    || s(sv, "vm_id") != Some(id.as_str())
                    || permit
                        .as_deref()
                        .is_some_and(|p| s(sv, "permit_sha256") != Some(p))
                {
                    return Err(sync_pending());
                }
            } else {
                self.check_no_intent()?;
            }
            let now = self.current(&host_id, None)?;
            let mut intent = match saved.clone() {
                Some(sv) => sv,
                None => release_intent_unproven(&host_id, &id, permit.as_deref()),
            };
            if saved.is_none() {
                self.begin_roster_intent(&intent)?;
            }
            let result = destroy(true).await?;
            if !result.ok {
                return Ok(result);
            }
            if !result.teardown_confirmed {
                return Err(fail("crag_subscription_teardown_unconfirmed", 409));
            }
            intent.insert("proven".into(), Value::Bool(true));
            fsx::publish(
                &self.env,
                &self.paths.roster_intent_file,
                js::stringify(&Value::Object(intent.clone())).as_bytes(),
                0o600,
                false,
            )?;
            self.sync_roster(&host_id, &intent, now.as_ref(), None)
                .await?;
            Ok(result)
        })
        .await
    }

    /// `releaseStoppedBinding(vm, { stop })`: free a stopped slot's H2 seat (the stop must be
    /// confirmed by the runtime inventory first).
    pub async fn release_stopped_binding<S>(
        &self,
        vm: &Value,
        stop: Option<S>,
    ) -> CragResult<Released>
    where
        S: FnOnce() -> BoxFut<'static, bool> + Send,
    {
        let unchanged = |supported: bool| Released {
            released: false,
            stopped: false,
            reclaim_supported: supported,
            reclaim_pending: false,
        };
        if !self.env.linux || !fsx::exists(&self.paths.entitlement_file) {
            return Ok(unchanged(false));
        }
        let host_id = self.identity()?;
        let Some(previous) = self.current(&host_id, None)? else {
            return Ok(unchanged(false));
        };
        let current_permit = match self.license.release_candidate(vm, Some(&host_id), true) {
            Ok(p) => p,
            Err(e) if e.code == "license_binding_mismatch" => None,
            Err(e) => return Err(e.into()),
        };
        if previous.claims.version != 2 {
            return Ok(Released {
                reclaim_pending: current_permit.is_some(),
                ..unchanged(false)
            });
        }
        let id = vm_id(vm).to_string();
        let prior = self.read_roster_intent()?;
        let permit = current_permit.clone().or_else(|| {
            prior.as_ref().and_then(|p| {
                (s(p, "action") == Some("release")
                    && p.get("reclaim") == Some(&Value::Bool(true))
                    && s(p, "vm_id") == Some(id.as_str())
                    && p.get("proven") == Some(&Value::Bool(true))
                    && s(p, "permit_sha256").is_some_and(is_digest))
                .then(|| s(p, "permit_sha256").unwrap_or("").to_string())
            })
        });
        let Some(permit) = permit else {
            return Ok(unchanged(true));
        };
        self.exclusive(false, move || async move {
            if self.reserved(&id) {
                return Err(fail("crag_slot_start_busy", 409));
            }
            let saved = self.read_roster_intent()?;
            if let Some(sv) = &saved {
                if s(sv, "action") != Some("release")
                    || sv.get("reclaim") != Some(&Value::Bool(true))
                    || s(sv, "vm_id") != Some(id.as_str())
                    || s(sv, "permit_sha256") != Some(permit.as_str())
                {
                    return Err(sync_pending());
                }
            } else {
                self.check_no_intent()?;
            }
            let now = self.current(&host_id, None)?;
            if now.as_ref().map(|c| &c.code) != Some(&previous.code) {
                return Err(sync_pending());
            }
            let now = now.unwrap_or_else(|| previous.clone());
            if saved.is_none()
                && !now
                    .claims
                    .roster()
                    .iter()
                    .any(|e| e.permit_sha256 == permit)
            {
                return Ok(unchanged(true));
            }
            if current_permit.is_none()
                && saved
                    .as_ref()
                    .is_some_and(|sv| sv.get("proven") == Some(&Value::Bool(true)))
            {
                let sv = saved.clone().unwrap_or_default();
                self.sync_roster(&host_id, &sv, Some(&now), None).await?;
                return Ok(Released {
                    released: true,
                    stopped: false,
                    reclaim_supported: true,
                    reclaim_pending: false,
                });
            }
            if let Some(stop) = stop {
                if !stop().await {
                    return Err(fail("crag_subscription_stop_unconfirmed", 409));
                }
            }
            if !self.host.confirm_reclaimable_stop(vm).await {
                return Err(fail("crag_subscription_stop_unconfirmed", 409));
            }
            if self.reserved(&id) {
                return Err(fail("crag_slot_start_busy", 409));
            }
            if self
                .license
                .release_candidate(vm, Some(&host_id), true)?
                .as_deref()
                != Some(permit.as_str())
            {
                return Err(fail("crag_subscription_target_changed", 409));
            }
            if self.current(&host_id, None)?.map(|c| c.code) != Some(now.code.clone()) {
                return Err(sync_pending());
            }
            let intent = match saved {
                Some(sv) => sv,
                None => {
                    let i = release_intent(&host_id, &id, &permit);
                    self.begin_roster_intent(&i)?;
                    i
                }
            };
            self.sync_roster(&host_id, &intent, Some(&now), None)
                .await?;
            Ok(Released {
                released: true,
                stopped: true,
                reclaim_supported: true,
                reclaim_pending: false,
            })
        })
        .await
    }
}

/// `{ host_id, action: 'release', vm_id, permit_sha256, proven: true, reclaim: true }`.
pub(crate) fn release_intent(host_id: &str, vm: &str, permit: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("host_id".into(), Value::String(host_id.into()));
    m.insert("action".into(), Value::String("release".into()));
    m.insert("vm_id".into(), Value::String(vm.into()));
    m.insert("permit_sha256".into(), Value::String(permit.into()));
    m.insert("proven".into(), Value::Bool(true));
    m.insert("reclaim".into(), Value::Bool(true));
    m
}

/// The teardown intent before the destroy (`proven: false`).
fn release_intent_unproven(host_id: &str, vm: &str, permit: Option<&str>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("host_id".into(), Value::String(host_id.into()));
    m.insert("action".into(), Value::String("release".into()));
    m.insert("vm_id".into(), Value::String(vm.into()));
    // `permit_sha256: permit` with permit null is dropped by JSON.stringify only when undefined;
    // a null permit is written as null.
    m.insert(
        "permit_sha256".into(),
        permit
            .map(|p| Value::String(p.into()))
            .unwrap_or(Value::Null),
    );
    m.insert("proven".into(), Value::Bool(false));
    m
}
