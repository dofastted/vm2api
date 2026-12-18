//! vm2-slot's [`PackageExit`] over the process's one exit controller (vm2-panel
//! `ProxyService`): `attachProxy` of a package commit (vm-package.mjs:2105-2205).
//!
//! A package commit is an operator command on the slot it writes (import creates the slot, a
//! write-back (PUT) replaces its package). Every exit change goes through the controller's
//! write door with an audit (`explicit_*` kinds, actor `package`), never as a silent rebind:
//! * the record is written with `ExitChange::Explicit` (an import of an existing slot with
//!   another exit) or `AssignWhenUnbound` (a brand-new record);
//! * a failed create rolls back: the slot leaves every row and a row this commit created is
//!   removed (Node `revertEnsuredProxy` + `unbindVm`).
//!
//! Pool changes are saved like the proxy routes do (`ProxyPersistence::save`); the egress of a
//! bound row is ensured by the slot's next boot (`bringUpImportedVm` → start), as in Node.

use parking_lot::Mutex;
use std::sync::Arc;
use vm2_panel::handlers::proxies::{ProxyService, SharedSlots};
use vm2_slot::exit::{ExitChange, apply_bind_vm_proxy};
use vm2_slot::exit_control::{
    BOUND_UNAVAILABLE_PREFIX, EXIT_RELEASED_PREFIX, ExitAudit, ExitController, with_auth,
};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::package_import::PackageExit;
use vm2_slot::schedule_state::{apply_clear_unschedulable, apply_unschedulable};

pub struct ControllerPackageExit {
    pub svc: Arc<ProxyService>,
    /// `afoBackendModeStore.getConfig().allow_platform_proxy_fallback` (admin import).
    pub allow_platform_fallback: Arc<dyn Fn() -> bool + Send + Sync>,
    /// Audits of the last commit (tests / the panel's lifecycle sink).
    pub audits: Mutex<Vec<ExitAudit>>,
}

type Ctl = ExitController<SharedSlots>;
type Fail = (String, String);

fn fail(code: &str, message: &str) -> Fail {
    (code.to_owned(), message.to_owned())
}

fn bind_message(code: &str) -> &'static str {
    if code == "proxy_bind_limit" {
        "代理绑定数量已满"
    } else {
        "绑定代理失败"
    }
}

impl ControllerPackageExit {
    pub fn new(
        svc: Arc<ProxyService>,
        allow_platform_fallback: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Self {
        Self {
            svc,
            allow_platform_fallback,
            audits: Mutex::new(Vec::new()),
        }
    }

    /// Run `f` on the controller (the trait is synchronous; the lifecycle runs on the
    /// multi-thread runtime, same pattern as vm2d's `ProxyExit`) and persist a pool change.
    fn with<R>(&self, f: impl FnOnce(&mut Ctl) -> R) -> R {
        // Lock order (SLOTRISK): controller, then record lock.
        debug_assert!(
            !vm2_slot::vm_file::record_lock_held(),
            "exit controller taken while holding a vm.json record lock"
        );
        let svc = self.svc.clone();
        let run = move || {
            tokio::runtime::Handle::current().block_on(async move {
                let mut ctl = svc.ctl.lock().await;
                let before = ctl.pool.rows().to_vec();
                let out = f(&mut ctl);
                if ctl.pool.rows() != before.as_slice() {
                    if let Err(e) = svc
                        .persistence
                        .save(ctl.pool.rows(), &ctl.pool.config)
                        .await
                    {
                        tracing::warn!(error = %e, "[package] proxy pool save failed");
                    }
                }
                out
            })
        };
        tokio::task::block_in_place(run)
    }

    /// `bindVmProxy(projectRoot, id, getProxyByIdWithAuth(row))` through the controller's door.
    fn write_bound(
        ctl: &mut Ctl,
        vm_id: &str,
        row: Option<&JsObject>,
        kind: &'static str,
    ) -> Result<ExitAudit, Fail> {
        let Some(vm) = vm2_slot::exit_control::SlotRecords::get(&ctl.slots, vm_id) else {
            return Err(fail("vm_not_found", "vm not found"));
        };
        let mut next = vm.clone();
        apply_bind_vm_proxy(&mut next, row.map(with_auth).as_ref());
        let now = (ctl.now_ms)();
        match row {
            // SAFEFIX M1: clearing the exit marks the record like the panel's unbind
            // (`proxy_required` + `exit_released:<old id>`): no boot gives it a new exit.
            None if vm2_slot::naming::has_bound_exit(vm.get("proxy")) => {
                let from = vm2_slot::exit::bound_proxy_id(&JsValue::Object(vm.clone()))
                    .unwrap_or_default();
                let _ = apply_unschedulable(
                    &mut next,
                    "proxy_required",
                    Some(JsValue::from(format!("{EXIT_RELEASED_PREFIX}{from}"))),
                    now,
                );
            }
            // A new exit lifts the released / unusable marker (`proxy_rebind`, as the panel's bind).
            Some(_)
                if next.get("unschedulable").is_some_and(|u| {
                    let d = u
                        .get("detail")
                        .map(JsValue::to_js_string)
                        .unwrap_or_default();
                    u.get("reason").and_then(JsValue::as_str) == Some("proxy_required")
                        && (d.starts_with(EXIT_RELEASED_PREFIX)
                            || d.starts_with(BOUND_UNAVAILABLE_PREFIX))
                }) =>
            {
                let _ = apply_clear_unschedulable(&mut next, "proxy_rebind", now);
            }
            _ => {}
        }
        let change = if vm2_slot::naming::has_bound_exit(vm.get("proxy")) {
            ExitChange::Explicit
        } else {
            ExitChange::AssignWhenUnbound
        };
        ctl.write_vm(vm_id, next.clone(), change)
            .map_err(|e| fail("proxy_bind_failed", &e.to_string()))?;
        let from = vm
            .get("proxy")
            .and_then(|p| p.get("id"))
            .and_then(JsValue::as_str)
            .map(str::to_owned);
        let to = next
            .get("proxy")
            .and_then(|p| p.get("id"))
            .and_then(JsValue::as_str)
            .map(str::to_owned);
        let audit = ExitAudit {
            vm_id: vm_id.to_owned(),
            kind,
            exit_changed: from != to,
            from,
            to,
            actor: "package".into(),
            at_ms: (ctl.now_ms)(),
            detail: String::new(),
        };
        ctl.audit.push(audit.clone());
        Ok(audit)
    }

    fn note(&self, a: ExitAudit) {
        (self.svc.audit)(&a);
        self.audits.lock().push(a);
    }
}

// Unnamed proxies are exported with a JSON null. Do not stringify it as a name.
fn package_proxy_label(spec: &JsObject) -> Option<&str> {
    spec.get("label").and_then(JsValue::as_str)
}

impl PackageExit for ControllerPackageExit {
    fn exists(&self, proxy_id: &str) -> bool {
        self.with(|c| c.pool.pool.row(proxy_id).is_some())
    }

    fn find_socks_owner(&self, spec: &JsObject) -> Option<Option<String>> {
        let key = vm2_slot::proxy_pool::parse_socks5_fields(spec)?.key();
        self.with(|c| {
            c.pool
                .rows()
                .iter()
                .find(|r| vm2_slot::proxy_pool::row_dedup_key(r) == key)
                .map(|r| {
                    r.get("owner_user_id")
                        .filter(|v| v.truthy())
                        .map(JsValue::to_js_string)
                })
        })
    }

    fn attach_socks(
        &self,
        vm_id: &str,
        spec: &JsObject,
        owner: Option<&str>,
    ) -> Result<(String, bool), Fail> {
        let r = self.with(|c| {
            let owner_v = owner.map(JsValue::from);
            let label = package_proxy_label(spec);
            let (created, row) =
                c.pool
                    .ensure_socks(spec, owner_v.as_ref(), label)
                    .map_err(|e| {
                        let kind = spec
                            .get("kind")
                            .filter(|v| v.truthy())
                            .map(JsValue::to_js_string)
                            .unwrap_or_else(|| "socks5".into())
                            .to_uppercase();
                        fail(e.code_str(), &format!("{kind} 无法写入"))
                    })?;
            let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
            // domain_forward / dns_disable_svcb_https flags of a new or unbound row.
            let mut flag_patch = JsObject::new();
            let mut prev = JsObject::new();
            for k in ["domain_forward", "dns_disable_svcb_https"] {
                if let Some(JsValue::Bool(b)) = spec.get(k) {
                    flag_patch.set(k, *b);
                    prev.set(k, row.get(k).is_some_and(|v| v.truthy()));
                }
            }
            let unbound = vm2_slot::exit::bound_vm_ids_of(&row).is_empty();
            let restore = (!flag_patch.is_empty() && !created && unbound).then(|| prev.clone());
            if !flag_patch.is_empty() && (created || unbound) {
                let _ = c.pool.update(&id, &flag_patch);
            }
            let revert = |c: &mut Ctl| {
                if let Some(p) = &restore {
                    let _ = c.pool.update(&id, p);
                }
                if created {
                    let _ = c.pool.remove(&id);
                }
            };
            let bound = match c.pool.pool.bind(&id, vm_id, false) {
                Ok(b) => b,
                Err(e) => {
                    revert(c);
                    let code = e.to_string();
                    return Err(fail(&code, bind_message(&code)));
                }
            };
            match Self::write_bound(c, vm_id, Some(&bound), "explicit_import_bind") {
                Ok(a) => Ok((id, created, a)),
                Err(e) => {
                    c.pool.pool.unbind_vm(vm_id);
                    revert(c);
                    Err(e)
                }
            }
        })?;
        self.note(r.2);
        Ok((r.0, r.1))
    }

    fn attach_local(&self, vm_id: &str) -> Result<String, Fail> {
        let (id, a) = self.with(|c| {
            let local = c.pool.pool.ensure_local_for_node(None);
            let bound = c
                .pool
                .pool
                .bind(&local, vm_id, false)
                .map_err(|_| fail("proxy_bind_failed", "绑定直连出口失败"))?;
            let id = bound.get("id").map(JsValue::to_js_string).unwrap_or(local);
            let a = Self::write_bound(c, vm_id, Some(&bound), "explicit_import_bind")?;
            Ok::<_, Fail>((id, a))
        })?;
        self.note(a);
        Ok(id)
    }

    fn attach_override(&self, vm_id: &str, proxy_id: &str) -> Result<String, Fail> {
        let (id, a) = self.with(|c| {
            if c.pool.pool.row(proxy_id).is_none() {
                return Err(fail("proxy_not_found", "指定的代理不存在"));
            }
            let bound = c.pool.pool.bind(proxy_id, vm_id, false).map_err(|e| {
                let code = e.to_string();
                fail(&code, bind_message(&code))
            })?;
            let id = bound
                .get("id")
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            let a = Self::write_bound(c, vm_id, Some(&bound), "explicit_import_bind")?;
            Ok::<_, Fail>((id, a))
        })?;
        self.note(a);
        Ok(id)
    }

    fn attach_allocate(&self, vm_id: &str, owner: Option<&str>) -> Result<String, Fail> {
        let fallback = (self.allow_platform_fallback)();
        let (id, a) = self.with(|c| {
            let row = c
                .pool
                .pool
                .allocate_for_vm(vm_id, owner, fallback)
                .ok_or_else(|| fail("no_available_proxy", "没有可用的出口代理"))?;
            let id = row.get("id").map(JsValue::to_js_string).unwrap_or_default();
            let a = Self::write_bound(c, vm_id, Some(&row), "explicit_allocate")?;
            Ok::<_, Fail>((id, a))
        })?;
        self.note(a);
        Ok(id)
    }

    fn detach(&self, vm_id: &str) {
        let a = self.with(|c| {
            c.pool.pool.unbind_vm(vm_id);
            Self::write_bound(c, vm_id, None, "explicit_unbind").ok()
        });
        if let Some(a) = a {
            self.note(a);
        }
    }

    fn rollback_create(&self, vm_id: &str, created_proxy: Option<&str>) {
        self.with(|c| {
            c.pool.pool.unbind_vm(vm_id);
            if let Some(p) = created_proxy {
                let _ = c.pool.remove(p);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_slot::proxy_pool::Pool;

    fn spec() -> JsObject {
        JsObject::new()
            .with("kind", "socks5")
            .with("host", "192.0.2.1")
            .with("port", 1080.0)
    }

    #[test]
    fn empty_package_label_does_not_create_a_literal_null_name() {
        let exported = vm2_slot::package::proxy_document(Some(&JsValue::Object(spec())), None);
        let exported = exported.as_object().unwrap();
        assert_eq!(exported.get("label"), Some(&JsValue::Null));
        for fields in [spec(), exported.clone(), spec().with("label", "  ")] {
            let mut pool = Pool::load(&[], None, 0);
            let (created, row) = pool
                .ensure_socks(&fields, None, package_proxy_label(&fields))
                .unwrap();
            assert!(created);
            assert!(row.get("label").and_then(JsValue::as_str).is_none());
        }
    }

    #[test]
    fn proxy_label_is_preserved_on_create_and_reuse() {
        let mut pool = Pool::load(&[], None, 0);
        let named = spec().with("label", "  Office  ");
        let (created, row) = pool
            .ensure_socks(&named, None, package_proxy_label(&named))
            .unwrap();
        assert!(created);
        assert_eq!(row.get("label").and_then(JsValue::as_str), Some("Office"));
        let unnamed = spec().with("label", JsValue::Null);
        let (created, reused) = pool
            .ensure_socks(&unnamed, None, package_proxy_label(&unnamed))
            .unwrap();
        assert!(!created);
        assert_eq!(reused.get("id"), row.get("id"));
        assert_eq!(
            reused.get("label").and_then(JsValue::as_str),
            Some("Office")
        );
    }
}
