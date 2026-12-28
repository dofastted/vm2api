//! The exit controller (S5 `EgressActor`): every command that touches proxy
//! rows or a slot's `vm.proxy` goes through here, and the exit rule is
//! enforced at the single place slot records are written.
//!
//! **User rule: a slot's exit IP is never changed silently.** `vm.proxy` may
//! change through exactly two doors:
//!
//! 1. **Explicit operator rebind** — panel `POST /proxies/:id/bind`,
//!    `/unbind`, `POST /vms/:id/allocate-proxy`, `PUT /proxies/:id` with a
//!    connection change, import with `bind_vm_id`. Each writes an
//!    [`ExitAudit`] per slot and the outcome carries `exit_changed`.
//! 2. **First exit of a new slot** — create only (Node `allocateForVm`: same owner first,
//!    platform fallback switch, `ok` before `unknown`, fewest bound). A boot of a slot
//!    without any exit is refused with 409 `proxy_required` (SAFEFIX M1, DIFFERENCES D20:
//!    Node allocates there; "never had one" cannot be told from "lost it").
//!
//! Everything else keeps the recorded exit or fails:
//!
//! | event | Node | here |
//! |---|---|---|
//! | boot (start / recover / restart / revive / migration start / reset rebuild) with the bound row enabled, any probe status | keeps it | keeps it |
//! | … bound row parked by the probe (`dead` + error) | moves to another row | keeps it, boots (D13) |
//! | … bound row disabled by the operator, deleted, or IPv6-blocked | moves / refuses | `proxy_unavailable`, `unschedulable: proxy_required` (D1) |
//! | … record without any exit (never had one, or lost it) | allocates a new row | 409 `proxy_required`, record and pool untouched (D20) |
//! | probe verdicts | row health + schedule holds | same; never a binding |
//! | `DELETE /proxies/:id` | clears `vm.proxy` (next boot allocates anew) | keeps `vm.proxy`; next boot → `proxy_unavailable` (D14) |
//! | `unbind` | clears `vm.proxy` (next boot allocates anew) | clears it and marks `exit_released`; boot refuses until an explicit bind (D15) |
//! | `PUT /proxies/:id` connection edit | rewrites the slots the row lists | rewrites and audits every slot whose record names the row (D16) |
//! | control-plane restart | re-reads rows, respawns helpers lazily | re-reads rows, claims running helpers, changes nothing |
//!
//! [`ExitController::write_vm`] runs [`assert_exit_change_allowed`] before
//! every record write; a violation is refused and kept in
//! [`ExitController::violations`] (runtime alarm).

use std::collections::BTreeMap;

use crate::exit::{
    BindPlatform, ExitChange, ExitDecision, ExitError, ExitPurpose, apply_bind_vm_proxy,
    assert_exit_change_allowed, bound_proxy_id, bound_vm_ids_of,
};
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::kind::{VmKind, normalize_vm_kind, str_or_empty, trimmed};
use crate::naming::has_bound_exit;
use crate::proxy_pool::{ApplyOpts, Cascade, ImportResult, Pool, PoolError, ProbeResult};
use crate::schedule_state::{
    HOLD_PROXY, apply_clear_hold, apply_clear_unschedulable, apply_hold, apply_unschedulable,
};
use crate::socks::socks_proxy_url;

/// `unschedulable.detail` prefix of a slot whose exit an operator released.
pub const EXIT_RELEASED_PREFIX: &str = "exit_released:";
/// `unschedulable.detail` prefix of a slot whose bound exit is unusable.
pub const BOUND_UNAVAILABLE_PREFIX: &str = "bound_proxy_unavailable:";

/// Why a slot is being booted (all share one exit rule).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootKind {
    Start,
    Recover,
    Restart,
    /// Automatic revive after a control-plane restart.
    Revive,
    MigrationStart,
    /// Rebuild after `POST /vms/:id/reset` (the record keeps `vm.proxy`).
    ResetRebuild,
}

/// What happened to one slot's exit, kept as a lifecycle event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitAudit {
    pub vm_id: String,
    /// `explicit_bind`, `explicit_unbind`, `explicit_allocate`, `explicit_proxy_edit`,
    /// `explicit_import_bind`, `first_assign`, `proxy_deleted`, `proxy_unavailable`.
    pub kind: &'static str,
    pub from: Option<String>,
    pub to: Option<String>,
    /// The slot now leaves from a different place than before (new id, or same id
    /// with a new endpoint), or lost its exit.
    pub exit_changed: bool,
    pub actor: String,
    pub at_ms: i64,
    pub detail: String,
}

/// Host-side follow-up the caller performs through [`crate::egress::ops`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressAction {
    /// `ensureProxyEgress(proxy)` (create network / iptables / helper, or SIGHUP).
    Ensure(String),
    /// `stopProxyEgress(proxyId)`.
    Stop(String),
    /// Reload the slot so its container follows the (new) network.
    ReloadSlot(String),
}

/// Result of an explicit operator command (the panel response gets `exit_changed`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExplicitOutcome {
    pub exit_changed: bool,
    pub audits: Vec<ExitAudit>,
    pub egress: Vec<EgressAction>,
    pub row: Option<JsObject>,
}

/// Errors of the controller.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("vm_not_found")]
    VmNotFound,
    #[error(transparent)]
    Exit(#[from] ExitError),
    #[error("{0}")]
    Pool(String),
    /// Boot of an exit-less slot with nothing allocatable (Node 409 `proxy_required`).
    #[error("proxy_required")]
    ProxyRequired,
    /// `DELETE /proxies/:id` while a running slot is still attached (Node 409).
    #[error("proxy_still_in_use")]
    ProxyStillInUse(Vec<String>),
}

impl From<PoolError> for ControlError {
    fn from(e: PoolError) -> Self {
        Self::Pool(e.code_str().to_string())
    }
}

impl From<crate::exit::BindError> for ControlError {
    fn from(e: crate::exit::BindError) -> Self {
        Self::Pool(e.to_string())
    }
}

/// Slot records the controller reads and writes (the S1 registry in vm2d; a map in tests).
pub trait SlotRecords {
    fn get(&self, id: &str) -> Option<JsObject>;
    fn ids(&self) -> Vec<String>;
    fn put(&mut self, id: &str, vm: JsObject);
    fn remove(&mut self, id: &str);
}

/// In-memory [`SlotRecords`].
#[derive(Clone, Debug, Default)]
pub struct MemSlots(pub BTreeMap<String, JsObject>);

impl SlotRecords for MemSlots {
    fn get(&self, id: &str) -> Option<JsObject> {
        self.0.get(id).cloned()
    }
    fn ids(&self) -> Vec<String> {
        self.0.keys().cloned().collect()
    }
    fn put(&mut self, id: &str, vm: JsObject) {
        self.0.insert(id.to_string(), vm);
    }
    fn remove(&mut self, id: &str) {
        self.0.remove(id);
    }
}

/// The exit controller: proxy pool + slot records + audit trail.
pub struct ExitController<S: SlotRecords> {
    pub pool: Pool,
    pub slots: S,
    pub audit: Vec<ExitAudit>,
    /// Refused writes (runtime assertion of design D5).
    pub violations: Vec<ExitError>,
    pub now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn endpoint_of(proxy: Option<&JsValue>) -> Option<String> {
    let p = proxy.filter(|p| has_bound_exit(Some(p)))?;
    Some(socks_proxy_url(Some(p), "socks5h").unwrap_or_default())
}

/// Infer the binding platform of a slot record for per-platform bind-limit enforcement.
pub fn slot_bind_platform(vm: &JsObject) -> BindPlatform {
    let v = JsValue::Object(vm.clone());
    for key in ["platform", "family", "kind", "credential_kind", "node_type"] {
        let label = trimmed(v.get(key)).to_ascii_lowercase();
        if matches!(
            label.as_str(),
            "gemini" | "gemini_env" | "google" | "google_ai"
        ) {
            return BindPlatform::Gemini;
        }
    }
    match normalize_vm_kind(&v) {
        VmKind::Codex => BindPlatform::Codex,
        VmKind::Claude => BindPlatform::Claude,
    }
}

impl<S: SlotRecords> ExitController<S> {
    pub fn new(pool: Pool, slots: S) -> Self {
        Self {
            pool,
            slots,
            audit: Vec::new(),
            violations: Vec::new(),
            now_ms: Box::new(|| {
                use crate::util::Clock as _;
                crate::util::SystemClock.now_ms()
            }),
        }
    }

    fn now(&self) -> i64 {
        (self.now_ms)()
    }

    /// The only record write: refuses any `vm.proxy` change `change` does not allow.
    pub fn write_vm(
        &mut self,
        id: &str,
        mut new: JsObject,
        change: ExitChange,
    ) -> Result<(), ExitError> {
        let old = self
            .slots
            .get(id)
            .map(JsValue::Object)
            .unwrap_or(JsValue::Null);
        if let Err(e) = assert_exit_change_allowed(&old, &JsValue::Object(new.clone()), change) {
            self.violations.push(e.clone());
            return Err(e);
        }
        // Once detached, this slot will never receive the old proxy's recovery cascade.
        if change == ExitChange::Explicit
            && let Some(previous) = old.get("proxy").and_then(|p| p.get("id"))
            && !previous.is_null()
            && new.get("proxy").and_then(|p| p.get("id")) != Some(previous)
        {
            apply_clear_hold(&mut new, HOLD_PROXY, Some(previous), self.now());
        }
        self.slots.put(id, new);
        Ok(())
    }

    fn record(&mut self, a: ExitAudit) -> ExitAudit {
        self.audit.push(a.clone());
        a
    }

    fn audit_of(
        &self,
        vm_id: &str,
        kind: &'static str,
        before: &JsObject,
        after: &JsObject,
        actor: &str,
    ) -> ExitAudit {
        let b = JsValue::Object(before.clone());
        let a = JsValue::Object(after.clone());
        let from = bound_proxy_id(&b);
        let to = bound_proxy_id(&a);
        let changed = from != to || endpoint_of(b.get("proxy")) != endpoint_of(a.get("proxy"));
        ExitAudit {
            vm_id: vm_id.to_string(),
            kind,
            from,
            to,
            exit_changed: changed,
            actor: actor.to_string(),
            at_ms: self.now(),
            detail: String::new(),
        }
    }

    fn mark_proxy_required(&mut self, id: &str, detail: String) {
        if let Some(mut vm) = self.slots.get(id) {
            let now = self.now();
            let _ =
                apply_unschedulable(&mut vm, "proxy_required", Some(JsValue::from(detail)), now);
            // Schedule fields only; `vm.proxy` is untouched.
            let _ = self.write_vm(id, vm, ExitChange::Forbidden);
        }
    }

    /// The slot's record names `proxy_id` (a row may still list slots that
    /// moved elsewhere; those stale listings never rewrite a record).
    fn records_exit(&self, vm_id: &str, proxy_id: &str) -> bool {
        self.slots
            .get(vm_id)
            .is_some_and(|vm| bound_proxy_id(&JsValue::Object(vm)).as_deref() == Some(proxy_id))
    }

    /// Every slot whose record names `proxy_id`, listed by the row or not: they
    /// all leave through the same `kin-eg-<id>` network and helper.
    fn slots_naming(&self, proxy_id: &str) -> Vec<String> {
        self.slots
            .ids()
            .into_iter()
            .filter(|id| self.records_exit(id, proxy_id))
            .collect()
    }

    fn released(vm: &JsObject) -> bool {
        vm.get("unschedulable").is_some_and(|u| {
            str_or_empty(u.get("reason")) == "proxy_required"
                && str_or_empty(u.get("detail")).starts_with(EXIT_RELEASED_PREFIX)
        })
    }

    /// Applies probe / enable / disable side effects as `proxy_cooldown` holds
    /// (`reconcileProxyScheduleHold`, vm-registry.mjs:1038). Never touches `vm.proxy`.
    pub fn apply_cascades(&mut self, cascades: &[Cascade]) {
        for c in cascades {
            let (vm_id, proxy_id, failure) = match c {
                Cascade::Disable {
                    vm_id,
                    reason,
                    proxy_id,
                } => (vm_id, proxy_id, Some(reason.as_str())),
                Cascade::Enable {
                    vm_id, proxy_id, ..
                } => (vm_id, proxy_id, None),
            };
            let Some(mut vm) = self.slots.get(vm_id) else {
                continue;
            };
            if reconcile_proxy_hold(&mut vm, proxy_id, failure, self.now()) {
                let _ = self.write_vm(vm_id, vm, ExitChange::Forbidden);
            }
        }
    }

    // -- the two allowed doors ------------------------------------------------

    /// Create: the brand-new slot (already written without an exit) gets its first exit.
    pub fn create_exit(
        &mut self,
        vm_id: &str,
        owner: Option<&str>,
        allow_platform_fallback: bool,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let purpose = ExitPurpose::Create {
            owner_user_id: owner.map(str::to_string),
            allow_platform_fallback,
        };
        self.resolve(vm_id, &purpose, "create")
    }

    /// Create with an operator-picked exit (`proxyPool.bind(picked, id)` + `bindVmProxy`):
    /// only for a record that has no exit yet (the create door).
    pub fn create_bind(&mut self, vm_id: &str, proxy_id: &str) -> Result<ExitAudit, ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        if has_bound_exit(vm.get("proxy")) {
            return Err(ControlError::Pool("proxy_already_bound".into()));
        }
        let plat = slot_bind_platform(&vm);
        let rows_before = self.pool.pool.rows.clone();
        let row = self
            .pool
            .pool
            .bind_with_classifier(proxy_id, vm_id, false, Some(plat), |id| {
                self.slots.get(id).map(|v| slot_bind_platform(&v))
            })
            .map_err(|e| ControlError::Pool(e.to_string()))?;
        let mut next = vm.clone();
        apply_bind_vm_proxy(&mut next, Some(&with_auth(&row)));
        if let Err(e) = self.write_vm(vm_id, next.clone(), ExitChange::AssignWhenUnbound) {
            self.pool.pool.rows = rows_before;
            return Err(e.into());
        }
        let a = self.audit_of(vm_id, "first_assign", &vm, &next, "create");
        Ok(self.record(a))
    }

    /// Start / recover / restart / revive / migration start / reset rebuild.
    /// Keeps the bound exit (any probe status, probe quarantine included);
    /// fails with `proxy_unavailable` — pool untouched — when the bound row is
    /// operator-disabled, deleted or blocked. A slot without any exit is refused
    /// (`proxy_required`, pool and record untouched): a boot never allocates (SAFEFIX M1);
    /// the exit comes from create or an explicit allocate / bind.
    pub fn boot(
        &mut self,
        vm_id: &str,
        _kind: BootKind,
        owner: Option<&str>,
        allow_platform_fallback: bool,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        Self::require_exit(&vm)?;
        let purpose = ExitPurpose::Boot {
            owner_user_id: owner.map(str::to_string),
            allow_platform_fallback,
        };
        self.resolve(vm_id, &purpose, "boot")
    }

    /// Whether [`Self::boot`] would accept this slot, changing nothing: no record write, no
    /// `proxy_required` mark, no audit, pool rows as before. Asked before stopping a running
    /// slot that has to come back.
    pub fn check_boot(
        &mut self,
        vm_id: &str,
        owner: Option<&str>,
        allow_platform_fallback: bool,
    ) -> Result<(), ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        Self::require_exit(&vm)?;
        let purpose = ExitPurpose::Boot {
            owner_user_id: owner.map(str::to_string),
            allow_platform_fallback,
        };
        // `ensure_exit` may re-attach the slot to its row: undo, this is a question only.
        let rows = self.pool.pool.rows.clone();
        let decision =
            crate::exit::ensure_exit(&mut self.pool.pool, &JsValue::Object(vm), &purpose);
        self.pool.pool.rows = rows;
        match decision? {
            ExitDecision::NoneAvailable => Err(ControlError::ProxyRequired),
            _ => Ok(()),
        }
    }

    fn require_exit(vm: &JsObject) -> Result<(), ControlError> {
        if has_bound_exit(vm.get("proxy")) {
            return Ok(());
        }
        if Self::released(vm) {
            let detail = str_or_empty(vm.get("unschedulable").and_then(|u| u.get("detail")));
            return Err(ControlError::Exit(ExitError::ProxyUnavailable {
                proxy_id: detail.trim_start_matches(EXIT_RELEASED_PREFIX).to_string(),
                reason: "exit_released".into(),
            }));
        }
        // Record and pool untouched (as Node's "nothing allocatable" answer); the callers
        // that mark 不可调度 on this refusal (reset rebuild) keep doing so.
        Err(ControlError::ProxyRequired)
    }

    fn resolve(
        &mut self,
        vm_id: &str,
        purpose: &ExitPurpose,
        actor: &str,
    ) -> Result<Option<ExitAudit>, ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        let rows_before = self.pool.pool.rows.clone();
        match crate::exit::ensure_exit(&mut self.pool.pool, &JsValue::Object(vm.clone()), purpose) {
            Ok(ExitDecision::Keep(row)) => {
                // Same id: refresh the record's endpoint fields from the row (Node
                // `bindVmProxy`). A legacy record without an id is left as it is.
                let same_id = bound_proxy_id(&JsValue::Object(vm.clone()))
                    == row.get("id").map(JsValue::to_js_string);
                let mut next = vm.clone();
                apply_bind_vm_proxy(&mut next, Some(&with_auth(&row)));
                if same_id && next != vm {
                    self.write_vm(vm_id, next, ExitChange::Forbidden)?;
                }
                Ok(None)
            }
            Ok(ExitDecision::Assigned(row)) => {
                let mut next = vm.clone();
                apply_bind_vm_proxy(&mut next, Some(&with_auth(&row)));
                if let Err(e) = self.write_vm(vm_id, next.clone(), ExitChange::AssignWhenUnbound) {
                    self.pool.pool.rows = rows_before;
                    return Err(e.into());
                }
                let a = self.audit_of(vm_id, "first_assign", &vm, &next, actor);
                Ok(Some(self.record(a)))
            }
            Ok(ExitDecision::NoneAvailable) => Err(ControlError::ProxyRequired),
            Err(e) => {
                // ensure_exit never moves rows on refusal; keep that a hard guarantee.
                self.pool.pool.rows = rows_before;
                if let ExitError::ProxyUnavailable { proxy_id, reason } = &e {
                    self.mark_proxy_required(
                        vm_id,
                        format!("{BOUND_UNAVAILABLE_PREFIX}{proxy_id}"),
                    );
                    let a = ExitAudit {
                        vm_id: vm_id.to_string(),
                        kind: "proxy_unavailable",
                        from: Some(proxy_id.clone()),
                        to: Some(proxy_id.clone()),
                        exit_changed: false,
                        actor: actor.to_string(),
                        at_ms: self.now(),
                        detail: reason.clone(),
                    };
                    self.record(a);
                }
                Err(e.into())
            }
        }
    }

    // -- explicit operator commands -------------------------------------------

    fn explicit_rewrite(
        &mut self,
        vm_id: &str,
        proxy: Option<&JsObject>,
        kind: &'static str,
        actor: &str,
    ) -> Result<ExitAudit, ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        let mut next = vm.clone();
        apply_bind_vm_proxy(&mut next, proxy);
        let now = self.now();
        match proxy {
            Some(_) => {
                if Self::released(&next)
                    || next.get("unschedulable").is_some_and(|u| {
                        str_or_empty(u.get("detail")).starts_with(BOUND_UNAVAILABLE_PREFIX)
                    })
                {
                    let _ = apply_clear_unschedulable(&mut next, "proxy_rebind", now);
                }
            }
            None => {
                let from = bound_proxy_id(&JsValue::Object(vm.clone())).unwrap_or_default();
                let _ = apply_unschedulable(
                    &mut next,
                    "proxy_required",
                    Some(JsValue::from(format!("{EXIT_RELEASED_PREFIX}{from}"))),
                    now,
                );
            }
        }
        self.write_vm(vm_id, next.clone(), ExitChange::Explicit)?;
        let a = self.audit_of(vm_id, kind, &vm, &next, actor);
        Ok(self.record(a))
    }

    /// `POST /proxies/:id/bind { vm_id }`.
    pub fn explicit_bind(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let Some(vm) = self.slots.get(vm_id) else {
            return Err(ControlError::VmNotFound);
        };
        let plat = slot_bind_platform(&vm);
        let row =
            self.pool
                .pool
                .bind_with_classifier(proxy_id, vm_id, false, Some(plat), |id| {
                    self.slots.get(id).map(|v| slot_bind_platform(&v))
                })?;
        let audit = self.explicit_rewrite(vm_id, Some(&with_auth(&row)), "explicit_bind", actor)?;
        let id = str_or_empty(row.get("id"));
        Ok(ExplicitOutcome {
            exit_changed: audit.exit_changed,
            audits: vec![audit],
            egress: vec![
                EgressAction::Ensure(id),
                EgressAction::ReloadSlot(vm_id.to_string()),
            ],
            row: Some(row),
        })
    }

    /// `POST /proxies/:id/unbind { vm_id? }`: the slots lose their exit and stay
    /// `proxy_required` until an explicit bind (boot will not allocate for them).
    pub fn explicit_unbind(
        &mut self,
        proxy_id: &str,
        vm_id: Option<&str>,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let removed = self.pool.pool.unbind(proxy_id, vm_id)?;
        let mut out = ExplicitOutcome::default();
        for v in removed {
            if !self.records_exit(&v, proxy_id) {
                continue;
            }
            let a = self.explicit_rewrite(&v, None, "explicit_unbind", actor)?;
            out.exit_changed |= a.exit_changed;
            out.audits.push(a);
        }
        let row = self.pool.pool.row(proxy_id).cloned();
        if row.as_ref().is_some_and(|r| bound_vm_ids_of(r).is_empty()) {
            out.egress.push(EgressAction::Stop(proxy_id.to_string()));
        }
        out.row = row;
        Ok(out)
    }

    /// `POST /vms/:id/allocate-proxy` (Node `allocateForVm(vmId)`: no owner, no fallback).
    pub fn explicit_allocate(
        &mut self,
        vm_id: &str,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let empty = std::collections::HashSet::new();
        self.explicit_allocate_with_filter(vm_id, actor, &empty, false)
    }

    /// `POST /vms/:id/allocate-proxy` enforcing same-pool `/24` exclusivity and optional
    /// zero-inject datacenter ISP exclusion.
    pub fn explicit_allocate_with_filter(
        &mut self,
        vm_id: &str,
        actor: &str,
        forbidden_subnets: &std::collections::HashSet<String>,
        forbid_datacenter: bool,
    ) -> Result<ExplicitOutcome, ControlError> {
        let Some(vm) = self.slots.get(vm_id) else {
            return Err(ControlError::VmNotFound);
        };
        let plat = slot_bind_platform(&vm);
        let row = self
            .pool
            .pool
            .allocate_for_vm_with_filter_and_platform(
                vm_id,
                None,
                false,
                forbidden_subnets,
                forbid_datacenter,
                Some(plat),
                |id| self.slots.get(id).map(|v| slot_bind_platform(&v)),
            )
            .ok_or_else(|| ControlError::Pool("no_free_proxy".into()))?;
        let audit =
            self.explicit_rewrite(vm_id, Some(&with_auth(&row)), "explicit_allocate", actor)?;
        Ok(ExplicitOutcome {
            exit_changed: audit.exit_changed,
            audits: vec![audit],
            egress: vec![
                EgressAction::Ensure(str_or_empty(row.get("id"))),
                EgressAction::ReloadSlot(vm_id.to_string()),
            ],
            row: Some(row),
        })
    }

    /// `PUT /proxies/:id`: a connection change moves every bound slot's exit with the row.
    pub fn explicit_update_proxy(
        &mut self,
        proxy_id: &str,
        patch: &JsObject,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let r = self.pool.update(proxy_id, patch)?;
        let mut out = ExplicitOutcome {
            row: Some(r.row.clone()),
            ..Default::default()
        };
        let bound = self.slots_naming(proxy_id);
        if (r.connection_changed || r.domain_forward_changed || r.dns_disable_svcb_https_changed)
            && (!bound.is_empty() || !bound_vm_ids_of(&r.row).is_empty())
        {
            out.egress.push(EgressAction::Ensure(proxy_id.to_string()));
        }
        if !r.connection_changed {
            return Ok(out);
        }
        let auth = with_auth(&r.row);
        for v in bound {
            let mut a = self.explicit_rewrite(&v, Some(&auth), "explicit_proxy_edit", actor)?;
            // Same id, new endpoint: the exit changed even if the URL compare missed a field.
            a.exit_changed = true;
            if let Some(last) = self.audit.last_mut() {
                last.exit_changed = true;
            }
            out.exit_changed = true;
            out.audits.push(a);
            out.egress.push(EgressAction::ReloadSlot(v));
        }
        Ok(out)
    }

    /// `POST /proxies/import` (+ `bind_vm_id`: explicit bind of the first new row).
    pub fn import(
        &mut self,
        text: &str,
        extra: &JsObject,
        bind_vm_id: Option<&str>,
        actor: &str,
    ) -> Result<(ImportResult, Option<ExplicitOutcome>), ControlError> {
        let mut result = self.pool.import_lines(text, extra);
        let bound = match (bind_vm_id, result.added.first_mut()) {
            (Some(vm), Some(first)) if self.slots.get(vm).is_some() => {
                let id = str_or_empty(first.get("id"));
                let plat = self.slots.get(vm).map(|v| slot_bind_platform(&v));
                match self
                    .pool
                    .pool
                    .bind_with_classifier(&id, vm, false, plat, |s| {
                        self.slots.get(s).map(|v| slot_bind_platform(&v))
                    }) {
                    Ok(row) => {
                        let mut a = self.explicit_rewrite(
                            vm,
                            Some(&with_auth(&row)),
                            "explicit_import_bind",
                            actor,
                        )?;
                        a.detail = id.clone();
                        *first = row.clone();
                        Some(ExplicitOutcome {
                            exit_changed: a.exit_changed,
                            audits: vec![a],
                            egress: vec![
                                EgressAction::Ensure(id),
                                EgressAction::ReloadSlot(vm.to_string()),
                            ],
                            row: Some(row),
                        })
                    }
                    Err(_) => None,
                }
            }
            _ => None,
        };
        Ok((result, bound))
    }

    /// `POST /proxies/:id/enable|disable`: row state + holds only.
    pub fn set_enabled(&mut self, proxy_id: &str, on: bool) -> Result<JsObject, ControlError> {
        let row = self.pool.set_enabled(proxy_id, on)?;
        let now = self.now();
        let unavailable = format!("{BOUND_UNAVAILABLE_PREFIX}{proxy_id}");
        for id in self.slots_naming(proxy_id) {
            let Some(mut vm) = self.slots.get(&id) else {
                continue;
            };
            let before = vm.clone();
            if on {
                apply_clear_hold(&mut vm, HOLD_PROXY, Some(&JsValue::from(proxy_id)), now);
                // A boot attempted while disabled also set the persistent refusal.
                if vm.get("unschedulable").is_some_and(|u| {
                    str_or_empty(u.get("reason")) == "proxy_required"
                        && str_or_empty(u.get("detail")) == unavailable
                }) {
                    let _ = apply_clear_unschedulable(&mut vm, "proxy_rebind", now);
                }
            } else {
                reconcile_proxy_hold(&mut vm, proxy_id, Some("proxy_manually_disabled"), now);
            }
            if vm != before {
                self.write_vm(&id, vm, ExitChange::Forbidden)?;
            }
        }
        Ok(row)
    }

    /// `DELETE /proxies/:id`. Refused while a running slot is still attached to
    /// the exit's network (`attached`, from Docker). The bound slots keep
    /// `vm.proxy` and become `proxy_required` — their next boot reports
    /// `proxy_unavailable` instead of quietly taking another exit.
    pub fn delete_proxy(
        &mut self,
        proxy_id: &str,
        attached: &[String],
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        if !attached.is_empty() {
            return Err(ControlError::ProxyStillInUse(attached.to_vec()));
        }
        let removed = self.pool.remove(proxy_id)?;
        let mut out = ExplicitOutcome {
            egress: vec![EgressAction::Stop(proxy_id.to_string())],
            ..Default::default()
        };
        for v in self.slots_naming(proxy_id) {
            self.mark_proxy_required(&v, format!("{BOUND_UNAVAILABLE_PREFIX}{proxy_id}"));
            let a = ExitAudit {
                vm_id: v.clone(),
                kind: "proxy_deleted",
                from: Some(proxy_id.to_string()),
                to: Some(proxy_id.to_string()),
                exit_changed: false,
                actor: actor.to_string(),
                at_ms: self.now(),
                detail: String::new(),
            };
            out.audits.push(self.record(a));
        }
        out.row = Some(removed);
        Ok(out)
    }

    /// `PUT /proxies/config`.
    pub fn update_config(&mut self, patch: &JsObject) -> Result<Vec<String>, ControlError> {
        Ok(self.pool.update_config(patch)?)
    }

    /// One probe verdict: row health + holds; bindings never move.
    pub fn probe_result(
        &mut self,
        proxy_id: &str,
        result: &ProbeResult,
        opts: &ApplyOpts,
    ) -> Vec<Cascade> {
        let now = self.now();
        let cascades = self.pool.apply_probe_result(proxy_id, result, opts, now);
        self.apply_cascades(&cascades);
        cascades
    }

    /// Slot deletion (after the container is confirmed gone): the slot leaves every row.
    pub fn slot_deleted(&mut self, vm_id: &str) {
        self.pool.pool.unbind_vm(vm_id);
        self.slots.remove(vm_id);
    }

    /// vm2d restart: rows are re-read from the store as they are. Bindings and
    /// records stay exactly as persisted; helpers are claimed separately
    /// ([`crate::egress::ops::Egress::claim`]).
    pub fn reload_rows(
        &mut self,
        rows: &[JsObject],
        stored_config: Option<&JsObject>,
        boot_at_ms: i64,
    ) {
        let new_id = std::mem::replace(&mut self.pool.new_id, Box::new(String::new));
        let uses = std::mem::replace(&mut self.pool.uses_host_egress, Box::new(|_, _| true));
        let now_fn = std::mem::replace(&mut self.pool.pool.now_ms, Box::new(|| 0));
        let node_of = std::mem::replace(&mut self.pool.pool.vm_node_of, Box::new(|_| None));
        let platform_of = std::mem::replace(&mut self.pool.pool.vm_platform_of, Box::new(|_| None));
        let eligibility = self.pool.pool.eligibility.take();
        self.pool = Pool::load(rows, stored_config, boot_at_ms);
        self.pool.new_id = new_id;
        self.pool.uses_host_egress = uses;
        self.pool.pool.now_ms = now_fn;
        self.pool.pool.vm_node_of = node_of;
        self.pool.pool.vm_platform_of = platform_of;
        self.pool.pool.eligibility = eligibility;
    }
}

/// `_withAuth(p)`: what `bindVmProxy` copies into `vm.proxy`.
pub fn with_auth(p: &JsObject) -> JsObject {
    let pv = JsValue::Object(p.clone());
    let mut o = JsObject::new();
    if crate::naming::is_local_egress_proxy(Some(&pv)) {
        o.set(
            "id",
            p.get("id")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(crate::naming::LOCAL_EGRESS_ID)),
        );
        o.set("url", "");
        o.set("host", "local");
        o.set("port", 0.0);
        o.set("scheme", "local");
        o.set("kind", "local");
        o.set("username", JsValue::Null);
        o.set("password", JsValue::Null);
        return o;
    }
    o.set("id", p.get("id").cloned().unwrap_or(JsValue::Null));
    o.set(
        "url",
        socks_proxy_url(Some(&pv), "socks5").unwrap_or_default(),
    );
    o.set(
        "scheme",
        p.get("scheme")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or_else(|| JsValue::from("socks5")),
    );
    o.set("host", p.get("host").cloned().unwrap_or(JsValue::Null));
    o.set("port", p.get("port").cloned().unwrap_or(JsValue::Null));
    o.set(
        "username",
        p.get("username")
            .filter(|v| v.truthy())
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    o.set(
        "password",
        p.get("password").cloned().unwrap_or(JsValue::Null),
    );
    o.set(
        "domain_forward",
        p.get("domain_forward") == Some(&JsValue::Bool(true)),
    );
    o.set(
        "dns_disable_svcb_https",
        p.get("dns_disable_svcb_https") == Some(&JsValue::Bool(true)),
    );
    o
}

fn automatic_proxy_hold(message: &str) -> bool {
    // /^(egress_down|proxy_probe_failed)(:|$)|\|proxy=/
    for p in ["egress_down", "proxy_probe_failed"] {
        if let Some(rest) = message.strip_prefix(p) {
            if rest.is_empty() || rest.starts_with(':') {
                return true;
            }
        }
    }
    message.contains("|proxy=")
}

/// `reconcileProxyScheduleHold(projectRoot, id, proxyId, failure)` on a record;
/// true when the record changed.
pub fn reconcile_proxy_hold(
    vm: &mut JsObject,
    proxy_id: &str,
    failure: Option<&str>,
    now_ms: i64,
) -> bool {
    if vm.get("proxy").and_then(|p| p.get("id")) != Some(&JsValue::from(proxy_id)) {
        return false;
    }
    let hold = vm.get("schedule_hold").filter(|h| h.truthy()).cloned();
    let tag = hold
        .as_ref()
        .and_then(|h| h.get("detail"))
        .and_then(|d| d.get("tag"))
        .cloned();
    let message = hold
        .as_ref()
        .and_then(|h| h.get("detail"))
        .map(|d| str_or_empty(d.get("message")))
        .unwrap_or_default();
    if hold
        .as_ref()
        .is_some_and(|h| str_or_empty(h.get("reason")) != HOLD_PROXY)
    {
        return false;
    }
    let manual = message == "proxy_manually_disabled";
    // Older gateways could leave the previous exit's manual hold on a rebound slot.
    let previous_exit = tag
        .as_ref()
        .and_then(JsValue::as_str)
        .is_some_and(|id| !id.is_empty() && id != proxy_id);
    if manual && !previous_exit {
        return false;
    }
    match failure {
        Some(f) => {
            if tag == Some(JsValue::from(proxy_id)) && message == f {
                return false;
            }
            let mut d = JsObject::new();
            d.set("tag", proxy_id);
            d.set("message", f);
            apply_hold(vm, HOLD_PROXY, Some(JsValue::Object(d)), now_ms).is_ok()
        }
        None => {
            if hold.is_none() {
                return false;
            }
            if tag != Some(JsValue::from(proxy_id)) && !manual && !automatic_proxy_hold(&message) {
                return false;
            }
            apply_clear_hold(vm, HOLD_PROXY, tag.as_ref(), now_ms);
            true
        }
    }
}

#[cfg(test)]
mod check_boot_tests {
    use super::*;
    use crate::json_bridge::from_serde;
    use serde_json::{Value, json};

    fn object(v: Value) -> JsObject {
        from_serde(&v).as_object().cloned().expect("object")
    }

    fn controller(proxy: Value, rows: Vec<Value>) -> ExitController<MemSlots> {
        let rows: Vec<JsObject> = rows.into_iter().map(object).collect();
        let mut slots = MemSlots::default();
        slots.0.insert(
            "vm-a-01".into(),
            object(json!({ "id": "vm-a-01", "proxy": proxy })),
        );
        ExitController::new(Pool::load(&rows, None, 0), slots)
    }

    fn row(enabled: bool, bound: &[&str]) -> Value {
        json!({ "id": "px-1", "scheme": "socks5", "host": "10.0.0.1", "port": 1080,
                "enabled": enabled, "status": "ok", "bound_vm_ids": bound })
    }

    #[test]
    fn proxy_import_reports_the_binding_in_both_views() {
        let mut c = controller(Value::Null, vec![]);
        let (result, bound) = c
            .import("127.0.0.1:1080", &JsObject::new(), Some("vm-a-01"), "admin")
            .unwrap();
        let bound = bound.unwrap().row.unwrap();
        assert_eq!(bound_vm_ids_of(&bound), ["vm-a-01"]);
        assert_eq!(bound_vm_ids_of(&result.added[0]), bound_vm_ids_of(&bound));
    }

    fn listed(c: &ExitController<MemSlots>) -> Vec<String> {
        crate::proxy_pool::degraded_pool_ids_of(&c.pool.config)
    }

    #[test]
    fn proxy_import_lists_new_and_matched_rows_by_credentials() {
        let mut known = row(true, &[]);
        known["host"] = json!("192.0.2.1");
        known["username"] = json!("user-a");
        known["password"] = json!("pass-a");
        let mut c = controller(Value::Null, vec![known]);
        let text = "user-b:pass-b@192.0.2.1:1080\nuser-b:pass-b@192.0.2.1:1080\n[2001:db8::1]:1080";
        c.import(text, &JsObject::new(), None, "admin").unwrap();
        assert!(listed(&c).is_empty());

        // Same host:port, other credentials: only the row that has them is listed.
        let extra = object(json!({ "degradedPool": true }));
        let text = "user-b:pass-b@192.0.2.1:1080\n[2001:db8::1]:1080\n192.0.2.9:1080";
        let (result, _) = c.import(text, &extra, None, "admin").unwrap();
        assert_eq!((result.added.len(), result.degraded_pool_added), (1, 3));
        let hosts: Vec<String> = listed(&c)
            .iter()
            .map(|id| str_or_empty(c.pool.pool.row(id).unwrap().get("host")))
            .collect();
        assert_eq!(hosts, ["192.0.2.9", "192.0.2.1", "2001:db8::1"]);
        assert!(!listed(&c).contains(&"px-1".to_owned()));

        let (again, _) = c.import(text, &extra, None, "admin").unwrap();
        assert_eq!(again.degraded_pool_added, 0);
    }

    #[test]
    fn proxy_config_checks_the_degraded_pool_list() {
        let local =
            json!({ "id": "px-local", "scheme": "local", "host": "local", "kind": "local" });
        let mut c = controller(Value::Null, vec![row(true, &[]), local]);
        let patch = |ids: Value| object(json!({ "degraded_pool_ids": ids }));
        c.pool
            .update_config(&patch(json!([" px-1 ", "", "px-1"])))
            .unwrap();
        assert_eq!(listed(&c), ["px-1"]);
        // The check a degraded switch repeats under the lock that binds.
        assert!(c.pool.allows_degraded_switch("px-1"));
        assert!(!c.pool.allows_degraded_switch("px-2"));
        for (ids, code) in [
            (json!("px-1"), "invalid_degraded_pool_ids"),
            (json!(["px-gone"]), "degraded_pool_proxy_not_found"),
            (json!(["px-local"]), "degraded_pool_local_unsupported"),
        ] {
            let err = c.pool.update_config(&patch(ids)).unwrap_err();
            assert_eq!(err.code_str(), code);
        }
        // A deleted row stays listed and may be saved again; `[]` clears the list.
        c.pool.remove("px-1").unwrap();
        c.pool.update_config(&patch(json!(["px-1"]))).unwrap();
        assert_eq!(listed(&c), ["px-1"]);
        c.pool.update_config(&patch(json!([]))).unwrap();
        assert!(listed(&c).is_empty());
        assert!(c.pool.allows_degraded_switch("px-2"));
    }

    #[test]
    fn proxy_config_keeps_degraded_pool_changes_of_two_administrators() {
        let rows = ["px-1", "px-2", "px-3"].map(|id| {
            let mut r = row(true, &[]);
            r["id"] = json!(id);
            r
        });
        let local =
            json!({ "id": "px-local", "scheme": "local", "host": "local", "kind": "local" });
        let mut c = controller(Value::Null, [rows.to_vec(), vec![local]].concat());
        let mut save = |patch: Value| {
            let saved = c.pool.update_config(&object(patch));
            (saved.map_err(|e| e.code_str().to_owned()).err(), listed(&c))
        };
        save(json!({ "degraded_pool_ids": ["px-1"] }));
        // Both opened the page while the list was `px-1`.
        save(json!({ "degraded_pool_add": [" px-2 ", "px-2"], "degraded_pool_remove": [] }));
        let (error, ids) =
            save(json!({ "degraded_pool_add": ["px-3"], "degraded_pool_remove": ["px-1"] }));
        assert_eq!(error, None);
        assert_eq!(ids, ["px-2", "px-3"]);

        // A refused patch changes nothing; an unknown id to remove and `null` are no change.
        for (patch, code) in [
            (
                json!({ "degraded_pool_add": "px-1" }),
                Some("invalid_degraded_pool_ids"),
            ),
            (
                json!({ "degraded_pool_remove": [1] }),
                Some("invalid_degraded_pool_ids"),
            ),
            (
                json!({ "degraded_pool_add": ["px-gone"], "degraded_pool_remove": ["px-2"] }),
                Some("degraded_pool_proxy_not_found"),
            ),
            (
                json!({ "degraded_pool_add": ["px-local"] }),
                Some("degraded_pool_local_unsupported"),
            ),
            (
                json!({ "degraded_pool_add": null, "degraded_pool_remove": ["px-gone"] }),
                None,
            ),
        ] {
            let (error, ids) = save(patch.clone());
            assert_eq!(error.as_deref(), code, "{patch}");
            assert_eq!(ids, ["px-2", "px-3"], "{patch}");
        }
        // Sent together, the edits apply on top of the replacement.
        let (_, ids) = save(json!({ "degraded_pool_ids": ["px-1", "px-2"],
            "degraded_pool_remove": ["px-2"], "degraded_pool_add": ["px-3"] }));
        assert_eq!(ids, ["px-1", "px-3"]);
    }

    #[test]
    fn proxy_boot_keeps_the_egress_policy_of_the_edited_row() {
        let vm = "vm-a-01";
        let mut c = controller(Value::Null, vec![row(true, &[])]);
        c.explicit_bind("px-1", vm, "admin").unwrap();
        let policy = object(json!({"domain_forward":true, "dns_disable_svcb_https":true}));
        let edit = c.explicit_update_proxy("px-1", &policy, "admin").unwrap();
        assert_eq!(edit.egress, [EgressAction::Ensure("px-1".into())]);
        c.boot(vm, BootKind::Restart, None, false).unwrap();
        let proxy = c.slots.0[vm].get("proxy").unwrap();
        assert_eq!(proxy.get("domain_forward"), Some(&JsValue::Bool(true)));
        assert_eq!(
            crate::egress::config::proxy_dns_empty_types(Some(proxy)),
            [64., 65.]
        );
    }

    #[test]
    fn proxy_rebind_releases_only_the_previous_exit_hold() {
        let mut other = row(true, &[]);
        other["id"] = json!("px-2");
        other["host"] = json!("10.0.0.2");
        let mut c = controller(Value::Null, vec![row(true, &[]), other]);
        let vm = "vm-a-01";
        c.explicit_bind("px-1", vm, "admin").unwrap();
        c.set_enabled("px-1", false).unwrap();
        c.explicit_bind("px-2", vm, "admin").unwrap();
        assert!(c.slots.0[vm].get("schedule_hold").is_none());
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
        c.set_enabled("px-2", false).unwrap();
        c.set_enabled("px-1", true).unwrap();
        assert_eq!(
            c.slots.0[vm].get("schedulable"),
            Some(&JsValue::Bool(false))
        );
        c.explicit_unbind("px-2", Some(vm), "admin").unwrap();
        c.explicit_bind("px-1", vm, "admin").unwrap();
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
    }

    #[test]
    fn proxy_probe_recovers_an_old_binding_hold_but_never_a_current_manual_disable() {
        use crate::proxy_pool::ProbeScope;
        let vm = "vm-a-01";
        let mut c = controller(Value::Null, vec![row(true, &[])]);
        c.explicit_bind("px-1", vm, "admin").unwrap();
        // A record saved by an older gateway after switching from a disabled exit.
        let detail = object(json!({"tag":"px-old", "message":"proxy_manually_disabled"}));
        apply_hold(
            c.slots.0.get_mut(vm).unwrap(),
            HOLD_PROXY,
            Some(JsValue::Object(detail)),
            1,
        )
        .unwrap();
        let ok = ProbeResult::ok(ProbeScope::Socks);
        let opts = ApplyOpts::default();
        c.probe_result("px-1", &ok, &opts);
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
        let failure = ProbeResult::fail(ProbeScope::Socks, "proxy_connect_failed");
        for _ in 0..2 {
            c.probe_result("px-1", &failure, &opts);
        }
        assert_eq!(
            c.slots.0[vm].get("schedulable"),
            Some(&JsValue::Bool(false))
        );
        c.probe_result("px-1", &ok, &opts);
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
        c.set_enabled("px-1", false).unwrap();
        c.probe_result("px-1", &ok, &opts);
        assert_eq!(
            c.slots.0[vm].get("schedulable"),
            Some(&JsValue::Bool(false))
        );
    }

    #[test]
    fn proxy_enable_and_disable_follow_the_slot_even_when_the_row_lost_it() {
        let vm = "vm-a-01";
        let mut c = controller(
            json!({"id":"px-1","host":"10.0.0.1","port":1080}),
            vec![row(true, &[])],
        );
        c.set_enabled("px-1", false).unwrap();
        assert_eq!(
            c.slots.0[vm].get("schedulable"),
            Some(&JsValue::Bool(false))
        );
        assert!(c.boot(vm, BootKind::Start, None, false).is_err());
        c.set_enabled("px-1", true).unwrap();
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
    }

    #[test]
    fn proxy_enable_unblocks_a_boot_refused_by_that_disable_only() {
        let vm = "vm-a-01";
        let mut c = controller(Value::Null, vec![row(true, &[])]);
        c.explicit_bind("px-1", vm, "admin").unwrap();
        c.set_enabled("px-1", false).unwrap();
        assert!(c.boot(vm, BootKind::Start, None, false).is_err());
        c.set_enabled("px-1", true).unwrap();
        assert!(c.slots.0[vm].get("unschedulable").is_none());
        assert_eq!(c.slots.0[vm].get("schedulable"), Some(&JsValue::Bool(true)));
        c.set_enabled("px-1", false).unwrap();
        apply_unschedulable(c.slots.0.get_mut(vm).unwrap(), "no_credential", None, 1).unwrap();
        c.set_enabled("px-1", true).unwrap();
        assert_eq!(
            c.slots.0[vm].get("schedulable"),
            Some(&JsValue::Bool(false))
        );
    }

    #[test]
    fn answers_like_a_boot_and_changes_nothing() {
        let bound = json!({ "id": "px-1", "host": "10.0.0.1", "port": 1080 });
        let cases = [
            // usable
            (bound.clone(), vec![row(true, &["vm-a-01"])], None),
            // usable, the row lost the slot: a boot re-attaches, the question must not
            (bound.clone(), vec![row(true, &[])], None),
            (
                bound.clone(),
                vec![row(false, &["vm-a-01"])],
                Some("proxy_disabled"),
            ),
            (bound.clone(), vec![], Some("proxy_not_found")),
            (Value::Null, vec![row(true, &[])], Some("ProxyRequired")),
        ];
        for (proxy, rows, refusal) in cases {
            let mut c = controller(proxy.clone(), rows);
            let rows_before = c.pool.pool.rows.clone();
            let record_before = c.slots.0["vm-a-01"].clone();
            let out = c.check_boot("vm-a-01", None, true);
            match refusal {
                None => assert!(out.is_ok(), "{proxy}: {out:?}"),
                Some(want) => {
                    let text = format!("{:?}", out.expect_err(want));
                    assert!(text.contains(want), "{text}");
                }
            }
            assert_eq!(c.pool.pool.rows, rows_before);
            assert_eq!(c.slots.0["vm-a-01"], record_before);
            assert!(c.audit.is_empty());
        }
    }
}
