//! Kernel routes (package P8): catalogue, releases, pull, install / crag-update with the
//! background job poll and cancel, wrap-cli sample / binaries / sync, dataplane switch, the
//! per-slot kernel switch, wrap-cli promote / repair and the official-CC bootstrap.
//!
//! Ports the route bodies of `admin/panel-routes.mjs` :3273-3344 (kernel-switch), :5555-5743
//! (kernels, releases, pull, install, install poll, cancel, wrap-cli), :5740-5920 (dataplane),
//! :5921-6056 (wrap-cli binaries / release / sync), :8534-8641 (promote / repair / official CC):
//! request validation in Node's order, the RBAC-independent identity rules
//! (`mayBindSubscription`, `bindSubscription`), the tenant checks (`userMissesVmId`), the
//! in-memory job tables (`kernelInstallJobs` with its 256 cap and 15-minute expiry,
//! `kernelSwitchJobs` with one running job per slot) and every response shape.
//!
//! Everything that touches a slot, the package caches or GitHub is behind [`KernelOps`]: vm2d
//! implements it on the vm2-slot service layer (kernel install journal + resume, kernel switch,
//! fleet sync, official CC; S6/S6b) and the release fetcher. This module never writes vm.json,
//! never touches a container and never changes an exit — those stay in vm2-slot.

use super::RequestMeta;
use crate::auth::AuthContext;
use crate::p8::{P8Deps, unconfigured};
use crate::response::{fail_body, json, ok};
use crate::routes::spec::Method;
use crate::state::PanelState;
use async_trait::async_trait;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::response::Response;
use axum::routing::{MethodRouter, get, post};
use http::StatusCode;
use parking_lot::Mutex;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Caller facts the kernel operations need (`bindSubscription` / `mayBindSubscription` decided by
/// the route).
#[derive(Clone, Debug, Default)]
pub struct KernelCaller {
    /// `mayBindSubscription` (install) / `bindSubscription` (switch, dataplane).
    pub bind_subscription: bool,
}

/// The slot / cache / release operations behind the kernel routes (vm2d: vm2-slot + release
/// fetcher). Every method returns Node's result object for that call.
#[async_trait]
pub trait KernelOps: Send + Sync {
    /// `describeKernelCatalog(projectRoot)`.
    fn catalog(&self) -> Value;
    /// `cragReleasePin(projectRoot)` (`null` when absent).
    fn crag_pin(&self) -> Value;
    /// `geminiReleasePin(projectRoot)`.
    fn gemini_pin(&self) -> Value;
    /// `getCragLicense(projectRoot, vm, { initialize: false }).license` and
    /// `getCragLicense(projectRoot, vm, { preferInstalled: false }).license`.
    fn licenses(&self, vm: &Value) -> (Value, Value);
    /// `listKernelReleaseVersions()`; `Err` → 502 `kernel_releases_unavailable`.
    async fn release_versions(&self) -> Result<Value, ()>;
    /// `pullKernelRelease(projectRoot, { kernel, tag, latest })` →
    /// `{ ok, kernel?, release?, code?, error? }`.
    async fn pull(&self, kernel: &str, tag: &str, latest: bool) -> Value;
    /// `installKernelTargets({ targets, preserveSelection, cragSubscription? })` → report.
    async fn install(
        &self,
        targets: Vec<Value>,
        preserve_selection: bool,
        caller: KernelCaller,
    ) -> Value;
    /// `listActiveKernelInstalls()`.
    fn active_installs(&self) -> Vec<Value>;
    /// `cancelKernelInstall(id, { batch })` → `{ ok, ... }` / `{ ok: false, code, error }`.
    fn cancel_install(&self, id: &str, batch: bool) -> Value;
    /// `cancelAllKernelInstalls({ allow })` (ids the caller may manage).
    fn cancel_all_installs(&self, allow: &(dyn Fn(&str) -> bool + Sync)) -> Vec<Value>;
    /// `describeWrapSample(projectRoot)`.
    fn wrap_sample(&self) -> Value;
    /// `resolveKernelDataplane({}, routing) || 'wrap'`.
    fn default_dataplane(&self) -> String;
    /// `replaceCragKernelBinary(projectRoot, raw)`.
    fn replace_crag_kernel(&self, raw: &[u8]) -> Value;
    /// `makeWrapSample(projectRoot, { glibcFromDir })` (glibc source resolved from `glibc_vm`).
    fn make_wrap_sample(&self, glibc_vm: &str) -> Value;
    /// `replaceKernelBinary(projectRoot, buf)`.
    fn replace_kernel(&self, raw: &[u8]) -> Value;
    /// `POST /wrap-cli/kernel/release`: download + replace binaries + sync → `(status, body)`.
    async fn kernel_release(&self, body: &Value) -> (u16, Value);
    /// `syncInstalledKernels(...)` (`POST /wrap-cli/sync`) → report.
    async fn sync(&self, body: &Value) -> Value;
    /// `POST /dataplane` after validation: `(status, body)`.
    async fn dataplane(
        &self,
        value: &str,
        targets: DataplaneTargets,
        caller: KernelCaller,
    ) -> (u16, Value);
    /// Run the kernel switch (`applySlotPolicyWithRuntime(id, patch, { bindSubscription })`) and
    /// return the finished job fields (`status`, `error`, `reclaim_pending`, `deferred_*`).
    async fn kernel_switch(
        &self,
        id: &str,
        patch: &Map<String, Value>,
        caller: KernelCaller,
    ) -> SwitchOutcome;
    /// `parseSlotEnginePolicyPatch({ dataplane, crag_kernel_version })`.
    fn parse_policy(&self, dataplane: &str, version: &Value) -> Result<Map<String, Value>, String>;
    /// `isCragDebian13Kernel(vm.kernel)`.
    fn crag_debian13(&self, vm: &Value) -> bool;
    /// `slotHost(vm).supports(cap)`.
    fn host_supports(&self, vm: &Value, cap: &str) -> bool;
    /// `captureWrapSample(projectRoot, vm)`.
    fn capture_wrap_sample(&self, vm: &Value) -> Value;
    /// `POST /vms/:id/wrap-cli/repair` under the slot lock → `(status, body)`.
    async fn wrap_repair(&self, id: &str, mode: &str) -> (u16, Value);
    /// `readOfficialCcStatus(officialCcHome(projectRoot, id))` (`null` when absent).
    fn official_cc_status(&self, id: &str) -> Value;
    /// `canOfficialCc(vm.claude?.mode)`.
    fn can_official_cc(&self, vm: &Value) -> bool;
    /// `scheduleOfficialCcBootstrap({ vmId, force, manual: true, ... })` → its result.
    fn schedule_official_cc(&self, id: &str, force: bool) -> Value;
    /// A new job / operation id (`randomUUID()`).
    fn uuid(&self) -> String;
    /// `new Date().toISOString()`.
    fn now_iso(&self) -> String;
    /// `Date.now()`.
    fn now_ms(&self) -> i64;
}

/// `parseSlotPolicyTargets({ ids, all })`.
#[derive(Clone, Debug, PartialEq)]
pub enum DataplaneTargets {
    All,
    Ids(Vec<String>),
}

/// The finished part of a kernel switch job.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SwitchOutcome {
    pub ok: bool,
    pub code: Option<String>,
    pub error: Option<String>,
    pub reclaim_pending: bool,
    pub deferred_start: bool,
    pub deferred_reason: Option<String>,
    pub start_error: Option<String>,
}

#[derive(Clone)]
struct InstallJob {
    targets: Vec<Value>,
    state: &'static str,
    report: Option<Value>,
    /// `Infinity` while running.
    expires_at: Option<i64>,
}

/// Services and job tables behind the kernel routes.
pub struct KernelDeps {
    pub ops: Arc<dyn KernelOps>,
    install_jobs: Mutex<HashMap<String, InstallJob>>,
    switch_jobs: Mutex<BTreeMap<String, Map<String, Value>>>,
}

impl KernelDeps {
    pub fn new(ops: Arc<dyn KernelOps>) -> Arc<Self> {
        Arc::new(Self {
            ops,
            install_jobs: Mutex::new(HashMap::new()),
            switch_jobs: Mutex::new(BTreeMap::new()),
        })
    }

    fn prune_install_jobs(&self) {
        let now = self.ops.now_ms();
        self.install_jobs
            .lock()
            .retain(|_, j| j.expires_at.is_none_or(|t| t > now));
    }

    /// The last switch job of a slot (`kernelSwitchJobs.get(id)`).
    pub fn switch_job(&self, id: &str) -> Option<Map<String, Value>> {
        self.switch_jobs.lock().get(id).cloned()
    }
}

pub fn handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![
        (Method::Get, "/api/panel/kernels", get(kernels)),
        (Method::Get, "/api/panel/kernels/releases", get(releases)),
        (Method::Post, "/api/panel/kernels/pull", post(pull)),
        (Method::Post, "/api/panel/kernels/install", post(install)),
        (
            Method::Post,
            "/api/panel/kernels/crag-update",
            post(install),
        ),
        (Method::Get, "/api/panel/kernels/install", get(install_poll)),
        (
            Method::Post,
            "/api/panel/kernels/install/cancel",
            post(cancel),
        ),
        (Method::Get, "/api/panel/wrap-cli", get(wrap_cli)),
        (Method::Post, "/api/panel/dataplane", post(dataplane)),
        (
            Method::Post,
            "/api/panel/wrap-cli/crag-kernel",
            post(crag_kernel),
        ),
        (Method::Post, "/api/panel/wrap-cli/make", post(wrap_make)),
        (
            Method::Post,
            "/api/panel/wrap-cli/kernel/release",
            post(kernel_release),
        ),
        (
            Method::Post,
            "/api/panel/wrap-cli/kernel",
            post(kernel_upload),
        ),
        (Method::Post, "/api/panel/wrap-cli/sync", post(wrap_sync)),
        (
            Method::Get,
            "/api/panel/vms/:id/kernel-switch",
            get(kernel_switch),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/kernel-switch",
            post(kernel_switch),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/wrap-cli/promote",
            post(wrap_promote),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/wrap-cli/repair",
            post(wrap_repair),
        ),
        (
            Method::Get,
            "/api/panel/vms/:id/official-cc-bootstrap",
            get(official_cc),
        ),
        (
            Method::Post,
            "/api/panel/vms/:id/official-cc-bootstrap",
            post(official_cc),
        ),
    ]
}

/// Number of routes this module registers.
pub const ROUTE_COUNT: usize = 20;

fn deps(state: &PanelState) -> Option<(Arc<P8Deps>, Arc<KernelDeps>)> {
    let p = state.p8.clone()?;
    let k = p.kernels.clone()?;
    Some((p, k))
}

macro_rules! need {
    ($state:expr) => {
        match deps(&$state) {
            Some(d) => d,
            None => return unconfigured(),
        }
    };
}

fn status_of(n: u16) -> StatusCode {
    StatusCode::from_u16(n).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn err(status: u16, code: &str, message: &str) -> Response {
    json(status_of(status), &fail_body(code, message))
}

/// `readBody(req, max)`: the body or Node's `readBody` error (`httpError` → server catch).
async fn read_body(body: Body, max: usize) -> Result<Value, Box<Response>> {
    crate::body::read_json_body(body, max)
        .await
        .map_err(|e| Box::new(axum::response::IntoResponse::into_response(e)))
}

/// `readBody(req, max).catch(() => ({}))`.
async fn read_body_or_empty(body: Body, max: usize) -> Value {
    crate::body::read_json_body_or_empty(body, max).await
}

/// `!!panelIdentity(req).user && role === 'admin' && !req.apiKeyKind && sameOriginPost(...)`.
fn session_admin_same_origin(state: &PanelState, auth: &AuthContext, meta: &RequestMeta) -> bool {
    let ident = auth.identity();
    !auth.has_api_key_kind()
        && ident.role == crate::acl::PanelRole::Admin
        && ident.user.as_deref().is_some_and(|u| !u.is_empty())
        && meta.same_origin_post(state.config.base_url.as_deref())
}

/// `userMissesVmId(req, projectRoot, id)`.
fn user_misses_vm(p8: &P8Deps, auth: &AuthContext, id: &str) -> bool {
    if auth.identity().role != crate::acl::PanelRole::User {
        return false;
    }
    let vm = if id.is_empty() {
        None
    } else {
        p8.slots.get(id)
    };
    let mine = crate::jscompat_local::js_trim(auth.user_id.as_deref().unwrap_or("")).to_owned();
    match vm {
        None => true,
        Some(v) => {
            let owner = owner_of(&v);
            owner.is_none() || owner.as_deref() != Some(mine.as_str()).filter(|m| !m.is_empty())
        }
    }
}

fn owner_of(vm: &Value) -> Option<String> {
    let raw = vm.get("owner_user_id")?;
    let s = match raw {
        Value::String(s) => s.clone(),
        Value::Null => return None,
        o => crate::jscompat_local::js_string(Some(o)),
    };
    let t = crate::jscompat_local::js_trim(&s).to_owned();
    (!t.is_empty()).then_some(t)
}

/// `GET /api/panel/kernels` (panel-routes.mjs:5555-5580).
async fn kernels(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let (p8, k) = need!(state);
    let role = auth.identity().role;
    let mine = auth.user_id.clone();
    let mut licenses = Map::new();
    let mut install_licenses = Map::new();
    let mut installations = Map::new();
    for summary in p8.slots.list() {
        // keyScopeVms(req) = filterVmsForPanel(listVms, { role, userId }), then !isCodexVm.
        let visible = match role {
            crate::acl::PanelRole::Admin | crate::acl::PanelRole::Super => true,
            _ => {
                let me = mine
                    .as_deref()
                    .map(crate::jscompat_local::js_trim)
                    .filter(|s| !s.is_empty());
                me.is_some() && owner_of(&summary).as_deref() == me
            }
        };
        if !visible || super::crag::is_codex(&summary) {
            continue;
        }
        let Some(id) = summary.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(vm) = p8.slots.get(id) else { continue };
        let (lic, install_lic) = k.ops.licenses(&vm);
        let vid = vm
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(id)
            .to_owned();
        licenses.insert(vid.clone(), lic);
        install_licenses.insert(vid.clone(), install_lic);
        if let Some(inst) = summary
            .get("kernel_installation")
            .filter(|v| crate::jscompat_local::truthy(Some(v)))
        {
            installations.insert(vid, inst.clone());
        }
    }
    json(
        StatusCode::OK,
        &ok(json!({
            "kernels": k.ops.catalog(),
            "crag_pin": k.ops.crag_pin(),
            "gemini_pin": k.ops.gemini_pin(),
            "licenses": licenses,
            "install_licenses": install_licenses,
            "installations": installations,
        })),
    )
}

/// `GET /api/panel/kernels/releases`.
async fn releases(State(state): State<PanelState>) -> Response {
    let (_, k) = need!(state);
    match k.ops.release_versions().await {
        Ok(v) => json(StatusCode::OK, &ok(v)),
        Err(()) => err(502, "kernel_releases_unavailable", "暂时无法读取发行版本"),
    }
}

/// `kernelReleaseHttpStatus(code)` (release-kernel.mjs:56).
pub fn kernel_release_http_status(code: &str) -> u16 {
    vm2_crag::release_kernel::kernel_release_http_status(code)
}

/// `POST /api/panel/kernels/pull` (:5593-5622).
async fn pull(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let b = match read_body(body, 8 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let kernel = b.get("kernel").and_then(Value::as_str);
    let tag = b.get("tag");
    let latest = b.get("latest");
    let invalid = !b.is_object()
        || !matches!(kernel, Some("cli-node" | "crag"))
        || tag.is_some_and(|t| !t.is_null() && !t.is_string())
        || latest.is_some_and(|l| !l.is_null() && !l.is_boolean());
    if invalid {
        return err(400, "kernel_target_invalid", "请选择 cli-node 或 CRAG");
    }
    let tag_s = tag.and_then(Value::as_str).unwrap_or("");
    let result = k
        .ops
        .pull(
            kernel.unwrap_or(""),
            tag_s,
            latest != Some(&Value::Bool(false)),
        )
        .await;
    if result.get("ok") != Some(&Value::Bool(true)) {
        let code = result.get("code").and_then(Value::as_str).unwrap_or("");
        return json(
            status_of(kernel_release_http_status(code)),
            &json!({ "ok": false, "error": { "code": result.get("code").cloned().unwrap_or(Value::Null), "message": result.get("error").cloned().unwrap_or(Value::Null) } }),
        );
    }
    let mut data = Map::new();
    data.insert(
        "kernel".into(),
        result.get("kernel").cloned().unwrap_or(Value::Null),
    );
    if let Some(r) = result
        .get("release")
        .filter(|v| crate::jscompat_local::truthy(Some(v)))
    {
        data.insert("release".into(), r.clone());
    }
    json(StatusCode::OK, &ok(Value::Object(data)))
}

/// `isReleaseTag(value)`.
fn is_release_tag(v: &str) -> bool {
    super::release::is_release_tag(v)
}

/// `isCragPayloadTag(tag)`: `payload-YYYY.MM.DD-crag-X.Y.Z(-legacy)?`.
pub fn is_crag_payload_tag(tag: &str) -> bool {
    vm2_crag::kernel_catalog::is_crag_payload_tag(tag)
}

/// `validateKernelTargets(projectRoot, targets)` → `Err((status, code, message))`.
fn validate_targets(
    p8: &P8Deps,
    targets: Option<&Value>,
) -> Result<(), (u16, &'static str, &'static str)> {
    let list = match targets.and_then(Value::as_array) {
        Some(l) if !l.is_empty() => l,
        _ => {
            return Err((400, "kernel_targets_required", "请明确选择虚拟机和内核"));
        }
    };
    let mut seen = std::collections::HashSet::new();
    for t in list {
        let id = t.get("id").and_then(Value::as_str);
        let kernel = t.get("kernel").and_then(Value::as_str);
        if !t.is_object()
            || !id.is_some_and(crate::app::is_valid_vm_id)
            || !matches!(kernel, Some("cli-node" | "crag"))
        {
            return Err((400, "kernel_target_invalid", "虚拟机 ID 或内核无效"));
        }
        if let Some(et) = t.get("expected_tag") {
            if !et.as_str().is_some_and(is_release_tag) {
                return Err((400, "kernel_tag_invalid", "请选择有效的内核发行版本"));
            }
        }
        if let Some(pt) = t.get("payload_tag") {
            if kernel != Some("crag") || !pt.as_str().is_some_and(is_crag_payload_tag) {
                return Err((400, "kernel_target_invalid", "CRAG 载荷版本无效"));
            }
        }
        let id = id.unwrap_or("");
        if !seen.insert(id.to_owned()) {
            return Err((400, "kernel_target_duplicate", "同一虚拟机不能重复选择"));
        }
        let vm = p8.slots.get(id);
        if vm
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            != Some(id)
        {
            return Err((404, "vm_not_found", "所选虚拟机不存在"));
        }
    }
    Ok(())
}

/// `POST /api/panel/kernels/install` and `/crag-update` (:5624-5695).
async fn install(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (p8, k) = need!(state);
    let b = match read_body(body, 32 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    if let Err((s, c, m)) = validate_targets(&p8, b.get("targets")) {
        return err(s, c, m);
    }
    let targets: Vec<Value> = b["targets"].as_array().cloned().unwrap_or_default();
    let may_bind = auth.is_master_kind() || session_admin_same_origin(&state, &auth, &meta);
    if !may_bind
        && targets
            .iter()
            .any(|t| t.get("reissue") == Some(&Value::Bool(true)))
    {
        return err(
            403,
            "forbidden",
            "只有从面板确认安装的管理员才能绑定订阅许可。",
        );
    }
    if targets.iter().any(|t| {
        user_misses_vm(
            &p8,
            &auth,
            t.get("id").and_then(Value::as_str).unwrap_or(""),
        )
    }) {
        return err(403, "forbidden", "无权管理所选虚拟机");
    }
    let update_existing = meta.path == "/api/panel/kernels/crag-update";
    if update_existing
        && targets.iter().any(|t| {
            t.get("kernel").and_then(Value::as_str) != Some("crag")
                || !(t
                    .get("payload_tag")
                    .is_some_and(|v| crate::jscompat_local::truthy(Some(v)))
                    || t.get("expected_tag")
                        .is_some_and(|v| crate::jscompat_local::truthy(Some(v))))
        })
    {
        return err(400, "kernel_target_invalid", "更新必须指定 CRAG 发行版本");
    }
    let full: Vec<Value> = targets
        .iter()
        .map(|t| {
            let mut o = t.as_object().cloned().unwrap_or_default();
            o.insert("update_existing".into(), Value::Bool(update_existing));
            Value::Object(o)
        })
        .collect();
    let preserve = b.get("preserve_selection") == Some(&Value::Bool(true));
    let caller = KernelCaller {
        bind_subscription: may_bind,
    };
    if b.get("background") == Some(&Value::Bool(true)) {
        k.prune_install_jobs();
        if k.install_jobs.lock().len() >= 256 {
            return err(
                429,
                "kernel_install_queue_full",
                "内核安装任务过多，请稍后再试。",
            );
        }
        let job_id = k.ops.uuid();
        let short: Vec<Value> = targets
            .iter()
            .map(|t| json!({ "id": t.get("id").cloned().unwrap_or(Value::Null), "kernel": t.get("kernel").cloned().unwrap_or(Value::Null) }))
            .collect();
        k.install_jobs.lock().insert(
            job_id.clone(),
            InstallJob {
                targets: short.clone(),
                state: "running",
                report: None,
                expires_at: None,
            },
        );
        let kd = k.clone();
        let jid = job_id.clone();
        tokio::spawn(async move {
            let ops = kd.ops.clone();
            let run = tokio::spawn(async move { ops.install(full, preserve, caller).await });
            let (state, report) = match run.await {
                Ok(r) => {
                    for item in r
                        .get("items")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                    {
                        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                        let item_ok = item.get("ok") == Some(&Value::Bool(true));
                        tracing::info!(target: "kernel-install", id, ok = item_ok, "background install item");
                    }
                    ("completed", Some(r))
                }
                Err(_) => {
                    tracing::warn!(target: "kernel-install", job = %jid, "background job did not return a result");
                    ("unknown", None)
                }
            };
            let expires = kd.ops.now_ms() + 15 * 60_000;
            if let Some(j) = kd.install_jobs.lock().get_mut(&jid) {
                j.state = state;
                j.report = report;
                j.expires_at = Some(expires);
            }
        });
        return json(
            status_of(202),
            &ok(json!({ "background": true, "job_id": job_id, "targets": short })),
        );
    }
    let report = k.ops.install(full, preserve, caller).await;
    json(StatusCode::OK, &ok(report))
}

/// `GET /api/panel/kernels/install` (:5697-5710).
async fn install_poll(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let (p8, k) = need!(state);
    let job_id = url::form_urlencoded::parse(meta.search.trim_start_matches('?').as_bytes())
        .find(|(n, _)| n == "job_id")
        .map(|(_, v)| v.into_owned());
    if let Some(job_id) = job_id {
        k.prune_install_jobs();
        let job = k.install_jobs.lock().get(&job_id).cloned();
        let hidden = job.as_ref().is_none_or(|j| {
            j.targets.iter().any(|t| {
                user_misses_vm(
                    &p8,
                    &auth,
                    t.get("id").and_then(Value::as_str).unwrap_or(""),
                )
            })
        });
        let Some(job) = job.filter(|_| !hidden) else {
            return err(
                404,
                "kernel_install_job_missing",
                "未找到安装结果，请核对槽位后再操作。",
            );
        };
        let mut data = Map::new();
        data.insert("state".into(), Value::String(job.state.into()));
        if let Some(r) = job.report {
            data.insert("report".into(), r);
        }
        return json(StatusCode::OK, &ok(Value::Object(data)));
    }
    let items: Vec<Value> = k
        .ops
        .active_installs()
        .into_iter()
        .filter(|i| {
            !user_misses_vm(
                &p8,
                &auth,
                i.get("id").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    json(StatusCode::OK, &ok(json!({ "items": items })))
}

/// `POST /api/panel/kernels/install/cancel` (:5712-5727).
async fn cancel(
    State(state): State<PanelState>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (p8, k) = need!(state);
    let b = read_body_or_empty(body, 8 * 1024).await;
    let batch = b.get("batch") == Some(&Value::Bool(true));
    if b.get("all") == Some(&Value::Bool(true)) {
        let allow = |id: &str| !user_misses_vm(&p8, &auth, id);
        let cancelled = k.ops.cancel_all_installs(&allow);
        return json(
            StatusCode::OK,
            &ok(json!({ "ok": true, "cancelled": cancelled })),
        );
    }
    let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
    if id.is_empty() {
        return err(400, "vm_id_required", "请选择虚拟机");
    }
    if user_misses_vm(&p8, &auth, &id) {
        return err(403, "forbidden", "无权管理所选虚拟机");
    }
    let result = k.ops.cancel_install(&id, batch);
    if result.get("ok") != Some(&Value::Bool(true)) {
        return json(
            status_of(404),
            &json!({ "ok": false, "error": { "code": result.get("code").cloned().unwrap_or(Value::Null), "message": result.get("error").cloned().unwrap_or(Value::Null) } }),
        );
    }
    json(StatusCode::OK, &ok(result))
}

/// `GET /api/panel/wrap-cli` (:5729-5738).
async fn wrap_cli(State(state): State<PanelState>) -> Response {
    let (_, k) = need!(state);
    let mut sample = k.ops.wrap_sample().as_object().cloned().unwrap_or_default();
    sample.insert("dataplane".into(), Value::String(k.ops.default_dataplane()));
    json(StatusCode::OK, &ok(Value::Object(sample)))
}

/// `parseKernelDataplanePatch(value)` → `Ok(value)` (`''` = inherit) / `Err(message)`.
pub fn parse_kernel_dataplane_patch(v: Option<&Value>) -> Result<String, String> {
    match v {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::String(s)) if s.is_empty() => return Ok(String::new()),
        _ => {}
    }
    let raw = match v {
        Some(Value::String(s)) => s.clone(),
        Some(o) => crate::jscompat_local::js_string(Some(o)),
        None => String::new(),
    };
    let s = crate::jscompat_local::js_trim(&raw)
        .to_lowercase()
        .replace('_', "-");
    let parsed = match s.as_str() {
        "" | "inherit" | "global" | "default" | "auto" => "",
        "wrap" | "cli-node" | "native-messages" | "nativemessages" => "wrap",
        "cc" | "cc-node" => "cc",
        "crag" | "official-cli" | "official-cc" | "claude-code" => "crag",
        _ => "",
    };
    Ok(parsed.to_owned())
}

/// `POST /api/panel/dataplane` (:5740-5920): validation here, the switch in `KernelOps`.
async fn dataplane(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    body: Body,
) -> Response {
    let (_, k) = need!(state);
    let b = read_body_or_empty(body, 8 * 1024).await;
    let parsed = parse_kernel_dataplane_patch(b.get("dataplane"));
    let value = match parsed {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => {
            return err(
                400,
                "invalid_dataplane",
                "dataplane must be wrap, cc, or crag",
            );
        }
        Err(e) => return err(400, "invalid_dataplane", &e),
    };
    let ids = b.get("ids");
    let all = b.get("all") == Some(&Value::Bool(true)) || !ids.is_some_and(Value::is_array);
    let targets = if all {
        DataplaneTargets::All
    } else {
        let mut v: Vec<String> = Vec::new();
        for id in ids.and_then(Value::as_array).into_iter().flatten() {
            let s = match id {
                Value::Null => String::new(),
                Value::Bool(false) => String::new(),
                Value::String(s) => s.clone(),
                o if !crate::jscompat_local::truthy(Some(o)) => String::new(),
                o => crate::jscompat_local::js_string(Some(o)),
            };
            let t = crate::jscompat_local::js_trim(&s).to_owned();
            if !t.is_empty() && !v.contains(&t) {
                v.push(t);
            }
        }
        if v.is_empty() {
            return json(
                status_of(400),
                &json!({ "ok": false, "error": { "message": "ids required" } }),
            );
        }
        DataplaneTargets::Ids(v)
    };
    let caller = KernelCaller {
        bind_subscription: session_admin_same_origin(&state, &auth, &meta),
    };
    let (status, body) = k.ops.dataplane(&value, targets, caller).await;
    json(status_of(status), &body)
}

/// `POST /api/panel/wrap-cli/crag-kernel` (:5921-5928).
async fn crag_kernel(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let raw = match crate::body::read_raw_body(body, 32 * 1024 * 1024).await {
        Ok(r) => r,
        Err(e) => return axum::response::IntoResponse::into_response(e),
    };
    let written = k.ops.replace_crag_kernel(&raw);
    replaced_answer(written)
}

fn replaced_answer(r: Value) -> Response {
    if r.get("ok") != Some(&Value::Bool(true)) {
        return json(
            status_of(400),
            &json!({ "ok": false, "error": { "code": r.get("code").cloned().unwrap_or(Value::Null), "message": r.get("error").cloned().unwrap_or(Value::Null) } }),
        );
    }
    json(StatusCode::OK, &ok(r))
}

/// `POST /api/panel/wrap-cli/make` (:5929-5942).
async fn wrap_make(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let b = read_body_or_empty(body, 8 * 1024).await;
    let pick = |key: &str| {
        b.get(key)
            .filter(|v| crate::jscompat_local::truthy(Some(v)))
            .map(|v| crate::jscompat_local::js_string(Some(v)))
    };
    let glibc_vm = pick("glibc_vm")
        .or_else(|| pick("glibcVm"))
        .unwrap_or_default();
    let glibc_vm = crate::jscompat_local::js_trim(&glibc_vm).to_owned();
    replaced_answer(k.ops.make_wrap_sample(&glibc_vm))
}

/// `POST /api/panel/wrap-cli/kernel/release` (:5943-6020).
async fn kernel_release(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let b = read_body_or_empty(body, 8 * 1024).await;
    let (status, out) = k.ops.kernel_release(&b).await;
    json(status_of(status), &out)
}

/// `POST /api/panel/wrap-cli/kernel` (:6022-6040): raw binary upload.
async fn kernel_upload(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let max = state.config.max_body_bytes;
    let raw = match crate::body::read_raw_body(body, max).await {
        Ok(r) => r,
        Err(e) => {
            // `json(res, status, { ok: false, ...error.body })`.
            let mut o = Map::new();
            o.insert("ok".into(), Value::Bool(false));
            if let Some(m) = e.body.as_object() {
                for (key, v) in m {
                    o.insert(key.clone(), v.clone());
                }
            }
            return json(e.status, &Value::Object(o));
        }
    };
    if raw.is_empty() {
        return err(400, "kernel_empty", "kernel binary required");
    }
    replaced_answer(k.ops.replace_kernel(&raw))
}

/// `POST /api/panel/wrap-cli/sync` (:6042-6056).
async fn wrap_sync(State(state): State<PanelState>, body: Body) -> Response {
    let (_, k) = need!(state);
    let b = read_body_or_empty(body, 32 * 1024).await;
    let report = k.ops.sync(&b).await;
    let status = if report.get("ok") == Some(&Value::Bool(true)) {
        200
    } else {
        400
    };
    json(status_of(status), &ok(report))
}

/// `GET|POST /api/panel/vms/:id/kernel-switch` (:3273-3344).
async fn kernel_switch(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Extension(auth): Extension<AuthContext>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let (p8, k) = need!(state);
    if !crate::app::is_valid_vm_id(&id) {
        return err(400, "invalid_vm_id", "非法槽位 ID");
    }
    let Some(vm) = p8.slots.get(&id) else {
        return err(404, "vm_not_found", "槽位不存在");
    };
    if meta.method == "GET" {
        let job = k.switch_job(&id).map(Value::Object).unwrap_or(Value::Null);
        return json(StatusCode::OK, &ok(job));
    }
    let running = |k: &KernelDeps| {
        k.switch_job(&id)
            .and_then(|j| j.get("status").and_then(Value::as_str).map(str::to_owned))
            .as_deref()
            == Some("running")
    };
    if running(&k) {
        return err(
            409,
            "kernel_switch_in_progress",
            "该槽位正在切换内核，请等待完成",
        );
    }
    let b = match read_body(body, 4096).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let dp = b.get("dataplane").and_then(Value::as_str);
    if !matches!(dp, Some("crag" | "wrap")) {
        return err(400, "invalid_dataplane", "请选择 cli-node 或 CRAG");
    }
    let version = if dp == Some("crag") {
        b.get("crag_kernel_version")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| Value::String("v2".into()))
    } else {
        Value::String(String::new())
    };
    let patch = match k.ops.parse_policy(dp.unwrap_or(""), &version) {
        Ok(p) => p,
        Err(e) => return err(400, "invalid_kernel_policy", &e),
    };
    if super::crag::is_codex(&vm) || p8.slots.is_native_node(&vm) {
        return err(
            400,
            "kernel_switch_unsupported",
            "当前槽位不支持切换 Claude 内核",
        );
    }
    if k.ops.crag_debian13(&vm) && dp != Some("crag") {
        return err(
            400,
            "crag_debian13_crag_only",
            "crag-debian13 槽位仅支持 CRAG 推理数据面，不能切换为 cli-node/wrap",
        );
    }
    if running(&k) {
        return err(
            409,
            "kernel_switch_in_progress",
            "该槽位正在切换内核，请等待完成",
        );
    }
    let caller = KernelCaller {
        bind_subscription: session_admin_same_origin(&state, &auth, &meta),
    };
    let mut job = Map::new();
    job.insert("id".into(), Value::String(k.ops.uuid()));
    job.insert("vm_id".into(), Value::String(id.clone()));
    for (key, v) in &patch {
        job.insert(key.clone(), v.clone());
    }
    job.insert("status".into(), Value::String("running".into()));
    job.insert("started_at".into(), Value::String(k.ops.now_iso()));
    job.insert("finished_at".into(), Value::Null);
    job.insert("error".into(), Value::Null);
    k.switch_jobs.lock().insert(id.clone(), job.clone());
    let kd = k.clone();
    let (vid, p) = (id.clone(), patch.clone());
    tokio::spawn(async move {
        let ops = kd.ops.clone();
        let (v2, p2, c2) = (vid.clone(), p.clone(), caller);
        let outcome = tokio::spawn(async move { ops.kernel_switch(&v2, &p2, c2).await })
            .await
            .unwrap_or_else(|_| SwitchOutcome {
                ok: false,
                code: Some("kernel_switch_failed".into()),
                error: Some("内核切换失败".into()),
                ..SwitchOutcome::default()
            });
        let finished = kd.ops.now_iso();
        let mut jobs = kd.switch_jobs.lock();
        if let Some(j) = jobs.get_mut(&vid) {
            if outcome.ok {
                j.insert("status".into(), Value::String("succeeded".into()));
                if outcome.reclaim_pending {
                    j.insert("reclaim_pending".into(), Value::Bool(true));
                }
                if outcome.deferred_start {
                    j.insert("deferred_start".into(), Value::Bool(true));
                    j.insert(
                        "deferred_reason".into(),
                        outcome
                            .deferred_reason
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                    j.insert(
                        "start_error".into(),
                        outcome
                            .start_error
                            .map(Value::String)
                            .unwrap_or(Value::Null),
                    );
                }
            } else {
                j.insert("status".into(), Value::String("failed".into()));
                j.insert(
                    "error".into(),
                    json!({
                        "code": outcome.code.unwrap_or_else(|| "kernel_switch_failed".into()),
                        "message": vm2_slot::lifecycle::kernel_switch::redact_secrets(
                            outcome.error.as_deref().unwrap_or("内核切换失败"),
                        ),
                    }),
                );
            }
            j.insert("finished_at".into(), Value::String(finished));
        }
    });
    json(status_of(202), &ok(Value::Object(job)))
}

/// `POST /api/panel/vms/:id/wrap-cli/promote` (:8534-8541).
async fn wrap_promote(State(state): State<PanelState>, Path(id): Path<String>) -> Response {
    let (p8, k) = need!(state);
    let Some(vm) = p8.slots.get(&id) else {
        return json(
            status_of(404),
            &json!({ "ok": false, "error": { "message": "vm not found" } }),
        );
    };
    if !k.ops.host_supports(&vm, "wrap_cli") {
        return remote_unsupported();
    }
    let captured = k.ops.capture_wrap_sample(&vm);
    replaced_answer(captured)
}

fn remote_unsupported() -> Response {
    err(
        409,
        "remote_unsupported",
        "集群节点上的虚拟机暂不支持此操作",
    )
}

/// `POST /api/panel/vms/:id/wrap-cli/repair` (:8543-8597).
async fn wrap_repair(
    State(state): State<PanelState>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let (_, k) = need!(state);
    let b = read_body_or_empty(body, 8 * 1024).await;
    let mode = if b.get("mode").and_then(Value::as_str) == Some("traits") {
        "traits"
    } else {
        "keep"
    };
    let (status, out) = k.ops.wrap_repair(&id, mode).await;
    json(status_of(status), &out)
}

/// `GET|POST /api/panel/vms/:id/official-cc-bootstrap` (:8599-8641).
async fn official_cc(
    State(state): State<PanelState>,
    Extension(meta): Extension<RequestMeta>,
    Path(id): Path<String>,
    body: Body,
) -> Response {
    let (p8, k) = need!(state);
    let Some(vm) = p8.slots.get(&id) else {
        return json(
            status_of(404),
            &json!({ "ok": false, "error": { "message": "vm not found" } }),
        );
    };
    if meta.method == "GET" {
        return json(
            StatusCode::OK,
            &ok(json!({ "vm_id": id, "status": k.ops.official_cc_status(&id) })),
        );
    }
    if !k.ops.host_supports(&vm, "official_cc") {
        return remote_unsupported();
    }
    if !k.ops.can_official_cc(&vm) {
        return err(
            400,
            "credential_mode_unsupported",
            "官方初装只支持完整 OAuth",
        );
    }
    let b = match read_body(body, 8 * 1024).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let force = b.get("force") != Some(&Value::Bool(false));
    let scheduled = k.ops.schedule_official_cc(&id, force);
    let mut data = Map::new();
    data.insert("vm_id".into(), Value::String(id.clone()));
    if let Some(o) = scheduled.as_object() {
        for (key, v) in o {
            data.insert(key.clone(), v.clone());
        }
    }
    data.insert("status".into(), k.ops.official_cc_status(&id));
    json(StatusCode::OK, &ok(Value::Object(data)))
}
