//! Slot packages, fleet and engine-policy batch routes over the vm2-slot S6b services:
//!
//! * `GET /vms/:id/package` (panel-routes.mjs:8647) — `package::export_vm_package`
//! * `PUT /vms/:id/package` (:8656) — `parse_vm_package` + `PackageCommit::commit` (write-back),
//!   then the route-layer steps S6b leaves to the panel: timezone from the exit, worker reload
//!   under a maintenance hold, schedule restore
//! * `POST /vms/package` (:8716) — create from a package: tenant quota (`vm_create_quota`),
//!   admin owner override, supplier tag, commit, timezone from the exit, start (`bringUpImportedVm`)
//! * `POST /vms/fleet-update` (:5500) — `fleet::run_fleet_update`
//! * `POST /fleet/reconcile` (:5511) — `fleet::parse_reconcile` + `reconcile_fleet`
//! * `POST /vms/slot-policy` (:6057) — `apply_slot_policy` per slot
//! * `POST /vms/reconcile-fingerprints` (:5497) — per-slot official fingerprint reconcile
//!
//! The execution-layer seams (installer, reload, identity, exits, users) are the [`SlotFleetRuntime`]
//! port (vm2d implements it over vm2-slot's execution layer / exit controller / vm2-store).

use super::js::{or, string_or_empty, trim, truthy};
use super::lifecycle::no_lifecycle;
use super::list::{query_param, service, unavailable};
use super::summary::{normalize_owner, summarize_vm, vm_origin_of};
use crate::acl::PanelRole;
use crate::auth::AuthContext;
use crate::body::read_raw_body;
use crate::handlers::RequestMeta;
use crate::response::json;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use http::{HeaderValue, StatusCode, header};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::lifecycle::SlotLifecycle;
use vm2_slot::package::PackageProxies;
use vm2_slot::package_import::{
    CommitOpts, PackageCommit, PackageCredentials, PackageExit, PackageIdentity, parse_vm_package,
};

/// SAFEFIX M3: package commits write `credentials.json` through vm2-oauth's single writer
/// (`RefreshCoordinator::import_credential_guarded`: same-slot turn, host lock, Go's
/// `credentials.json.lock`), the entry the panel's credential import uses — never directly.
pub struct CoordinatorPackageCredentials(pub Arc<vm2_oauth::refresh::RefreshCoordinator>);

impl PackageCredentials for CoordinatorPackageCredentials {
    fn write(
        &self,
        vm_id: &str,
        home: &std::path::Path,
        credential: &Value,
        opts: &vm2_oauth::credfile::WriteOptions,
        refuse_if_newer: bool,
    ) -> Result<Option<std::path::PathBuf>, vm2_oauth::mode::CodedError> {
        let slot = vm2_oauth::refresh::SlotRef {
            vm_id: vm_id.to_owned(),
            home_dir: home.to_path_buf(),
            egress: vm2_oauth::worker::EgressView::Unbound,
        };
        let fut = self
            .0
            .import_credential_guarded(&slot, credential, opts, refuse_if_newer);
        // The commit is synchronous (it runs on the slot queue inside the route's task). On the
        // multi-thread runtime block in place (as the package exit door does); elsewhere (tests on
        // a current-thread runtime) drive the import on a helper thread.
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::block_in_place(|| h.block_on(fut))
            }
            _ => std::thread::scope(|sc| {
                sc.spawn(|| {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| {
                            vm2_oauth::mode::CodedError::new(
                                "credential_write_failed",
                                &e.to_string(),
                            )
                        })?
                        .block_on(fut)
                })
                .join()
                .unwrap_or_else(|_| {
                    Err(vm2_oauth::mode::CodedError::new(
                        "credential_write_failed",
                        "credential writer thread panicked",
                    ))
                })
            }),
        }
    }
}

/// Execution / store seams of the package and fleet routes.
#[async_trait]
pub trait SlotFleetRuntime: Send + Sync {
    /// Exit rows for package export (`proxyPool.getProxyByIdWithAuth` / label).
    fn proxies(&self) -> &dyn PackageProxies;
    /// Exit door for package commits (explicit, audited).
    fn package_exit(&self) -> &dyn PackageExit;
    /// Identity sources for package commits.
    fn package_identity(&self) -> &dyn PackageIdentity;
    /// The credential writer of package commits (SAFEFIX M3: vm2d passes
    /// [`CoordinatorPackageCredentials`] over its refresh coordinator).
    fn package_credentials(&self) -> &dyn PackageCredentials;
    /// Fleet execution ops (reload, health, collect, telemetry, installer, catalogue).
    fn fleet_ops(&self) -> &dyn vm2_slot::fleet::FleetOps;
    /// Routing config.
    fn routing(&self) -> Value;
    /// `panelUsers.getById(id)` → its `vm_create_quota` (`None` = no such user).
    fn user_vm_create_quota(&self, id: &str) -> Option<f64>;
    /// `afoBackendModeStore.getConfig()`.
    fn afo_config(&self) -> Value;
    /// Ids still referenced elsewhere (account rows, pending deletes) that a new slot must not take.
    fn occupied_ids(&self) -> Vec<String>;
    /// `telemetryDefaultEnabled(routing)`.
    fn telemetry_default_enabled(&self) -> bool;
    /// `supplierTagStore.applyFromBody('vm', id, options, ...)`; `Err((status, code, msg))` on bad input.
    fn check_supplier(
        &self,
        options: &Value,
        owner: Option<&str>,
    ) -> Result<bool, (u16, String, String)>;
    fn apply_supplier(&self, vm_id: &str, options: &Value, owner: Option<&str>);
    /// `fillTimezoneFromExit(id)` (reads the bound exit's saved geo).
    async fn fill_timezone(&self, vm_id: &str);
    /// `reloadSlotReady(vm)` → `(ok, error)`.
    async fn reload(&self, vm: &Value) -> (bool, Option<String>);
    /// `bringUpImportedVm(id, { bindSubscription })` → `{ start_error, official_cc_bootstrap, probe }`.
    async fn bring_up(&self, vm_id: &str, bind_subscription: bool) -> Value;
    /// `applyOfficialFingerprintToVm(vmPath, homeDir)` → `{ wrote, replaced_device, leftover }`.
    async fn reconcile_fingerprint(&self, vm_id: &str) -> Value;
    /// Delegate a Gemini package posted to `POST /api/panel/vms/package` to the Gemini panel
    /// (`POST /api/panel/gemini/package`, matching Node `panel-routes.mjs:8856-8875`). Returning
    /// `None` keeps the fallback 409 when no Gemini panel is wired.
    async fn import_gemini_package(
        &self,
        _meta: &RequestMeta,
        _auth: &AuthContext,
        _raw_body: Vec<u8>,
    ) -> Option<Response> {
        None
    }
}

type FleetCtx = (
    Arc<super::list::SlotsService>,
    Arc<SlotLifecycle>,
    Arc<dyn SlotFleetRuntime>,
);

fn ctx(state: &PanelState) -> Result<FleetCtx, Response> {
    let svc = service(state).ok_or_else(unavailable)?;
    let lc = svc.lifecycle.clone().ok_or_else(no_lifecycle)?;
    let rt = svc.fleet_runtime.clone().ok_or_else(no_lifecycle)?;
    Ok((svc, lc, rt))
}

fn seg4(p: &str) -> String {
    p.split('/').nth(4).unwrap_or("").to_owned()
}

fn obj_value(o: &JsObject) -> Value {
    to_serde(&JsValue::Object(o.clone()))
}

fn fail(status: u16, code: &str, message: &str) -> Response {
    json(
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        &json!({ "ok": false, "error": { "code": code, "message": message } }),
    )
}

fn ok(data: Value) -> Response {
    json(StatusCode::OK, &json!({ "ok": true, "data": data }))
}

/// `unwrapPackageEnvelope(raw)` (vm-package.mjs:915).
fn unwrap_envelope(raw: &Value) -> (Value, Map<String, Value>) {
    match raw {
        Value::Object(m) => match m.get("package") {
            Some(pkg @ Value::Object(_)) => {
                let mut rest = m.clone();
                rest.remove("package");
                (pkg.clone(), rest)
            }
            _ => (raw.clone(), Map::new()),
        },
        other => (other.clone(), Map::new()),
    }
}

/// `readBody(req, 2 MiB)`: 413 → the route's own body; parse failure → `null`.
async fn read_package_raw(body: Body) -> Result<(Vec<u8>, Value), Response> {
    match read_raw_body(body, 2 * 1024 * 1024).await {
        Ok(raw) if raw.is_empty() => Ok((Vec::new(), json!({}))),
        Ok(raw) => {
            let parsed = serde_json::from_slice(&raw).unwrap_or(Value::Null);
            Ok((raw.to_vec(), parsed))
        }
        Err(e) if e.status == StatusCode::PAYLOAD_TOO_LARGE => {
            Err(fail(413, "payload_too_large", "JSON 包超过 2 MiB 上限"))
        }
        Err(_) => Ok((Vec::new(), Value::Null)),
    }
}

async fn read_package_body(body: Body) -> Result<Value, Response> {
    read_package_raw(body).await.map(|(_, parsed)| parsed)
}

/// `GET /api/panel/vms/:id/package`.
pub async fn export_package(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let mut res = match lc.deps.store.read(&id).ok().flatten() {
        None => json(
            StatusCode::NOT_FOUND,
            &json!({ "ok": false, "error": { "code": "vm_not_found", "message": "vm not found" } }),
        ),
        Some(vm) => match vm2_slot::package::export_vm_package(
            &lc.deps.project_root,
            &lc.deps.env,
            &vm,
            rt.proxies(),
            lc.deps.clock.now_ms(),
        ) {
            Ok(pkg) => ok(obj_value(&pkg)),
            Err((status, code, message)) => fail(status, code, message),
        },
    };
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    res
}

fn pkg_fail(e: &vm2_slot::package_import::PkgError) -> Response {
    // A 5xx refusal is a thrown error in Node (the computer identity of a package import:
    // `assignComputerFingerprint` throws out of commitVmPackage): server.mjs:3205-3217 answers it
    // with the bare `internal error` body, the code / message only reach the log (G6,
    // vm2-slot tests/golden/g6_pkgfail.json).
    if e.status >= 500 {
        tracing::warn!(code = %e.code, message = %e.message, "vm package commit failed");
        return crate::response::internal_error();
    }
    fail(e.status, &e.code, &e.message)
}

/// `PUT /api/panel/vms/:id/package` (write-back).
pub async fn put_package(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let id = seg4(&meta.path);
    let raw = match read_package_body(body).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (doc, options) = unwrap_envelope(&raw);
    let proxy_override = options
        .get("proxy_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auto_allocate =
        proxy_override.is_none() && options.get("auto_allocate_proxy") == Some(&Value::Bool(true));
    let allow_duplicate_refresh =
        options.get("allow_duplicate_refresh") == Some(&Value::Bool(true));
    let ident = auth.identity();
    let now = lc.deps.clock.now_ms();
    let actor = ident
        .user
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| ident.role.as_str().to_owned());
    let tenant = (ident.role == PanelRole::User)
        .then(|| normalize_owner(auth.user_id.clone().map(Value::String).as_ref()))
        .flatten();
    let (lc2, rt2, id2) = (lc.clone(), rt.clone(), id.clone());
    let out = lc
        .exec
        .run(&id, move || async move {
            let spec = match parse_vm_package(
                &from_serde(&doc),
                false,
                proxy_override.is_some() || auto_allocate,
                now,
            ) {
                Ok(s) => s,
                Err(e) => return Err(pkg_fail(&e)),
            };
            let commit = PackageCommit {
                project_root: &lc2.deps.project_root,
                store: &lc2.deps.store,
                exit: rt2.package_exit(),
                identity: rt2.package_identity(),
                credentials: rt2.package_credentials(),
                now_ms: now,
            };
            let opts = CommitOpts {
                tenant_owner: tenant,
                proxy_id_override: proxy_override,
                auto_allocate_proxy: auto_allocate,
                actor,
                load_source: "vm_package_update".into(),
                allow_duplicate_refresh,
                ..CommitOpts::default()
            };
            commit
                .commit(&spec, Some(&id2), &opts, &|_| true)
                .map_err(|e| pkg_fail(&e))
        })
        .await;
    let committed = match out {
        Ok(Ok(c)) => c,
        Ok(Err(r)) => return r,
        Err(e) => return fail(409, "migration_busy", &e.to_string()),
    };
    rt.fill_timezone(&id).await;
    let mut worker = Value::Null;
    if committed.vm.get("status").and_then(JsValue::as_str) == Some("running") {
        // setScheduleHold(maintenance, package_update_worker_reload) → reload → restore when ready.
        let now = lc.deps.clock.now_ms();
        let _ = lc.deps.store.patch(&id, |vm| {
            vm2_slot::schedule_state::migrate_schedule_record(vm);
            let mut d = JsObject::new();
            d.set("tag", "package_update_worker_reload");
            let _ = vm2_slot::schedule_state::apply_hold(
                vm,
                "maintenance",
                Some(JsValue::Object(d)),
                now,
            );
            vm2_slot::vm_file::Patch::Mutated
        });
        let vm = lc
            .deps
            .store
            .read(&id)
            .ok()
            .flatten()
            .map(|v| obj_value(&v))
            .unwrap_or(Value::Null);
        let (okk, err) = rt.reload(&vm).await;
        if okk {
            let _ = lc.deps.store.patch(&id, |vm| {
                vm2_slot::schedule_state::apply_clear_hold(
                    vm,
                    "maintenance",
                    Some(&JsValue::from("package_update_worker_reload")),
                    now,
                );
                vm2_slot::vm_file::Patch::Mutated
            });
        }
        worker = json!({ "ok": okk, "error": if okk { Value::Null } else { err.map(Value::String).unwrap_or(Value::Null) } });
    }
    let saved = lc
        .deps
        .store
        .read(&id)
        .ok()
        .flatten()
        .unwrap_or(committed.vm);
    ok(json!({
        "vm": summarize_vm(&obj_value(&saved), lc.deps.clock.now_ms() as f64),
        "fingerprint_preserved": committed.fingerprint_preserved,
        "worker_reload": worker,
    }))
}

fn classify_package_platform(raw: Option<&Value>) -> Option<String> {
    let s = trim(&string_or_empty(raw)).to_lowercase();
    match s.as_str() {
        "" => None,
        "gemini" => Some("gemini".into()),
        "openai" | "codex" | "gpt" | "chatgpt" => Some("openai".into()),
        "anthropic" | "claude" => Some("anthropic".into()),
        other => Some(format!("unknown:{other}")),
    }
}

/// `isGeminiPackageDoc(raw)` (`vm-package.mjs:953-958`): true when `raw` (bare package or
/// `{ package }` envelope) is a `vm2api-vm-package` targeting Gemini.
fn is_gemini_package(raw: &Value) -> bool {
    let (doc, _) = unwrap_envelope(raw);
    let Some(obj) = doc.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("vm2api-vm-package") {
        return false;
    }
    let Some(vm) = obj.get("vm").and_then(Value::as_object) else {
        return false;
    };
    let vp = classify_package_platform(vm.get("platform"));
    let vf = classify_package_platform(vm.get("family"));
    if let (Some(a), Some(b)) = (&vp, &vf)
        && a != b
    {
        return false;
    }
    if let Some(explicit) = vp.or(vf) {
        return explicit == "gemini";
    }
    classify_package_platform(
        obj.get("credential")
            .and_then(Value::as_object)
            .and_then(|c| c.get("platform")),
    )
    .as_deref()
        == Some("gemini")
}

async fn maybe_delegate_gemini_package(
    rt: &dyn SlotFleetRuntime,
    meta: &RequestMeta,
    auth: &AuthContext,
    raw: &Value,
    raw_bytes: Vec<u8>,
) -> Option<Response> {
    if !is_gemini_package(raw) {
        return None;
    }
    if auth.identity().role != PanelRole::Admin {
        return Some(fail(
            403,
            "forbidden",
            "只有管理员可以导入 Gemini 完整环境包",
        ));
    }
    if let Some(resp) = rt.import_gemini_package(meta, auth, raw_bytes).await {
        return Some(resp);
    }
    Some(fail(
        409,
        "credential_kind_mismatch",
        "Gemini 环境包请从 Gemini 面板导入",
    ))
}

/// `POST /api/panel/vms/package` (create from a package).
pub async fn post_package(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let (raw_bytes, raw) = match read_package_raw(body).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Some(resp) =
        maybe_delegate_gemini_package(rt.as_ref(), &meta, &auth, &raw, raw_bytes).await
    {
        return resp;
    }
    let ident = auth.identity();
    let (doc, options) = unwrap_envelope(&raw);
    let delegated = auth.kind == crate::auth::AuthKind::Integration;
    let force_stateless = delegated || options.get("stateless") == Some(&Value::Bool(true));
    let proxy_override = options
        .get("proxy_id")
        .and_then(Value::as_str)
        .map(trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let auto_allocate =
        proxy_override.is_none() && options.get("auto_allocate_proxy") == Some(&Value::Bool(true));
    let allow_duplicate_refresh =
        options.get("allow_duplicate_refresh") == Some(&Value::Bool(true));
    let now = lc.deps.clock.now_ms();
    let spec = parse_vm_package(
        &from_serde(&doc),
        force_stateless,
        proxy_override.is_some() || auto_allocate,
        now,
    );
    let opts_v = Value::Object(options.clone());
    let mut owner_override: Option<String> = None;
    let mut supplier = false;
    if spec.is_ok() && ident.role == PanelRole::Admin {
        if options.contains_key("user_id") || options.contains_key("owner_user_id") {
            let raw_owner = if options.contains_key("user_id") {
                options.get("user_id")
            } else {
                options.get("owner_user_id")
            };
            owner_override = match raw_owner {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) if s.is_empty() => None,
                other => normalize_owner(other),
            };
            let given = !matches!(raw_owner, None | Some(Value::Null))
                && raw_owner.and_then(Value::as_str) != Some("");
            if given && owner_override.is_none() {
                return fail(400, "invalid_request", "无效的租户用户 ID");
            }
            let external =
                rt.afo_config().get("allow_external_owner_ids") == Some(&Value::Bool(true));
            if let Some(o) = &owner_override {
                if !external && rt.user_vm_create_quota(o).is_none() {
                    return fail(404, "user_not_found", "user not found");
                }
            }
        }
        match rt.check_supplier(&opts_v, owner_override.as_deref()) {
            Ok(p) => supplier = p,
            Err((s, c, m)) => return fail(s, &c, &m),
        }
    }
    if spec.is_ok() && ident.role == PanelRole::User {
        let owner = normalize_owner(auth.user_id.clone().map(Value::String).as_ref());
        let quota = owner
            .as_deref()
            .and_then(|o| rt.user_vm_create_quota(o))
            .map(|q| q.round().clamp(0.0, 100.0))
            .unwrap_or(0.0);
        let used = vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
            .0
            .iter()
            .filter(|(_, v)| {
                let v = obj_value(v);
                normalize_owner(v.get("owner_user_id")) == owner
                    && vm_origin_of(&v) == "user_created"
            })
            .count() as f64;
        if owner.is_none() || quota <= 0.0 || used >= quota {
            return fail(403, "vm_create_quota_exceeded", "自建虚拟机数量已达上限");
        }
    }
    let spec = match spec {
        Ok(s) => s,
        Err(e) => return pkg_fail(&e),
    };
    let actor = ident
        .user
        .clone()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| ident.role.as_str().to_owned());
    let tenant = (ident.role == PanelRole::User)
        .then(|| normalize_owner(auth.user_id.clone().map(Value::String).as_ref()))
        .flatten();
    let commit = PackageCommit {
        project_root: &lc.deps.project_root,
        store: &lc.deps.store,
        exit: rt.package_exit(),
        identity: rt.package_identity(),
        credentials: rt.package_credentials(),
        now_ms: now,
    };
    let opts = CommitOpts {
        tenant_owner: tenant,
        owner_override: owner_override.clone(),
        proxy_id_override: proxy_override,
        auto_allocate_proxy: auto_allocate,
        telemetry_default_enabled: rt.telemetry_default_enabled(),
        occupied: rt.occupied_ids(),
        actor,
        load_source: "vm_package_create".into(),
        allow_duplicate_refresh,
        ..CommitOpts::default()
    };
    let committed = match commit.commit(&spec, None, &opts, &|_| true) {
        Ok(c) => c,
        Err(e) => return pkg_fail(&e),
    };
    let id = committed
        .vm
        .get("id")
        .map(JsValue::to_js_string)
        .unwrap_or_default();
    if supplier {
        rt.apply_supplier(&id, &opts_v, owner_override.as_deref());
    }
    rt.fill_timezone(&id).await;
    let bind = !auth.has_api_key_kind()
        && ident.role == PanelRole::Admin
        && ident.user.as_deref().is_some_and(|u| !u.is_empty())
        && meta.same_origin_post(state.config.base_url.as_deref());
    let skip_start = options.get("start") == Some(&Value::Bool(false));
    let brought = if skip_start {
        json!({ "start_error": null, "official_cc_bootstrap": null, "probe": null })
    } else {
        rt.bring_up(&id, bind).await
    };
    let saved = lc
        .deps
        .store
        .read(&id)
        .ok()
        .flatten()
        .unwrap_or(committed.vm);
    json(
        StatusCode::from_u16(committed.status).unwrap_or(StatusCode::OK),
        &json!({ "ok": true, "data": {
            "vm": summarize_vm(&obj_value(&saved), lc.deps.clock.now_ms() as f64),
            "renamed_from": committed.renamed_from,
            "fingerprint_preserved": committed.fingerprint_preserved,
            "proxy_created": committed.proxy_created,
            "start_error": brought.get("start_error").cloned().unwrap_or(Value::Null),
            "official_cc_bootstrap": brought.get("official_cc_bootstrap").cloned().unwrap_or(Value::Null),
            "probe": brought.get("probe").cloned().unwrap_or(Value::Null),
        }}),
    )
}

async fn read_json(body: Body, max: usize) -> Value {
    crate::body::read_json_body_or_empty(body, max).await
}

/// `POST /api/panel/vms/fleet-update`.
pub async fn fleet_update(State(state): State<PanelState>, body: Body) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json(body, 32 * 1024).await;
    let action = or(&[body.get("action")])
        .filter(|v| truthy(Some(v)))
        .map(|v| string_or_empty(Some(v)));
    let ids: Option<Vec<String>> = body
        .get("ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| super::js::string(Some(v))).collect());
    let report = vm2_slot::fleet::run_fleet_update(
        rt.fleet_ops(),
        &lc,
        Some(action.as_deref().unwrap_or("roll")),
        ids.as_deref(),
        body.get("concurrency").map(from_serde).as_ref(),
    )
    .await;
    ok(obj_value(&report))
}

/// `POST /api/panel/fleet/reconcile`.
pub async fn fleet_reconcile(State(state): State<PanelState>, body: Body) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json(body, 32 * 1024).await;
    let req = match vm2_slot::fleet::parse_reconcile(&from_serde(&body)) {
        Ok(r) => r,
        Err((s, c, m)) => return fail(s, c, m),
    };
    let report = vm2_slot::fleet::reconcile_fleet(
        rt.fleet_ops(),
        &lc,
        &req,
        &from_serde(&rt.routing()),
        false,
    )
    .await;
    if report.get("ok") == Some(&JsValue::Bool(false)) {
        if let (Some(s), Some(c)) = (
            report.get("status").and_then(JsValue::as_f64),
            report.get("code").and_then(JsValue::as_str),
        ) {
            let msg = report
                .get("error")
                .and_then(JsValue::as_str)
                .unwrap_or("调和执行失败");
            return fail(s as u16, c, msg);
        }
    }
    ok(obj_value(&report))
}

/// `parseSlotPolicyTargets(body)` (vm/slot-engine.mjs:861) → `Ok(Some(ids) | None = all)`.
pub fn slot_policy_targets(body: &Value) -> Result<Option<Vec<String>>, &'static str> {
    if body.get("all") == Some(&Value::Bool(true)) {
        return Ok(None);
    }
    let Some(Value::Array(a)) = body.get("ids") else {
        return Err("ids or all required");
    };
    let mut ids: Vec<String> = Vec::new();
    for v in a {
        let s = trim(&string_or_empty(Some(v))).to_owned();
        if !s.is_empty() && !ids.contains(&s) {
            ids.push(s);
        }
    }
    if ids.is_empty() {
        return Err("ids required");
    }
    Ok(Some(ids))
}

/// `POST /api/panel/vms/slot-policy`.
pub async fn slot_policy(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (svc, lc, _rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = read_json(body, 32 * 1024).await;
    let patch = match vm2_slot::lifecycle::kernel_switch::parse_slot_engine_policy_patch(
        &super::lifecycle::js_body(&body),
    ) {
        Ok(p) => p,
        Err(m) => {
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": m } }),
            );
        }
    };
    let targets = match slot_policy_targets(&body) {
        Ok(t) => t,
        Err(m) => {
            return json(
                StatusCode::BAD_REQUEST,
                &json!({ "ok": false, "error": { "message": m } }),
            );
        }
    };
    let ids = targets.unwrap_or_else(|| {
        vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir())
            .0
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    });
    let Some(sctx) = svc.switch_ctx(&meta, &auth, &state) else {
        return no_lifecycle();
    };
    let results = lc.apply_slot_policy_many(&ids, &patch, &sctx).await;
    if results.iter().any(|r| r.ok) {
        if let Some(pr) = svc.patch_runtime.as_deref() {
            pr.scheduler_changed();
        }
    }
    let now = lc.deps.clock.now_ms() as f64;
    let failed: Vec<&vm2_slot::lifecycle::kernel_switch::PolicyResult> =
        results.iter().filter(|r| !r.ok).collect();
    let items: Vec<Value> = results
        .iter()
        .filter(|r| r.ok)
        .map(|r| {
            let mut v = summarize_vm(&r.vm.as_ref().map(obj_value).unwrap_or(Value::Null), now);
            if r.reclaim_pending {
                v["reclaim_pending"] = json!(true);
            }
            v
        })
        .collect();
    ok(json!({
        "updated": results.len() - failed.len(),
        "missing": failed.iter().filter(|r| r.code.as_deref() == Some("vm_not_found")).map(|r| r.id.clone()).collect::<Vec<_>>(),
        "failed": failed.iter().map(|r| json!({ "id": r.id, "code": r.code, "error": r.error })).collect::<Vec<_>>(),
        "items": items,
    }))
}

/// `POST /api/panel/vms/reconcile-fingerprints` (`reconcileOfficialFingerprints`).
pub async fn reconcile_fingerprints(State(state): State<PanelState>) -> Response {
    let (_svc, lc, rt) = match ctx(&state) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let mut s = [0u32; 5];
    for (id, _) in vm2_slot::vm_file::scan_vm_records(&lc.deps.store.vms_dir()).0 {
        s[0] += 1;
        let r = rt.reconcile_fingerprint(&id).await;
        if r.get("leftover")
            .and_then(|l| l.get("removed"))
            .is_some_and(|v| truthy(Some(v)))
        {
            s[2] += 1;
        }
        if truthy(r.get("replaced_device")) {
            s[3] += 1;
        }
        if truthy(r.get("wrote")) {
            s[1] += 1;
        } else {
            s[4] += 1;
        }
    }
    ok(
        json!({ "scanned": s[0], "reconciled": s[1], "leftover_removed": s[2], "replaced_device": s[3], "skipped": s[4] }),
    )
}

/// `?force=1` helper shared by routes that take it.
pub fn force_flag(meta: &RequestMeta) -> bool {
    query_param(&meta.search, "force").as_deref() == Some("1")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthKind;
    use crate::node_headers::NodeHeaders;
    use http_body_util::BodyExt as _;
    use parking_lot::Mutex;

    struct StubFleetRuntime {
        wired_gemini: bool,
        delegated_bodies: Mutex<Vec<Vec<u8>>>,
    }

    impl StubFleetRuntime {
        fn new(wired_gemini: bool) -> Self {
            Self {
                wired_gemini,
                delegated_bodies: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl SlotFleetRuntime for StubFleetRuntime {
        fn proxies(&self) -> &dyn PackageProxies {
            unreachable!()
        }
        fn package_exit(&self) -> &dyn PackageExit {
            unreachable!()
        }
        fn package_identity(&self) -> &dyn PackageIdentity {
            unreachable!()
        }
        fn package_credentials(&self) -> &dyn PackageCredentials {
            unreachable!()
        }
        fn fleet_ops(&self) -> &dyn vm2_slot::fleet::FleetOps {
            unreachable!()
        }
        fn routing(&self) -> Value {
            json!({})
        }
        fn user_vm_create_quota(&self, _id: &str) -> Option<f64> {
            None
        }
        fn afo_config(&self) -> Value {
            json!({})
        }
        fn occupied_ids(&self) -> Vec<String> {
            Vec::new()
        }
        fn telemetry_default_enabled(&self) -> bool {
            true
        }
        fn check_supplier(
            &self,
            _options: &Value,
            _owner: Option<&str>,
        ) -> Result<bool, (u16, String, String)> {
            Ok(false)
        }
        fn apply_supplier(&self, _vm_id: &str, _options: &Value, _owner: Option<&str>) {}
        async fn fill_timezone(&self, _vm_id: &str) {}
        async fn reload(&self, _vm: &Value) -> (bool, Option<String>) {
            (true, None)
        }
        async fn bring_up(&self, _vm_id: &str, _bind_subscription: bool) -> Value {
            json!({})
        }
        async fn reconcile_fingerprint(&self, _vm_id: &str) -> Value {
            json!({})
        }
        async fn import_gemini_package(
            &self,
            _meta: &RequestMeta,
            _auth: &AuthContext,
            raw_body: Vec<u8>,
        ) -> Option<Response> {
            if !self.wired_gemini {
                return None;
            }
            self.delegated_bodies.lock().push(raw_body);
            Some(json(
                StatusCode::CREATED,
                &json!({ "ok": true, "data": { "platform": "gemini", "proxy_created": true } }),
            ))
        }
    }

    fn test_meta() -> RequestMeta {
        RequestMeta {
            method: "POST".into(),
            raw_url: "/api/panel/vms/package".into(),
            path: "/api/panel/vms/package".into(),
            search: String::new(),
            headers: NodeHeaders::default(),
            remote_addr: None,
            encrypted: false,
        }
    }

    fn auth_with_role(role: &str) -> AuthContext {
        AuthContext {
            scope: None,
            kind: AuthKind::Session,
            user: Some(role.into()),
            role: Some(role.into()),
            user_id: (role == "user").then(|| "u-1".into()),
            vm_create_quota: None,
            buyer_owner: None,
            token: String::new(),
        }
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn is_gemini_package_matches_bare_envelope_family_and_credential_only() {
        assert!(is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "gemini" }
        })));
        assert!(is_gemini_package(&json!({
            "package": {
                "type": "vm2api-vm-package",
                "version": 2,
                "vm": { "platform": "gemini" }
            },
            "proxy_id": "px-1"
        })));
        assert!(is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "family": "gemini" }
        })));
        assert!(is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": {},
            "credential": { "platform": "gemini" }
        })));
        // Conflicting platform vs family must fall through to parse_vm_package's conflict check.
        assert!(!is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "gemini", "family": "anthropic" }
        })));
        // Non-package JSON is not a Gemini package.
        assert!(!is_gemini_package(&json!({ "platform": "gemini" })));
        assert!(!is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "anthropic" }
        })));
        assert!(!is_gemini_package(&json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "openai" }
        })));
    }

    #[tokio::test]
    async fn gemini_package_delegation_enforces_admin_and_forwards_raw_body() {
        let bare = json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "gemini", "auth_method": "oauth" },
            "proxy": { "kind": "socks5", "host": "203.0.113.10", "port": 1080 }
        });
        let bare_bytes = serde_json::to_vec(&bare).unwrap();
        let envelope = json!({
            "package": bare.clone(),
            "name": "custom-gem"
        });
        let env_bytes = serde_json::to_vec(&envelope).unwrap();

        let rt = StubFleetRuntime::new(true);
        let meta = test_meta();
        let admin = auth_with_role("admin");
        let user = auth_with_role("user");

        // Admin bare package delegates with exact bytes.
        let resp = maybe_delegate_gemini_package(&rt, &meta, &admin, &bare, bare_bytes.clone())
            .await
            .expect("bare gemini package should delegate");
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(body_json(resp).await["data"]["platform"], "gemini");

        // Admin enveloped package delegates with exact envelope bytes intact.
        let resp = maybe_delegate_gemini_package(&rt, &meta, &admin, &envelope, env_bytes.clone())
            .await
            .expect("enveloped gemini package should delegate");
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(
            rt.delegated_bodies.lock().as_slice(),
            &[bare_bytes.clone(), env_bytes.clone()]
        );

        // Non-admin is rejected with 403 for both bare and enveloped packages without delegating.
        for (doc, bytes) in [(&bare, bare_bytes.clone()), (&envelope, env_bytes.clone())] {
            let resp = maybe_delegate_gemini_package(&rt, &meta, &user, doc, bytes)
                .await
                .expect("non-admin gemini package should return 403");
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);
            assert_eq!(body_json(resp).await["error"]["code"], "forbidden");
        }
        assert_eq!(rt.delegated_bodies.lock().len(), 2);

        // Unwired runtime falls back to 409 credential_kind_mismatch.
        let unwired = StubFleetRuntime::new(false);
        let resp =
            maybe_delegate_gemini_package(&unwired, &meta, &admin, &bare, bare_bytes.clone())
                .await
                .expect("unwired gemini package should return 409");
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            body_json(resp).await["error"]["code"],
            "credential_kind_mismatch"
        );

        // Non-Gemini package returns None so Claude/Codex handling proceeds.
        let claude = json!({
            "type": "vm2api-vm-package",
            "version": 2,
            "vm": { "platform": "anthropic" }
        });
        assert!(
            maybe_delegate_gemini_package(
                &rt,
                &meta,
                &admin,
                &claude,
                serde_json::to_vec(&claude).unwrap(),
            )
            .await
            .is_none()
        );
    }
}
