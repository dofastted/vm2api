use std::collections::BTreeSet;

use crate::naming::is_local_egress_proxy;
use crate::owner::{next_numeric_index, pad_vm};
use crate::vm_file::{Patch, is_valid_vm_id};

use super::super::{Done, StartOpts};
use super::{
    BuiltRecord, ComputerSpecStore, CreateSpec, JsObject, JsValue, RecordFactory, SlotLifecycle,
    StepError, js_trim,
};

struct CreateUndo<'a> {
    lc: std::sync::Arc<SlotLifecycle>,
    factory: &'a dyn RecordFactory,
    built: &'a BuiltRecord,
    reservation: Reservation<'a>,
    wrote: bool,
    mirrored: bool,
    armed: bool,
}

impl CreateUndo<'_> {
    fn undo_local(&self) {
        let id = self.reservation.id.as_str();
        if self.wrote {
            let _ = std::fs::remove_file(self.lc.deps.store.record_path(id));
        }
        self.factory.discard(id, self.built);
        if self.built.record.contains_key("computer_spec_snapshot") {
            ComputerSpecStore::new(crate::identity::custom_spec::computer_specs_root(
                &self.lc.deps.project_root,
                &self.lc.deps.env,
            ))
            .unpin_slot(id);
        }
        self.lc.deps.exit.release_create(id);
    }

    async fn run(mut self) {
        if self.mirrored {
            if self
                .lc
                .deps
                .mirror
                .delete(&self.reservation.id)
                .await
                .is_err()
            {
                self.lc
                    .mirror_failures
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            self.mirrored = false;
        }
        self.undo_local();
        self.armed = false;
        self.reservation.release();
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.reservation.release();
    }
}

impl Drop for CreateUndo<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.undo_local();
        if !self.mirrored {
            return;
        }
        // Keep ID reserved until async PG delete finishes so a concurrent retry cannot lose its fresh row.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let lc = self.lc.clone();
            let id = self.reservation.id.clone();
            self.reservation.held = false;
            rt.spawn(async move {
                if lc.deps.mirror.delete(&id).await.is_err() {
                    lc.mirror_failures
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                if let Ok(mut s) = lc.reserved.lock() {
                    s.remove(&id);
                }
            });
        }
    }
}

fn has_exit(vm: &JsObject) -> bool {
    let p = vm.get("proxy");
    p.and_then(|p| p.get("url")).is_some_and(JsValue::truthy) || is_local_egress_proxy(p)
}

fn deferred_crag(code: &str) -> bool {
    code.starts_with("license_")
        || matches!(
            code,
            "slot_limit_reached"
                | "crag_subscription_unavailable"
                | "crag_subscription_authority_unavailable"
        )
}

struct Reservation<'a> {
    set: &'a std::sync::Mutex<BTreeSet<String>>,
    id: String,
    held: bool,
}

impl Reservation<'_> {
    fn release(&mut self) {
        if self.held {
            self.held = false;
            if let Ok(mut s) = self.set.lock() {
                s.remove(&self.id);
            }
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn sanitize_requested_id(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

impl SlotLifecycle {
    pub fn allocate_id(&self, spec: &CreateSpec) -> Result<(String, u64), StepError> {
        let pending = self.deps.mirror.pending_deletes();
        let mut reserved = self.reserved.lock().expect("reserved lock");
        let mut seen: Vec<JsValue> = Vec::new();
        for f in crate::vm_file::list_vm_record_files(&self.deps.store.vms_dir()) {
            let stem = f.trim_end_matches(".json");
            if let Some(vm) = self.read(stem) {
                // A file whose internal id differs still occupies its filename stem.
                if vm.get("id").map(JsValue::to_js_string).as_deref() != Some(stem) {
                    let mut o = JsObject::new();
                    o.set("id", stem);
                    seen.push(JsValue::Object(o));
                }
                seen.push(JsValue::Object(vm));
            }
        }
        for h in spec
            .historic_ids
            .iter()
            .chain(pending.iter())
            .chain(reserved.iter())
        {
            let mut o = JsObject::new();
            o.set("id", h.as_str());
            seen.push(JsValue::Object(o));
        }
        let idx = next_numeric_index(seen.iter());
        let raw = spec
            .requested_id
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("vm-{}", pad_vm(idx as f64)));
        let id = sanitize_requested_id(&raw);
        if !is_valid_vm_id(&id) {
            return Err(StepError::new(400, "invalid_id", "invalid id"));
        }
        if self.deps.store.exists(&id) || reserved.contains(&id) || pending.contains(&id) {
            return Err(StepError::new(409, "vm_id_exists", "vm id exists"));
        }
        // Check and insert under the same lock so concurrent creates cannot claim the same ID.
        reserved.insert(id.clone());
        Ok((id, idx))
    }

    pub(super) fn live_records(&self) -> Vec<JsObject> {
        crate::vm_file::scan_vm_records(&self.deps.store.vms_dir())
            .0
            .into_iter()
            .map(|(_, v)| v)
            .collect()
    }

    pub async fn create(
        self: &std::sync::Arc<Self>,
        spec: CreateSpec,
        factory: &dyn RecordFactory,
    ) -> Result<Done, StepError> {
        let (id, idx) = self.allocate_id(&spec)?;
        let mut reservation = Reservation {
            set: &self.reserved,
            id: id.clone(),
            held: true,
        };
        // Queue the job first so it owns the slot lock across build/write;
        // `build_with_cluster` must never submit to this slot's queue (deadlock).
        let (in_tx, in_rx) = tokio::sync::oneshot::channel::<()>();
        let (go_tx, go_rx) = tokio::sync::oneshot::channel::<AfterWrite>();
        let job = {
            let this = self.clone();
            let id2 = id.clone();
            let exec = self.exec.clone();
            tokio::spawn(async move {
                let id3 = id2.clone();
                exec.run(&id3, move || async move {
                    let _ = in_tx.send(());
                    match go_rx.await {
                        Ok(spec2) => Some(this.create_after_write(&id2, &spec2).await),
                        Err(_) => None,
                    }
                })
                .await
            })
        };
        let slot_job_failed =
            |e: &dyn std::fmt::Display| StepError::new(500, "slot_job_failed", &e.to_string());
        if in_rx.await.is_err() {
            reservation.release();
            return Err(match job.await {
                Ok(Err(e)) => slot_job_failed(&e),
                Ok(Ok(_)) => slot_job_failed(&"slot job ended before the create"),
                Err(e) => slot_job_failed(&e),
            });
        }
        let live = self.live_records();
        let built = factory
            .build_with_cluster(&id, idx, &live, self.deps.cluster.as_deref())
            .await?;
        let mut undo = CreateUndo {
            lc: self.clone(),
            factory,
            built: &built,
            reservation,
            wrote: false,
            mirrored: false,
            armed: true,
        };
        // Mark both flags before awaiting write so cancellation rolls back whichever half landed.
        undo.wrote = true;
        undo.mirrored = true;
        if let Err(e) = self.write(&id, &built.record).await {
            undo.mirrored = false;
            undo.run().await;
            return Err(e);
        }
        if let Some(mid) = &built.machine_id {
            let p = crate::naming::guest_machine_id_path(&self.deps.project_root, &id);
            if let Err(e) = factory.write_machine_id(&p, mid) {
                undo.run().await;
                return Err(StepError::new(
                    500,
                    "machine_id_write_failed",
                    &e.to_string(),
                ));
            }
        }
        undo.disarm();
        let _ = go_tx.send(merge_spec(&spec, &built));
        match job.await {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => Err(slot_job_failed(&"slot job ended before the create")),
            Ok(Err(e)) => Err(slot_job_failed(&e)),
            Err(e) => Err(slot_job_failed(&e)),
        }
    }

    async fn rollback_bound_create(&self, id: &str, vm: &JsObject) {
        self.deps.exit.release_create(id);
        let _ = std::fs::remove_file(self.deps.store.record_path(id));
        if self.deps.mirror.delete(id).await.is_err() {
            self.mirror_failures
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        self.deps
            .scheduler
            .mark_slot_inactive(id, Self::provider_of(vm));
    }

    async fn create_after_write(&self, id: &str, spec: &AfterWrite) -> Result<Done, StepError> {
        let mut extra = JsObject::new();
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
        let mut proxy_fail_code: Option<String> = None;
        if spec.want_proxy && !has_exit(&vm) {
            let r = match &spec.picked_proxy {
                Some(p) => self.deps.exit.create_bind(id, p),
                None => self
                    .deps
                    .exit
                    .create_exit(id, spec.owner_user_id.as_deref()),
            };
            match r {
                Ok(Some(_)) => {
                    self.patch(id, |_| Patch::Mutated).await;
                }
                Ok(None) => {}
                Err(crate::exit_control::ControlError::Pool(code)) => {
                    if spec.picked_proxy.is_some() {
                        extra.set("proxy_error", code.as_str());
                    }
                    proxy_fail_code = Some(code);
                }
                Err(_) => {
                    if spec.picked_proxy.is_some() {
                        extra.set("proxy_error", "proxy_bind_failed");
                    }
                    proxy_fail_code = Some("proxy_bind_failed".to_owned());
                }
            }
        }
        if spec.require_proxy {
            let cur_vm = self.read(id).unwrap_or_else(|| vm.clone());
            let mut reject: Option<StepError> = None;
            if !has_exit(&cur_vm) {
                reject = Some(match proxy_fail_code.as_deref() {
                    Some("proxy_bind_limit") => {
                        StepError::new(409, "proxy_bind_limit", "所选代理已达绑定上限，请更换代理")
                    }
                    Some("proxy_disabled") => {
                        StepError::new(409, "proxy_unavailable", "所选代理已禁用或失效，请更换代理")
                    }
                    Some("proxy_not_found") => {
                        StepError::new(404, "proxy_not_found", "所选出口不存在或不能绑到此槽位")
                    }
                    Some(_) => {
                        StepError::new(409, "proxy_unavailable", "所选出口不可用，请更换代理")
                    }
                    None => StepError::new(409, "proxy_required", "没有可用代理，未创建槽位"),
                });
            } else if !is_local_egress_proxy(cur_vm.get("proxy")) {
                let row = crate::exit::bound_proxy_id(&JsValue::Object(cur_vm.clone()))
                    .and_then(|pid| self.deps.exit.proxy_row(&pid));
                reject = match row {
                    None => Some(StepError::new(
                        404,
                        "proxy_not_found",
                        "所选出口不存在或不能绑到此槽位",
                    )),
                    Some(row) => {
                        let status = row
                            .get("status")
                            .or_else(|| cur_vm.get("proxy").and_then(|p| p.get("status")))
                            .and_then(JsValue::as_str);
                        let codex = crate::kind::is_codex_vm(&JsValue::Object(cur_vm.clone()));
                        if row.get("enabled") == Some(&JsValue::Bool(false))
                            || status == Some("dead")
                        {
                            Some(StepError::new(
                                409,
                                "proxy_unavailable",
                                "所选代理已禁用或失效，请更换代理",
                            ))
                        } else if codex && status == Some("fail") {
                            Some(StepError::new(
                                409,
                                "proxy_unavailable",
                                "所选代理探测失败，暂不可用于导入凭证，请更换代理或重新探测",
                            ))
                        } else {
                            None
                        }
                    }
                };
            }
            if let Some(err) = reject {
                self.rollback_bound_create(id, &cur_vm).await;
                return Err(err);
            }
        }
        self.deps.runtime.fill_timezone(id).await;
        let mut vm = self.read(id).unwrap_or(vm);
        let mut start_error: Option<String> = None;
        if spec.host_codex {
            let run_dir =
                crate::jscompat_local::path::join(&[&self.deps.project_root, "vms", id, "run"]);
            if let Err(e) = std::fs::create_dir_all(&run_dir) {
                self.rollback_bound_create(id, &vm).await;
                return Err(StepError::new(
                    500,
                    "codex_dir_init_failed",
                    &format!("初始化 Codex 槽位运行目录失败: {e}"),
                ));
            }
            // Draw network geo/IP from the exit's pool row; `vm.proxy` carries neither.
            let row = crate::exit::bound_proxy_id(&JsValue::Object(vm.clone()))
                .and_then(|pid| self.deps.exit.proxy_row(&pid));
            let (proxy_geo, proxy_ip) =
                crate::exit::resolve_proxy_geo_and_ip(row.as_ref(), vm.get("proxy"));
            let identity_profile = match self.deps.identity.ensure_codex_identity(
                id,
                &vm,
                spec.explicit_geo.as_ref(),
                proxy_geo.as_ref(),
                proxy_ip.as_deref(),
            ) {
                Ok(Some(profile)) => Some(profile),
                Ok(None) => {
                    let bound_ip = proxy_ip
                        .as_deref()
                        .map(|s| js_trim(s).to_string())
                        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("local"));
                    let explicit_geo = spec.explicit_geo.clone().or_else(|| {
                        vm.get("timezone")
                            .and_then(JsValue::as_str)
                            .filter(|s| !s.is_empty())
                            .map(|z| {
                                let mut g = JsObject::new();
                                g.set("timezone", z);
                                if let Some(loc) = vm.get("locale").filter(|v| v.truthy()) {
                                    g.set("locale", loc.clone());
                                }
                                JsValue::Object(g)
                            })
                    });
                    match crate::identity::native::init_host_codex_computer_identity(
                        &self.deps.project_root,
                        id,
                        bound_ip.as_deref(),
                        proxy_geo.as_ref(),
                        explicit_geo.as_ref(),
                        1.0,
                        &self.iso_now(),
                    ) {
                        Ok(ident) => ident.get("profile").and_then(JsValue::as_object).cloned(),
                        Err(e) => {
                            let comp_dir = crate::jscompat_local::path::join(&[
                                &self.deps.project_root,
                                "data",
                                "computers",
                                id,
                            ]);
                            let _ = std::fs::remove_dir_all(&comp_dir);
                            self.rollback_bound_create(id, &vm).await;
                            return Err(StepError::new(
                                400,
                                e.code.as_deref().unwrap_or("computer_create_failed"),
                                &e.message,
                            ));
                        }
                    }
                }
                Err(e) => {
                    let comp_dir = crate::jscompat_local::path::join(&[
                        &self.deps.project_root,
                        "data",
                        "computers",
                        id,
                    ]);
                    let _ = std::fs::remove_dir_all(&comp_dir);
                    self.rollback_bound_create(id, &vm).await;
                    return Err(e);
                }
            };
            let profile_inst = identity_profile
                .as_ref()
                .and_then(|p| p.get("device"))
                .and_then(|d| d.get("installation_id"))
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string);
            let existing_inst = vm
                .get("codex")
                .and_then(|c| c.get("installation_id"))
                .or_else(|| vm.get("device_id"))
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string);
            let installation_id = profile_inst
                .or(existing_inst)
                .unwrap_or_else(super::power::uuid_v4);
            let profile_tz = identity_profile
                .as_ref()
                .and_then(|p| p.get("device"))
                .and_then(|d| d.get("timezone"))
                .filter(|v| v.truthy())
                .cloned();
            let profile_locale = identity_profile
                .as_ref()
                .and_then(|p| p.get("device"))
                .and_then(|d| d.get("locale"))
                .filter(|v| v.truthy())
                .cloned();
            let inst_path = crate::jscompat_local::path::join(&[&run_dir, "codex-installation-id"]);
            let _ = crate::vm_file::write_atomic_text(
                &inst_path,
                &format!("{installation_id}\n"),
                Some(0o600),
            );
            vm = self
                .patch(id, |r| {
                    r.set("device_id", installation_id.as_str());
                    let mut codex = match r.get("codex") {
                        Some(JsValue::Object(o)) => o.clone(),
                        _ => JsObject::new(),
                    };
                    codex.set("installation_id", installation_id.as_str());
                    r.set("codex", codex);
                    if !r.get("timezone").is_some_and(JsValue::truthy) {
                        if let Some(ref tz) = profile_tz {
                            r.set("timezone", tz.clone());
                        }
                    }
                    if let Some(ref loc) = profile_locale {
                        r.set("locale", loc.clone());
                    }
                    Patch::Mutated
                })
                .await
                .unwrap_or(vm);
            if let Some(ref profile) = identity_profile {
                if let Some(sanitized) = crate::identity::unified::sanitize_computer_profile_for_api(
                    &JsValue::Object(profile.clone()),
                ) {
                    extra.set("computer_profile", sanitized);
                }
            }
        } else if let Err(e) = self
            .deps
            .runtime
            .seed_fresh_home_with(&vm, spec.preinstall_both)
            .await
        {
            let code = if !e.code.is_empty()
                && e.code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                e.code.clone()
            } else {
                "vm_init_failed".into()
            };
            let msg = format!("虚拟机初始化失败（{code}）");
            self.patch(id, |r| {
                r.set("status", "error");
                Patch::Mutated
            })
            .await;
            let mut d = JsObject::new();
            d.set("message", msg.as_str());
            self.mark_unschedulable(id, "runtime_start_failed", Some(JsValue::Object(d)))
                .await;
            start_error = Some(msg);
        }
        let mut active_pointer_error: Option<String> = None;
        if start_error.is_none() && spec.activate {
            // Serialize active.json under pointer lock and report failures separately from `start_error` so boot status stays accurate.
            let mut a = JsObject::new();
            a.set("active_vm", id);
            a.set("updated_at", self.iso_now());
            let file =
                crate::jscompat_local::path::join(&[&self.deps.store.vms_dir(), "active.json"]);
            if let Err(err) = crate::vm_file::write_active_pointer_locked(
                &file,
                &self.deps.store,
                &JsValue::Object(a),
                || self.deps.panel.activate(id),
            ) {
                active_pointer_error = Some(err);
            }
        }
        let vm = self.read(id).unwrap_or(vm);
        if start_error.is_none() && spec.start_now && has_exit(&vm) {
            let boot = self
                .deps
                .runtime
                .start_ready(
                    &vm,
                    StartOpts {
                        recreate: false,
                        bind_subscription: spec.bind_subscription,
                        by: "create",
                        pinned_image_id: None,
                        allow_missing_credential: false,
                        use_installed_crag: false,
                    },
                )
                .await;
            if !boot.ok {
                let code = boot.code.clone().unwrap_or_default();
                if spec.crag_selected && deferred_crag(&code) {
                    self.patch(id, |r| {
                        r.set("status", "stopped");
                        Patch::Mutated
                    })
                    .await;
                    start_error = Some(
                        boot.error
                            .clone()
                            .unwrap_or_else(|| "已创建 CRAG 槽位，当前暂未启动".into()),
                    );
                } else {
                    self.patch(id, |r| {
                        r.set("status", "error");
                        Patch::Mutated
                    })
                    .await;
                    let msg: String = boot
                        .error
                        .clone()
                        .unwrap_or_else(|| "runtime start failed".into())
                        .chars()
                        .take(240)
                        .collect();
                    let mut d = JsObject::new();
                    d.set("message", msg);
                    self.mark_unschedulable(id, "runtime_start_failed", Some(JsValue::Object(d)))
                        .await;
                    start_error = Some(
                        boot.error
                            .clone()
                            .unwrap_or_else(|| "runtime start failed".into()),
                    );
                }
            } else {
                let rt = if spec.host_codex {
                    boot.runtime.clone()
                } else {
                    None
                };
                self.patch(id, |r| {
                    r.set("status", "running");
                    if let Some(ref rt) = rt {
                        r.set("runtime", rt.clone());
                    }
                    Patch::Mutated
                })
                .await;
            }
        } else if start_error.is_none() && spec.start_now {
            self.patch(id, |r| {
                r.set("status", "stopped");
                Patch::Mutated
            })
            .await;
        }
        if let Some(e) = start_error {
            extra.set("start_error", e);
        }
        if let Some(e) = active_pointer_error {
            extra.set("active_pointer_error", e);
        }
        extra.set("id", id);
        Ok(Done {
            vm: self.read(id),
            extra,
            status: 200,
        })
    }
}

#[derive(Clone, Debug, Default)]
struct AfterWrite {
    start_now: bool,
    want_proxy: bool,
    require_proxy: bool,
    picked_proxy: Option<String>,
    owner_user_id: Option<String>,
    crag_selected: bool,
    preinstall_both: bool,
    bind_subscription: bool,
    activate: bool,
    host_codex: bool,
    explicit_geo: Option<JsValue>,
}

fn merge_spec(spec: &CreateSpec, built: &BuiltRecord) -> AfterWrite {
    let owner = built
        .record
        .get("owner_user_id")
        .filter(|v| v.truthy())
        .map(JsValue::to_js_string)
        .or_else(|| spec.owner_user_id.clone());
    AfterWrite {
        start_now: built.start_now || spec.start_now,
        want_proxy: built.want_proxy || spec.want_proxy,
        require_proxy: built.require_proxy,
        picked_proxy: built.picked_proxy.clone(),
        owner_user_id: owner,
        crag_selected: built.crag_selected || spec.crag_selected,
        preinstall_both: built.preinstall_both,
        bind_subscription: built.bind_subscription || spec.bind_subscription,
        activate: built.activate,
        host_codex: built.host_codex,
        explicit_geo: built.explicit_geo.clone(),
    }
}
