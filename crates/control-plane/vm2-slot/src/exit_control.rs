//! Single write gate for `vm.proxy`: a slot's exit IP never changes silently —
//! only explicit operator actions or first assignment on create may alter it.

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

pub const EXIT_RELEASED_PREFIX: &str = "exit_released:";
pub const BOUND_UNAVAILABLE_PREFIX: &str = "bound_proxy_unavailable:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootKind {
    Start,
    Recover,
    Restart,
    Revive,
    MigrationStart,
    ResetRebuild,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitAudit {
    pub vm_id: String,
    pub kind: &'static str,
    pub from: Option<String>,
    pub to: Option<String>,
    pub exit_changed: bool,
    pub actor: String,
    pub at_ms: i64,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressAction {
    Ensure(String),
    Stop(String),
    ReloadSlot(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExplicitOutcome {
    pub exit_changed: bool,
    pub audits: Vec<ExitAudit>,
    pub egress: Vec<EgressAction>,
    pub row: Option<JsObject>,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("vm_not_found")]
    VmNotFound,
    #[error(transparent)]
    Exit(#[from] ExitError),
    #[error("{0}")]
    Pool(String),
    #[error("proxy_required")]
    ProxyRequired,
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

pub trait SlotRecords {
    fn get(&self, id: &str) -> Option<JsObject>;
    fn ids(&self) -> Vec<String>;
    fn put(&mut self, id: &str, vm: JsObject);
    fn remove(&mut self, id: &str);
}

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

pub struct ExitController<S: SlotRecords> {
    pub pool: Pool,
    pub slots: S,
    pub audit: Vec<ExitAudit>,
    pub violations: Vec<ExitError>,
    pub now_ms: Box<dyn Fn() -> i64 + Send + Sync>,
}

fn endpoint_of(proxy: Option<&JsValue>) -> Option<String> {
    let p = proxy.filter(|p| has_bound_exit(Some(p)))?;
    Some(socks_proxy_url(Some(p), "socks5h").unwrap_or_default())
}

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
            let _ = self.write_vm(id, vm, ExitChange::Forbidden);
        }
    }

    fn records_exit(&self, vm_id: &str, proxy_id: &str) -> bool {
        self.slots
            .get(vm_id)
            .is_some_and(|vm| bound_proxy_id(&JsValue::Object(vm)).as_deref() == Some(proxy_id))
    }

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

    pub fn create_bind(&mut self, vm_id: &str, proxy_id: &str) -> Result<ExitAudit, ControlError> {
        let vm = self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        if has_bound_exit(vm.get("proxy")) {
            return Err(ControlError::Pool("proxy_already_bound".into()));
        }
        let rows_before = self.pool.pool.rows.clone();
        let row = self
            .pool
            .pool
            .bind(proxy_id, vm_id, false)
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
        // `ensure_exit` may re-attach the slot to its row; restore rows since `check_boot` is read-only.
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
                // Roll back pool rows on refusal so a failed boot never mutates bindings.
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

    pub fn bind_degraded_exit(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let row = self
            .pool
            .pool
            .row(proxy_id)
            .ok_or(crate::exit::BindError::NotFound)?;
        self.pool.degraded_switch_seats(row)?;
        self.explicit_bind(proxy_id, vm_id, actor)
    }

    pub fn explicit_bind(
        &mut self,
        proxy_id: &str,
        vm_id: &str,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        let row = self.pool.pool.bind(proxy_id, vm_id, false)?;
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

    pub fn explicit_allocate(
        &mut self,
        vm_id: &str,
        actor: &str,
    ) -> Result<ExplicitOutcome, ControlError> {
        let empty = std::collections::HashSet::new();
        self.explicit_allocate_with_filter(vm_id, actor, &empty, false)
    }

    pub fn explicit_allocate_with_filter(
        &mut self,
        vm_id: &str,
        actor: &str,
        forbidden_subnets: &std::collections::HashSet<String>,
        forbid_datacenter: bool,
    ) -> Result<ExplicitOutcome, ControlError> {
        self.slots.get(vm_id).ok_or(ControlError::VmNotFound)?;
        let row = self
            .pool
            .pool
            .allocate_for_vm_with_filter(vm_id, None, false, forbidden_subnets, forbid_datacenter)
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
                match self.pool.pool.bind(&id, vm, false) {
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

    /// Keeps bound slots' `vm.proxy` as `proxy_required` so next boot fails instead of rebinding.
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

    pub fn update_config(&mut self, patch: &JsObject) -> Result<Vec<String>, ControlError> {
        Ok(self.pool.update_config(patch)?)
    }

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

    pub fn slot_deleted(&mut self, vm_id: &str) {
        self.pool.pool.unbind_vm(vm_id);
        self.slots.remove(vm_id);
    }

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
        let eligibility = self.pool.pool.eligibility.take();
        self.pool = Pool::load(rows, stored_config, boot_at_ms);
        self.pool.new_id = new_id;
        self.pool.uses_host_egress = uses;
        self.pool.pool.now_ms = now_fn;
        self.pool.pool.vm_node_of = node_of;
        self.pool.pool.eligibility = eligibility;
    }
}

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
    for p in ["egress_down", "proxy_probe_failed"] {
        if let Some(rest) = message.strip_prefix(p) {
            if rest.is_empty() || rest.starts_with(':') {
                return true;
            }
        }
    }
    message.contains("|proxy=")
}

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
    fn degraded_switch_rechecks_health_without_changing_manual_binding() {
        let vm = "vm-a-01";
        let mut next = row(true, &[]);
        next["id"] = json!("px-next");
        next["host"] = json!("next.example");
        let mut c = controller(Value::Null, vec![row(true, &[]), next]);
        c.explicit_bind("px-1", vm, "admin").unwrap();
        c.pool
            .update_config(&object(json!({"degraded_pool_ids": ["px-next"]})))
            .unwrap();
        assert!(c.pool.allows_degraded_switch("px-next"));
        for status in ["fail", "unknown"] {
            c.pool.pool.rows[1].set("status", status);
            let err = c
                .bind_degraded_exit("px-next", vm, "slot_patch")
                .unwrap_err();
            assert_eq!(err.to_string(), "proxy_disabled", "switched to {status}");
            assert_eq!(bound_vm_ids_of(&c.pool.pool.rows[0]), [vm]);
            assert!(bound_vm_ids_of(&c.pool.pool.rows[1]).is_empty());
        }
        c.pool.pool.rows[1].set("status", "ok");
        c.pool
            .update_config(&object(json!({"degraded_pool_ids": ["px-1"]})))
            .unwrap();
        let err = c
            .bind_degraded_exit("px-next", vm, "slot_patch")
            .unwrap_err();
        assert_eq!(err.to_string(), "degraded_pool_changed");
        c.pool
            .update_config(&object(json!({"degraded_pool_ids": [], "bind_limit": 1})))
            .unwrap();
        c.pool.pool.bind("px-next", "vm-codex", false).unwrap();
        let err = c
            .bind_degraded_exit("px-next", vm, "slot_patch")
            .unwrap_err();
        assert_eq!(err.to_string(), "proxy_bind_limit");
        assert_eq!(bound_vm_ids_of(&c.pool.pool.rows[0]), [vm]);
        c.pool.pool.unbind_vm("vm-codex");
        c.bind_degraded_exit("px-next", vm, "slot_patch").unwrap();
        assert!(bound_vm_ids_of(&c.pool.pool.rows[0]).is_empty());
        assert_eq!(bound_vm_ids_of(&c.pool.pool.rows[1]), [vm]);
        c.explicit_bind("px-1", vm, "admin").unwrap();
        c.pool.pool.rows[1].set("status", "fail");
        c.explicit_bind("px-next", vm, "admin").unwrap();
        assert_eq!(bound_vm_ids_of(&c.pool.pool.rows[1]), [vm]);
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
        save(json!({ "degraded_pool_add": [" px-2 ", "px-2"], "degraded_pool_remove": [] }));
        let (error, ids) =
            save(json!({ "degraded_pool_add": ["px-3"], "degraded_pool_remove": ["px-1"] }));
        assert_eq!(error, None);
        assert_eq!(ids, ["px-2", "px-3"]);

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
            (bound.clone(), vec![row(true, &["vm-a-01"])], None),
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
