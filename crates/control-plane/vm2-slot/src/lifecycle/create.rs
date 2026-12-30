//! `POST /vms/create` (panel-routes.mjs:8870-9627): id allocation and
//! reservation, the new record, the first write, the first exit, seed and the
//! optional start.
//!
//! Allocation (`nextNumericIndex` over live records, historic usage ids, PG
//! rows still queued for deletion and creates in flight; `reserveVmId`)
//! happens under one process-wide lock, so two concurrent creates can never
//! pick the same number (Node relied on its single thread). The reservation
//! is released when the record is written or the create fails before that; a
//! failed first write leaves no record and no exit behind.
//!
//! The record comes from a [`RecordFactory`]. [`BodyFactory`] is the port of
//! the route's record assembly for Claude slots (KVM CRAG and Docker), with the
//! host checks (KVM probe, kernel packages, CRAG placement), the computer
//! identity and the slot-code registry behind [`CreateEnv`]. The Node route's
//! cluster placement (`node_id`, auto placement) is S10 and refused here with
//! the route's own 403/409 codes; Codex/host runtimes are not ported.

use std::collections::BTreeSet;

use crate::identity::custom_spec::{
    ComputerSource, ComputerSpecStore, SourceRequest, SpecError, database_empty, database_supports,
};
use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::kind::{VmKind, is_crag_debian13_kernel, normalize_vm_kind, stamp_vm_kind};
use crate::machine_spec::{
    MachineRandom, normalize_computer_os, normalize_vm_config, resolve_machine_spec,
};
use crate::naming::{is_local_egress_id, is_local_egress_proxy, normalize_os_kernel, os_spec};
use crate::owner::{next_numeric_index, pad_vm};
use crate::util::iso_from_ms;
use crate::vm_file::{Patch, is_valid_vm_id};

use super::{BoxFut, Done, SlotLifecycle, StartOpts, StepError};

/// The record to write and what the rest of the create needs from it.
#[derive(Clone, Debug, Default)]
pub struct BuiltRecord {
    pub record: JsObject,
    /// Guest machine-id for `vms/<id>/machine-id`.
    pub machine_id: Option<String>,
    /// Derived from the body: start right away (`start !== false && …`).
    pub start_now: bool,
    /// `body.auto_allocate_proxy === true || startNow || !!pickedProxyId || require_proxy`.
    pub want_proxy: bool,
    /// `body.require_proxy === true`: fail and roll back instead of leaving an exit-less or
    /// fail-status Codex slot behind.
    pub require_proxy: bool,
    /// The operator picked this exit (`body.proxy_id`, already resolved).
    pub picked_proxy: Option<String>,
    /// CRAG selected: licence-type boot failures leave the slot stopped.
    pub crag_selected: bool,
    /// `preinstallBoth` (seed lays out cli-node and CRAG).
    pub preinstall_both: bool,
    pub bind_subscription: bool,
    /// `body.activate === true`.
    pub activate: bool,
    /// `ensureSlot` display name (explicit name only).
    pub display_name: Option<String>,
    /// Host-runtime Codex slot (`platform: "openai"`, `runtime.type: "host"`).
    pub host_codex: bool,
    /// Explicit geo hint (`body.geo` or `{ timezone, locale }`) for Codex unified identity.
    pub explicit_geo: Option<JsValue>,
    /// `vms/<id>/` did not exist before this create built the computer in it.
    pub fresh_slot_dir: bool,
}

/// Builds the new record (Node create route lines 8893-9337), after the id is reserved.
pub trait RecordFactory: Send + Sync {
    fn build<'a>(
        &'a self,
        id: &'a str,
        index: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>>;

    /// Variant receiving the lifecycle's cluster port so explicit `node_id` placement can
    /// preflight remote nodes (Node `panel-routes.mjs:9184-9221`).
    fn build_with_cluster<'a>(
        &'a self,
        id: &'a str,
        index: u64,
        live: &'a [JsObject],
        cluster: Option<&'a dyn super::ClusterPort>,
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        let _ = cluster;
        self.build(id, index, live)
    }

    /// Undo what [`Self::build`] made on disk outside the record (the computer) when the
    /// record write fails afterwards.
    fn discard(&self, _id: &str, _built: &BuiltRecord) {}

    /// Write the slot's guest machine-id file (after the record).
    fn write_machine_id(&self, path: &str, machine_id: &str) -> std::io::Result<()> {
        crate::protocols::write_guest_machine_id(path, machine_id)
    }
}

/// Create request (the part the route reads before the factory).
#[derive(Clone, Debug, Default)]
pub struct CreateSpec {
    /// `body.id` (sanitised to `[A-Za-z0-9_-]`).
    pub requested_id: Option<String>,
    /// Ids still referenced by usage / billing rows of deleted slots.
    pub historic_ids: Vec<String>,
    /// Kept for callers that build the record themselves (overridden by
    /// [`BuiltRecord`] values when the factory sets them).
    pub start_now: bool,
    pub want_proxy: bool,
    pub owner_user_id: Option<String>,
    pub crag_selected: bool,
    pub bind_subscription: bool,
}

/// Host checks, identity and registry the record assembly needs (vm2d glue).
pub trait CreateEnv: Send + Sync {
    /// `probeLocalKvm({ routing })` → `Err(message)` when KVM is unusable.
    fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>>;
    /// Native Linux CRAG support on the control-plane host.
    fn local_crag_supported(&self) -> bool;
    /// `preflightFreshClaudeKernels(project, vm)` → `Err(code)`.
    fn preflight_kernels(&self, vm: &JsObject) -> Result<(), String>;
    /// `assignComputerFingerprint(project, {id, kernel, timezone, locale, runtime}, {taken})`
    /// → the generated pack (or `Err((code, message))`).
    fn computer_pack(
        &self,
        probe: &JsObject,
        live: &[JsObject],
    ) -> Result<JsObject, (String, String)>;
    /// `slotRegistry.ensureSlot(...)` → `(slot_code, slot_seq)`.
    fn ensure_slot(
        &self,
        id: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)>;
    /// `slotRegistry.ensureSlot({ rawId, provider, displayName, createdAt })` → `(slot_code, slot_seq)`.
    fn ensure_slot_for_provider(
        &self,
        id: &str,
        _provider: &str,
        display_name: Option<&str>,
        created_at: &str,
    ) -> Option<(String, f64)> {
        self.ensure_slot(id, display_name, created_at)
    }
    /// `slotRegistry.syncSlotMetadata({ rawId, provider, displayName })`.
    fn sync_slot_display_name(&self, _id: &str, _provider: &str, _display_name: &str) {}
    /// Give back the registry row [`Self::ensure_slot_for_provider`] activated for a create
    /// that was rolled back (`slotRegistry.markSlotInactive(id, provider)`): the code stays
    /// with the id, and a retry under the same id reactivates it.
    fn release_slot(&self, _id: &str, _provider: &str) {}
    /// `ensureVmSlotMachineProfile(vm, { timezoneHint })` for a new Claude slot that chose a
    /// computer system: its profile is drawn at create time, so the first kernel.json already
    /// carries it. Hosts without the identity half leave the record as it is.
    fn ensure_profile(&self, _vm: &mut JsObject) {}
    /// Proxy row for a picked exit: `Some(true)` usable, `Some(false)` disabled /
    /// dead / blocked / full, `None` missing or not bindable by this owner.
    fn picked_proxy_state(&self, proxy_id: &str, owner: Option<&str>, role: &str) -> Option<bool>;
    /// The machine identity draws.
    fn random(&self) -> &dyn MachineRandom;
    /// The `/specs` store a non-builtin `computer_source` resolves and pins through. `None` =
    /// this host cannot build from user specs (the create is refused, never downgraded).
    fn computer_specs(&self) -> Option<ComputerSpecStore> {
        None
    }
    /// Whether `vms/<id>/` exists (asked before a create builds the computer).
    fn slot_dir_exists(&self, _id: &str) -> bool {
        false
    }
    /// Remove the computer a failed create built for `id`: its fingerprint directory, and the
    /// whole `vms/<id>/` when the create made it (`slot_dir_existed == false`).
    fn discard_computer(&self, _id: &str, _slot_dir_existed: bool) {}
}

/// Removes the computer a create built when the create fails before it returns the record.
struct ComputerGuard<'a> {
    env: Option<&'a dyn CreateEnv>,
    id: String,
    slot_dir_existed: bool,
}

impl Drop for ComputerGuard<'_> {
    fn drop(&mut self) {
        if let Some(env) = self.env {
            env.discard_computer(&self.id, self.slot_dir_existed);
        }
    }
}

/// Who calls (`panelIdentity(req)` + the request flags the route reads).
#[derive(Clone, Debug, Default)]
pub struct Caller {
    /// `admin` / `super` / `user`.
    pub role: String,
    /// Panel user id (tenants).
    pub user_id: Option<String>,
    /// Same-origin admin session or master key with auto-bind (route's `createBindSubscription`).
    pub bind_subscription: bool,
    /// `req[INTEGRATION_TOKEN_ID]` of a delegated integration call.
    pub integration_token_id: Option<String>,
}

/// AFO backend mode (`afoBackendModeStore.getConfig()` when `enabled`): the
/// panel resolves these (`resolveDefaultAnthropicRuntime` probes KVM and the
/// erofs assets) and passes them in; `None` = routing `vm` defaults.
#[derive(Clone, Debug, Default)]
pub struct CreateDefaults {
    pub runtime: Option<String>,
    pub kernel: Option<String>,
}

/// The create body + routing (`POST /vms/create`).
pub struct BodyFactory<'e> {
    pub body: JsObject,
    pub routing: JsValue,
    pub caller: Caller,
    pub env: &'e dyn CreateEnv,
    pub now_ms: i64,
    pub defaults: CreateDefaults,
}

fn bad(status: u16, code: &str, message: &str) -> StepError {
    StepError::new(status, code, message)
}

fn has(o: &JsObject, k: &str) -> bool {
    o.contains_key(k)
}

fn strict_int(v: Option<&JsValue>, min: f64, max: f64) -> bool {
    matches!(v, Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 && *n >= min && *n <= max)
}

/// `normalizeOwnerId(v)`: trimmed string or null.
fn owner_of(v: Option<&JsValue>) -> Option<String> {
    let s = match v {
        Some(v) if v.truthy() => v.to_js_string(),
        _ => return None,
    };
    let t = js_trim(&s).to_string();
    (!t.is_empty()).then_some(t)
}

/// `kernelForIndex(i)` over the general (non CRAG-only) OS list.
pub fn kernel_for_index(i: u64) -> &'static str {
    let pool: Vec<&str> = crate::naming::OS_ORDER
        .iter()
        .copied()
        .filter(|k| !os_spec(k).is_some_and(|s| s.crag_only))
        .collect();
    let n = (i as i64 - 1).rem_euclid(pool.len() as i64) as usize;
    pool[n]
}

const INVALID_COMPUTER_OS: &str = "computer_os 仅支持 linux";
const INVALID_COMPUTER_SOURCE: &str = "computer_source 必须是 builtin、user_db（共享真机数据库，别名 shared_db）、merged_prefer_user 或 custom_spec";

fn spec_error(e: SpecError) -> StepError {
    StepError::new(e.status, e.code, &e.message)
}

fn trimmed_id(v: Option<&JsValue>) -> Option<String> {
    v.and_then(JsValue::as_str)
        .map(|s| js_trim(s).to_string())
        .filter(|s| !s.is_empty())
}

/// `computer_source` + `computer_spec_id` (`custom_spec`) / optional `computer_db_id` (database
/// sources: the shared database, so absent or `shared`) of a create body (absent = builtin).
pub fn parse_source_request(body: &JsObject) -> Result<SourceRequest, StepError> {
    let source = match body.get("computer_source") {
        None | Some(JsValue::Null) => ComputerSource::Builtin,
        Some(JsValue::String(s)) if js_trim(s).is_empty() => ComputerSource::Builtin,
        Some(JsValue::String(s)) => ComputerSource::parse(s)
            .ok_or_else(|| bad(400, "invalid_computer_source", INVALID_COMPUTER_SOURCE))?,
        Some(_) => return Err(bad(400, "invalid_computer_source", INVALID_COMPUTER_SOURCE)),
    };
    let req = SourceRequest {
        source,
        db_id: trimmed_id(body.get("computer_db_id")),
        spec_id: trimmed_id(body.get("computer_spec_id")),
    };
    match source {
        ComputerSource::CustomSpec if req.spec_id.is_none() => Err(bad(
            400,
            "computer_spec_required",
            "所选规格来源需要 computer_spec_id（自定义规格）",
        )),
        _ => Ok(req),
    }
}

/// Removes a slot's pinned spec copy unless the create got as far as the record.
struct PinGuard {
    store: Option<ComputerSpecStore>,
    id: String,
}

impl PinGuard {
    fn disarm(&mut self) {
        self.store = None;
    }
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        if let Some(s) = &self.store {
            s.unpin_slot(&self.id);
        }
    }
}

/// `SLOT_LOCALES`.
pub const SLOT_LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];

/// `standardSeedPolicy({}, { defaultEnabled })`.
pub fn standard_seed_policy(default_enabled: bool) -> JsObject {
    let mut partial = JsObject::new();
    partial.set("telemetry_disabled", !default_enabled);
    super::remove::default_seed_policy(Some(&partial))
}

/// OpenAI/Codex quota defaults (`pool/openai-quota-policy.mjs:10-24`).
fn openai_quota_defaults(routing: &JsValue) -> (f64, f64, f64) {
    let q = routing.get("codex").and_then(|c| c.get("quota"));
    let clamp_int = |key: &str, def: f64, min: f64, max: f64| match q.and_then(|o| o.get(key)) {
        Some(JsValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => n.clamp(min, max),
        _ => def,
    };
    (
        vm2_core::routing::capacity::table(&crate::json_bridge::to_serde(routing))["openai_plus"]["max_concurrency"].as_f64().expect("validated concurrency"),
        clamp_int("max_rpm", 0.0, 0.0, 1e6),
        clamp_int("max_sessions", 0.0, 0.0, 256.0),
    )
}

impl RecordFactory for BodyFactory<'_> {
    fn build<'a>(
        &'a self,
        id: &'a str,
        idx: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        Box::pin(async move { self.assemble(id, idx, live, None).await })
    }

    fn build_with_cluster<'a>(
        &'a self,
        id: &'a str,
        idx: u64,
        live: &'a [JsObject],
        cluster: Option<&'a dyn super::ClusterPort>,
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        Box::pin(async move { self.assemble(id, idx, live, cluster).await })
    }

    fn discard(&self, id: &str, built: &BuiltRecord) {
        self.discard_built(id, built);
    }
}

impl BodyFactory<'_> {
    async fn assemble(
        &self,
        id: &str,
        idx: u64,
        live: &[JsObject],
        cluster: Option<&dyn super::ClusterPort>,
    ) -> Result<BuiltRecord, StepError> {
        let body = &self.body;
        let role = self.caller.role.as_str();
        let now_iso = iso_from_ms(self.now_ms);
        // Tenants: quota is the panel's (P3); never reach here over quota.
        let start_now = body.get("start") != Some(&JsValue::Bool(false))
            && body.get("auto_start") != Some(&JsValue::Bool(false))
            && body.get("status").and_then(JsValue::as_str) != Some("stopped");
        let codex_create = normalize_vm_kind(&JsValue::Object(body.clone())) == VmKind::Codex;
        let vm_cfg = normalize_vm_config(self.routing.get("vm"));
        let default_runtime = self
            .defaults
            .runtime
            .clone()
            .unwrap_or_else(|| vm_cfg.default_runtime.clone());
        let runtime = match body.get("runtime_type") {
            None | Some(JsValue::Null) => {
                if codex_create {
                    "host".to_string()
                } else {
                    default_runtime.clone()
                }
            }
            Some(JsValue::String(s)) if s.is_empty() => {
                if codex_create {
                    "host".to_string()
                } else {
                    default_runtime.clone()
                }
            }
            Some(v) => {
                let k = js_trim(&v.to_js_string()).to_lowercase();
                let allowed = if codex_create {
                    matches!(k.as_str(), "host" | "host-kernel" | "docker" | "kvm")
                } else {
                    matches!(k.as_str(), "docker" | "kvm")
                };
                if !allowed {
                    return Err(bad(
                        400,
                        "invalid_runtime_type",
                        if codex_create {
                            "runtime_type 必须是 host、docker 或 kvm"
                        } else {
                            "runtime_type 必须是 docker 或 kvm"
                        },
                    ));
                }
                if k == "host-kernel" {
                    "host".to_string()
                } else {
                    k
                }
            }
        };
        let host_codex_create = codex_create && runtime == "host";
        let explicit_kernel = normalize_os_kernel(
            &body
                .get("kernel")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        let mut want_kernel: Option<String> = if host_codex_create {
            None
        } else if !explicit_kernel.is_empty() {
            Some(explicit_kernel.clone())
        } else if !codex_create {
            if let Some(k) = self.defaults.kernel.clone().filter(|k| !k.is_empty()) {
                Some(k)
            } else {
                Some(kernel_for_index(idx).to_string())
            }
        } else {
            Some(kernel_for_index(idx).to_string())
        };
        let crag_debian13 = want_kernel.as_deref().is_some_and(is_crag_debian13_kernel);
        if codex_create && (crag_debian13 || is_crag_debian13_kernel(&explicit_kernel)) {
            return Err(bad(
                400,
                "invalid_create_dataplane",
                "crag-debian13 仅支持 Anthropic CRAG 槽位",
            ));
        }
        if has(body, "dataplane")
            && (codex_create
                || !matches!(
                    body.get("dataplane").and_then(JsValue::as_str),
                    Some("wrap" | "crag")
                ))
        {
            return Err(bad(
                400,
                "invalid_create_dataplane",
                "仅 Anthropic 支持选择 cli-node 或 CRAG 推理内核",
            ));
        }
        let dataplane: Option<String> = if codex_create {
            None
        } else if crag_debian13 {
            Some("crag".to_string())
        } else {
            Some(
                body.get("dataplane")
                    .and_then(JsValue::as_str)
                    .unwrap_or("wrap")
                    .to_string(),
            )
        };
        let crag_selected = dataplane.as_deref() == Some("crag");
        let machine = if host_codex_create {
            None
        } else {
            Some(
                resolve_machine_spec(&vm_cfg, body.get("machine"), &runtime, self.env.random())
                    .map_err(|e| bad(400, "invalid_machine", &e.0))?,
            )
        };
        // `computer_os`: 3-OS emulation is retired; only `linux` (or omitted) is accepted
        // on Claude slots (Codex slots ignore `computer_os`).
        if !codex_create {
            match body.get("computer_os") {
                None | Some(JsValue::Null) => {}
                Some(JsValue::String(s)) if js_trim(s).is_empty() => {}
                Some(JsValue::String(s)) => {
                    normalize_computer_os(Some(s))
                        .ok_or_else(|| bad(400, "invalid_computer_os", INVALID_COMPUTER_OS))?;
                }
                Some(_) => return Err(bad(400, "invalid_computer_os", INVALID_COMPUTER_OS)),
            }
        }
        // `computer_source`: builtin (default, unchanged behaviour) or a user spec / database the
        // caller may see.
        let source_req = parse_source_request(body)?;
        let custom = source_req.source != ComputerSource::Builtin;
        let mut source_doc: Option<(ComputerSpecStore, serde_json::Value)> = None;
        if custom {
            if codex_create {
                return Err(bad(
                    400,
                    "computer_source_unsupported",
                    "GPT (Codex) 槽位只使用内置计算机，不支持自定义规格 / 共享真机数据库",
                ));
            }
            let store = self.env.computer_specs().ok_or_else(|| {
                bad(
                    503,
                    "computer_source_unavailable",
                    "本机未启用自定义规格 / 共享真机数据库",
                )
            })?;
            let doc = store.resolve(&source_req).map_err(spec_error)?;
            source_doc = Some((store, doc));
        }
        if source_req.source == ComputerSource::CustomSpec {
            let spec_os = source_doc.as_ref().and_then(|(_, d)| {
                normalize_computer_os(d.get("os").and_then(serde_json::Value::as_str))
            });
            if spec_os != Some("linux") {
                return Err(bad(
                    400,
                    "invalid_computer_os",
                    "仅支持 Linux 自定义规格，已停止支持 macOS / Windows 模拟计算机",
                ));
            }
        }
        let computer_os: Option<(&'static str, &'static str)> =
            (!codex_create).then_some(("linux", "linux"));
        // `user_db` needs templates for Linux; `merged_prefer_user` falls back to the
        // bundled pool and records that (`computer_spec_snapshot.entries = 0`).
        if let (Some((_, doc)), Some((_, target))) = (&source_doc, computer_os) {
            if source_req.source == ComputerSource::UserDb && !database_supports(doc, target) {
                return Err(spec_error(database_empty(target)));
            }
        }
        let requested_node_id = body
            .get("node_id")
            .filter(|v| v.truthy())
            .map(|v| js_trim(&v.to_js_string()).to_string())
            .filter(|s| !s.is_empty());
        let mut node_id: Option<String> = None;
        let mut node_crag_capable = false;
        if let Some(nid) = requested_node_id {
            if role != "admin" {
                return Err(bad(
                    403,
                    "placement_forbidden",
                    "只有管理员可以把虚拟机放到集群节点",
                ));
            }
            if host_codex_create {
                return Err(bad(
                    400,
                    "remote_unsupported",
                    "宿主机模式 Codex 槽位不支持放到集群节点，请改用 docker 运行时",
                ));
            }
            if custom {
                // Node agents build computers with their own kin-computer and no copy of the
                // user's spec; refusing beats a builtin computer the caller did not ask for.
                return Err(bad(
                    400,
                    "remote_unsupported",
                    "集群节点暂不支持自定义规格 / 共享真机数据库，请在本机创建或改用内置真机池",
                ));
            }
            let Some(cluster_port) = cluster else {
                return Err(bad(503, "cluster_unavailable", "集群未初始化"));
            };
            node_crag_capable = cluster_port
                .preflight_create(
                    &nid,
                    codex_create,
                    crag_selected,
                    &runtime,
                    want_kernel.as_deref(),
                )
                .await?;
            node_id = Some(nid);
        }
        let crag_supported = if node_id.is_some() {
            node_crag_capable
        } else {
            self.env.local_crag_supported()
        };
        if crag_selected && !crag_supported {
            return Err(bad(
                409,
                "crag_v2_unsupported_placement",
                "此机器不支持 CRAG，只安装标准内核",
            ));
        }
        let local_arm = node_id.is_none()
            && runtime == "docker"
            && vm2_core::crag_target::process_arch() == "arm64";
        if local_arm
            && crag_selected
            && runtime == "docker"
            && want_kernel.as_deref() == Some("archlinux")
        {
            if !explicit_kernel.is_empty() {
                return Err(bad(
                    409,
                    "crag_v2_unsupported_placement",
                    "Arch Linux 缺少 ARM64 镜像，请选择 Debian 或 Ubuntu",
                ));
            }
            want_kernel = Some("debian-12".into());
        }
        // Pre-dual-arch images may only have wrap. Keep those slots usable.
        let preinstall_both = !codex_create && crag_supported && (!local_arm || crag_selected);
        let mut picked = body
            .get("proxy_id")
            .and_then(JsValue::as_str)
            .map(|s| js_trim(s).to_string())
            .unwrap_or_default();
        if !picked.is_empty() && is_local_egress_id(&picked) {
            // Local egress is per machine: generic id resolves to the target host's row.
            picked = match node_id.as_deref() {
                Some(nid) => crate::naming::local_egress_id_for_node(nid),
                None => crate::naming::LOCAL_EGRESS_ID.to_string(),
            };
        }
        if !picked.is_empty() {
            let owner = if role == "user" {
                owner_of(
                    self.caller
                        .user_id
                        .as_ref()
                        .map(|s| JsValue::from(s.as_str()))
                        .as_ref(),
                )
            } else {
                owner_of(body.get("owner_user_id"))
            };
            match self.env.picked_proxy_state(&picked, owner.as_deref(), role) {
                None => {
                    return Err(bad(
                        404,
                        "proxy_not_found",
                        "所选出口不存在或不能绑到此槽位",
                    ));
                }
                Some(false) => {
                    return Err(bad(409, "proxy_unavailable", "所选出口已失效或已绑满"));
                }
                Some(true) => {}
            }
        }
        if runtime == "kvm" && node_id.is_none() {
            if let Err(e) = self.env.probe_kvm().await {
                return Err(bad(
                    409,
                    "kvm_unavailable",
                    if e.is_empty() {
                        "本机 KVM 不可用"
                    } else {
                        &e
                    },
                ));
            }
        }
        // A custom spec's preset fills what the request leaves out: explicit slot value > spec
        // preset > global default (Codex round 1 P2-4). Builtin slots have no preset.
        let preset = |k: &str| -> Option<String> {
            source_doc
                .as_ref()
                .filter(|_| source_req.source == ComputerSource::CustomSpec)
                .and_then(|(_, doc)| doc.get("preset"))
                .and_then(|p| p.get(k))
                .and_then(serde_json::Value::as_str)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let tz = crate::machine_profile::valid_timezone(
            &body
                .get("timezone")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .or_else(|| preset("timezone"))
                .unwrap_or_default(),
        );
        // A custom-spec create leaves `locale` out when the user did not pick one: the preset,
        // then the global `vm.default_locale` (a builtin create always sends it, as before).
        let fallback_locale = || {
            preset("locale").unwrap_or_else(|| {
                if source_req.source == ComputerSource::CustomSpec {
                    self.routing
                        .get("vm")
                        .and_then(|v| v.get("default_locale"))
                        .and_then(JsValue::as_str)
                        .filter(|l| SLOT_LOCALES.contains(l))
                        .unwrap_or("en_US.UTF-8")
                        .to_string()
                } else {
                    "en_US.UTF-8".into()
                }
            })
        };
        let locale = match body.get("locale") {
            None | Some(JsValue::Null) => fallback_locale(),
            Some(JsValue::String(s)) if s.is_empty() => fallback_locale(),
            Some(v) => v.to_js_string(),
        };
        let preset_theme = preset("theme");
        if !SLOT_LOCALES.contains(&locale.as_str()) {
            return Err(bad(
                400,
                "invalid_locale",
                &format!("语言必须是 {}", SLOT_LOCALES.join("、")),
            ));
        }
        let explicit_name = body
            .get("name")
            .filter(|v| !v.is_null())
            .is_some_and(|v| !js_trim(&v.to_js_string()).is_empty());
        let mut label = pad_vm(idx as f64);
        if explicit_name {
            label =
                crate::slot_code::parse_vm_display_name(body.get("name").unwrap_or(&JsValue::Null))
                    .map_err(|m| bad(400, "invalid_name", m))?;
        }
        let has_conc = has(body, "max_concurrency") || has(body, "maxConcurrency");
        let has_rpm = has(body, "max_rpm") || has(body, "maxRpm") || has(body, "rpm_limit");
        let has_sess = has(body, "max_sessions") || has(body, "maxSessions");
        let raw_conc = if has(body, "max_concurrency") {
            body.get("max_concurrency")
        } else {
            body.get("maxConcurrency")
        };
        let raw_rpm = if has(body, "max_rpm") {
            body.get("max_rpm")
        } else if has(body, "maxRpm") {
            body.get("maxRpm")
        } else {
            body.get("rpm_limit")
        };
        let raw_sess = if has(body, "max_sessions") {
            body.get("max_sessions")
        } else {
            body.get("maxSessions")
        };
        let invalid = |v: Option<&JsValue>, min: f64, max: f64| {
            !matches!(v, Some(JsValue::Null)) && !strict_int(v, min, max)
        };
        // Every check that can refuse the create runs before anything is pinned or built
        // (Codex round 1 P1-4): a refusal leaves no spec copy and no computer behind.
        let schedule_bad = if codex_create {
            (has_conc && invalid(raw_conc, 1.0, 256.0))
                || (has_rpm && invalid(raw_rpm, 0.0, 1e6))
                || (has_sess && invalid(raw_sess, 0.0, 256.0))
        } else {
            (has_conc && invalid(raw_conc, 0.0, 256.0))
                || (has_rpm && invalid(raw_rpm, 0.0, 1e6))
                || has(body, "max_sessions")
        };
        if schedule_bad {
            return Err(bad(
                400,
                "invalid_create_schedule",
                if codex_create {
                    "OpenAI scheduling values must be finite integers in range"
                } else {
                    "Claude scheduling values are invalid or unsupported"
                },
            ));
        }
        if preinstall_both {
            // The kernel preflight reads the slot's id, runtime and placement only.
            let mut probe = JsObject::new();
            probe.set("id", id);
            probe.set("runtime", JsObject::new().with("type", runtime.as_str()));
            if let Some(ref nid) = node_id {
                probe.set("node_id", nid.as_str());
            }
            self.env.preflight_kernels(&probe).map_err(|c| {
                bad(
                    409,
                    if c.is_empty() {
                        "kernel_package_missing"
                    } else {
                        &c
                    },
                    if local_arm && runtime == "docker" && c == "crag_v2_package_missing" {
                        "请在「内核」页选择包含 crag-v2-licensed-arm64.tar.gz 的 CRAG 版本。"
                    } else {
                        "请在「内核」页拉取可信内核包后重试。"
                    },
                )
            })?;
        }
        // Pin the chosen spec / corpus for this slot before its computer is built from it.
        let mut pin_guard = PinGuard {
            store: None,
            id: id.to_string(),
        };
        let mut source_snapshot: Option<JsValue> = None;
        if let (Some((store, doc)), Some((_, target))) = (&source_doc, computer_os) {
            let snap = store
                .pin_for_slot(id, source_req.source, doc, target, &now_iso)
                .map_err(spec_error)?;
            pin_guard.store = Some(ComputerSpecStore::new(store.root()));
            source_snapshot = Some(crate::json_bridge::from_serde(&snap));
        }
        // A computer this create builds is removed again when the create fails afterwards; the
        // slot directory too when this create made it.
        let slot_dir_existed = self.env.slot_dir_exists(id);
        let mut computer_guard = ComputerGuard {
            env: None,
            id: id.to_string(),
            slot_dir_existed,
        };
        let generated: Option<JsObject> = if host_codex_create {
            None
        } else {
            computer_guard.env = Some(self.env);
            let mut probe = JsObject::new();
            probe.set("id", id);
            probe.set("kernel", want_kernel.as_deref().unwrap_or(""));
            probe.set("timezone", tz.as_str());
            probe.set("locale", locale.as_str());
            if let Some(theme) = &preset_theme {
                probe.set("seed_policy", JsObject::new().with("theme", theme.as_str()));
            }
            probe.set("runtime", JsObject::new().with("type", runtime.as_str()));
            if let Some((_, target)) = computer_os {
                probe.set("computer_os", target);
                probe.set("target_computer_os", target);
            }
            if let Some(snap) = &source_snapshot {
                probe.set("computer_source", source_req.source.as_str());
                probe.set("computer_spec_snapshot", snap.clone());
            }
            Some(self.env.computer_pack(&probe, live).map_err(|(c, m)| {
                bad(
                    400,
                    if c.is_empty() {
                        "computer_create_failed"
                    } else {
                        &c
                    },
                    &m,
                )
            })?)
        };
        // The record, key for key in Node's order.
        let mut vm = JsObject::new();
        vm.set("id", id);
        vm.set("name", label.as_str());
        let status = if start_now {
            JsValue::from("running")
        } else {
            body.get("status")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from("stopped"))
        };
        vm.set("status", status);
        vm.set(
            "kernel",
            want_kernel
                .as_deref()
                .map(JsValue::from)
                .unwrap_or(JsValue::Null),
        );
        vm.set(
            "timezone",
            if tz.is_empty() {
                JsValue::Null
            } else {
                JsValue::from(tz.as_str())
            },
        );
        vm.set(
            "timezone_source",
            if tz.is_empty() { "auto" } else { "manual" },
        );
        vm.set(
            "locale",
            generated
                .as_ref()
                .and_then(|g| g.get("locale"))
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(locale.as_str())),
        );
        vm.set(
            "region",
            body.get("region")
                .filter(|v| v.truthy())
                .or_else(|| body.get("zone").filter(|v| v.truthy()))
                .cloned()
                .unwrap_or(JsValue::Null),
        );
        let default_note = if host_codex_create {
            "OpenAI Codex · Host Rust Kernel".to_string()
        } else {
            let k = want_kernel.as_deref().unwrap_or("");
            let pretty = os_spec(k).map(|s| s.pretty).unwrap_or(k);
            format!("{pretty} · Go slot worker")
        };
        vm.set(
            "note",
            body.get("note")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(default_note)),
        );
        vm.set("proxy", JsValue::Null);
        // `Math.max(1, Math.min(100, Number(body.weight ?? 10)))` (NaN stays NaN → null).
        let w = match body.get("weight") {
            None | Some(JsValue::Null) => 10.0,
            v => crate::engine::js_number(v),
        };
        // `Math.max(1, Math.min(100, NaN))` is NaN (written as null); clamp keeps NaN too.
        let weight = w.clamp(1.0, 100.0);
        let mut policy = JsObject::new();
        policy.set("maxConcurrency", 0.0);
        policy.set("concurrencyOverride", false);
        policy.set("maxRpm", 0.0);
        policy.set("rpmOverride", false);
        policy.set("maxSessions", 0.0);
        policy.set("sessionsOverride", false);
        policy.set("weight", weight);
        policy.set("inflight", 0.0);
        vm.set("policy", policy);
        vm.set("claude", JsObject::new());
        if !codex_create {
            vm.set("machine_profile_mode", "linux");
        }
        if let Some(ref g) = generated {
            vm.set(
                "fingerprint",
                super::remove::apply_generated_fingerprint(&JsObject::new(), g),
            );
        }
        vm.set("stats", JsObject::new());
        vm.set("created_at", now_iso.as_str());
        vm.set("updated_at", now_iso.as_str());
        vm.set("slot_generation", super::remove::fresh_slot_generation());
        vm.set("schedulable", false);
        vm.set("schedule_disabled_reason", "no_credential");
        let mut u = JsObject::new();
        u.set("reason", "no_credential");
        u.set("detail", JsValue::Null);
        u.set("at", now_iso.as_str());
        vm.set("unschedulable", u);
        vm.set(
            "proxy_cli_enabled",
            body.get("proxy_cli_enabled") == Some(&JsValue::Bool(true)),
        );
        if !codex_create
            && runtime != "kvm"
            && role == "admin"
            && body.get("desktop") == Some(&JsValue::Bool(true))
        {
            vm.set("desktop", JsObject::new().with("enabled", true));
        }
        vm.set("proxy_required", false);
        let telemetry_default = self
            .routing
            .get("telemetry")
            .and_then(|t| t.get("default_enabled"))
            == Some(&JsValue::Bool(true));
        let mut seed_policy = standard_seed_policy(telemetry_default);
        if let Some(theme) = &preset_theme {
            // Persisted: a reset rebuilds with the spec's theme, not `dark`.
            seed_policy.set("theme", theme.as_str());
        }
        vm.set("seed_policy", seed_policy);
        vm.set("runtime", JsObject::new().with("type", runtime.as_str()));
        if let Some(ref nid) = node_id {
            vm.set("node_id", nid.as_str());
        }
        if let Some(m) = machine {
            vm.set("machine", m);
        }
        if let Some((mode, target)) = computer_os {
            vm.set("computer_os", mode);
            vm.set("target_computer_os", target);
            // The profile follows the computer system from the first boot on.
            self.env.ensure_profile(&mut vm);
        }
        // Builtin records stay exactly as before (no new keys).
        if let Some(snap) = &source_snapshot {
            vm.set("computer_source", source_req.source.as_str());
            match source_req.source {
                ComputerSource::CustomSpec => {
                    vm.set(
                        "computer_spec_id",
                        source_req.spec_id.as_deref().unwrap_or(""),
                    );
                }
                _ => vm.set("computer_db_id", crate::identity::custom_spec::SHARED_DB_ID),
            }
            vm.set("computer_spec_snapshot", snap.clone());
        }
        if role == "user" {
            let o = owner_of(
                self.caller
                    .user_id
                    .as_ref()
                    .map(|s| JsValue::from(s.as_str()))
                    .as_ref(),
            );
            vm.set(
                "owner_user_id",
                o.map(JsValue::from).unwrap_or(JsValue::Null),
            );
            vm.set("origin", "user_created");
        } else {
            let o = owner_of(body.get("owner_user_id"));
            let origin = if o.is_some() {
                "user_created"
            } else {
                "platform"
            };
            vm.set(
                "owner_user_id",
                o.map(JsValue::from).unwrap_or(JsValue::Null),
            );
            vm.set("origin", origin);
        }
        if let Some(t) = &self.caller.integration_token_id {
            vm.set("integration_token_id", t.as_str());
        }
        stamp_vm_kind(&mut vm, &JsValue::Object(body.clone()));
        if let Some(ref dp) = dataplane {
            vm.set("dataplane", dp.as_str());
        }
        if crag_selected {
            vm.set("crag_kernel_version", "v2");
            // Do not publish a running record before the selected CRAG has passed licensing.
            vm.set("status", "stopped");
        }
        if codex_create {
            let (def_conc, def_rpm, def_sess) = openai_quota_defaults(&self.routing);
            let conc_override = has_conc && !matches!(raw_conc, Some(JsValue::Null));
            let rpm_override = has_rpm && !matches!(raw_rpm, Some(JsValue::Null));
            let sess_override = has_sess && !matches!(raw_sess, Some(JsValue::Null));
            if let Some(JsValue::Object(p)) = vm.get_mut("policy") {
                p.set(
                    "maxConcurrency",
                    if conc_override {
                        raw_conc.cloned().unwrap_or(JsValue::Number(def_conc))
                    } else {
                        JsValue::Number(def_conc)
                    },
                );
                p.set("concurrencyOverride", conc_override);
                p.set(
                    "maxRpm",
                    if rpm_override {
                        raw_rpm.cloned().unwrap_or(JsValue::Number(def_rpm))
                    } else {
                        JsValue::Number(def_rpm)
                    },
                );
                p.set("rpmOverride", rpm_override);
                p.set(
                    "maxSessions",
                    if sess_override {
                        raw_sess.cloned().unwrap_or(JsValue::Number(def_sess))
                    } else {
                        JsValue::Number(def_sess)
                    },
                );
                p.set("sessionsOverride", sess_override);
            }
        } else {
            let conc_default = vm2_core::routing::capacity::table(&crate::json_bridge::to_serde(
                &self.routing,
            ))["anthropic_pro"]["max_concurrency"]
                .as_f64()
                .expect("validated concurrency");
            let has_conc = has_conc && !matches!(raw_conc, Some(JsValue::Null));
            let rpm_default = crate::engine::js_number(
                self.routing
                    .get("concurrency")
                    .and_then(|c| c.get("default_max_rpm"))
                    .filter(|v| !v.is_null())
                    .or(Some(&JsValue::Number(0.0))),
            );
            if let Some(JsValue::Object(p)) = vm.get_mut("policy") {
                p.set(
                    "maxConcurrency",
                    if has_conc {
                        raw_conc.cloned().unwrap_or(JsValue::Null)
                    } else {
                        JsValue::Number(conc_default)
                    },
                );
                p.set("concurrencyOverride", has_conc);
                p.set(
                    "maxRpm",
                    if has_rpm {
                        raw_rpm.cloned().unwrap_or(JsValue::Null)
                    } else {
                        JsValue::Number(rpm_default)
                    },
                );
                p.set("rpmOverride", has_rpm);
            }
        }
        let display = explicit_name.then(|| label.clone());
        let create_provider = if codex_create { "openai" } else { "anthropic" };
        if let Some((code, seq)) =
            self.env
                .ensure_slot_for_provider(id, create_provider, display.as_deref(), &now_iso)
        {
            vm.set("slot_code", code.as_str());
            vm.set("slot_seq", seq);
            if codex_create && !explicit_name {
                vm.set("name", code.as_str());
                self.env.sync_slot_display_name(id, create_provider, &code);
            }
        }
        let require_proxy = body.get("require_proxy") == Some(&JsValue::Bool(true));
        let want_proxy = body.get("auto_allocate_proxy") == Some(&JsValue::Bool(true))
            || start_now
            || !picked.is_empty()
            || require_proxy;
        let machine_id = generated
            .as_ref()
            .and_then(|g| g.get("guest_machine_id"))
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        let explicit_geo = if host_codex_create {
            if matches!(body.get("geo"), Some(JsValue::Object(_))) {
                body.get("geo").cloned()
            } else if !tz.is_empty() {
                let mut g = JsObject::new();
                g.set("timezone", tz.as_str());
                g.set("locale", locale.as_str());
                Some(JsValue::Object(g))
            } else {
                None
            }
        } else {
            None
        };
        pin_guard.disarm();
        computer_guard.env = None;
        Ok(BuiltRecord {
            record: vm,
            machine_id,
            start_now,
            want_proxy,
            require_proxy,
            picked_proxy: (!picked.is_empty()).then_some(picked),
            crag_selected,
            preinstall_both,
            bind_subscription: self.caller.bind_subscription,
            activate: body.get("activate") == Some(&JsValue::Bool(true)),
            display_name: display,
            host_codex: host_codex_create,
            explicit_geo,
            fresh_slot_dir: !slot_dir_existed,
        })
    }

    fn discard_built(&self, id: &str, built: &BuiltRecord) {
        if !built.host_codex {
            self.env.discard_computer(id, !built.fresh_slot_dir);
        }
        // Every create activated the id's registry row (`ensure_slot_for_provider`).
        self.env
            .release_slot(id, SlotLifecycle::provider_of(&built.record));
    }
}

/// Rolls a create back once its record is built, until it is handed to the slot's queue job:
/// on an error ([`Self::run`]) and when the create future is dropped at any await (`Drop`). No
/// record, no PG row, no computer, no pinned copy, no exit, no active registry row is left, and
/// the id is free again afterwards.
struct CreateUndo<'a> {
    lc: std::sync::Arc<SlotLifecycle>,
    factory: &'a dyn RecordFactory,
    built: &'a BuiltRecord,
    reservation: Reservation<'a>,
    /// `vms/<id>.json` may exist (this create holds the slot's queue, so it is its own).
    wrote: bool,
    /// The PG row may exist.
    mirrored: bool,
    armed: bool,
}

impl CreateUndo<'_> {
    /// Everything but the PG row (synchronous, so `Drop` can run it).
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

    /// The rollback of a step that failed.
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

    /// The record and the machine-id are written: the queue job owns the slot from here.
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
        // The PG delete is async: it runs on the runtime, and the id stays reserved until it
        // is done, so a retry under the same id cannot have its fresh row deleted.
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

/// Releases a reservation on drop.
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
    /// Pick the id: `body.id` or `vm-<pad(nextNumericIndex)>`; reserve it.
    pub fn allocate_id(&self, spec: &CreateSpec) -> Result<(String, u64), StepError> {
        let pending = self.deps.mirror.pending_deletes();
        let mut reserved = self.reserved.lock().expect("reserved lock");
        let mut seen: Vec<JsValue> = Vec::new();
        for f in crate::vm_file::list_vm_record_files(&self.deps.store.vms_dir()) {
            let stem = f.trim_end_matches(".json");
            if let Some(vm) = self.read(stem) {
                // A file whose content id differs still occupies its own name (S6-11).
                if vm.get("id").map(JsValue::to_js_string).as_deref() != Some(stem) {
                    let mut o = JsObject::new();
                    o.set("id", stem);
                    seen.push(JsValue::Object(o));
                }
                seen.push(JsValue::Object(vm));
            }
        }
        // Deleted slots whose PG row is still queued for deletion keep their id
        // out of circulation, like the usage-history ids.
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
        // Checked and taken under the same lock: no two creates get one id.
        reserved.insert(id.clone());
        Ok((id, idx))
    }

    fn live_records(&self) -> Vec<JsObject> {
        crate::vm_file::scan_vm_records(&self.deps.store.vms_dir())
            .0
            .into_iter()
            .map(|(_, v)| v)
            .collect()
    }

    /// Create a slot. Runs on the new id's serial queue after allocation.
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
        // The whole create runs on the slot's queue (Codex round 3 P1-4, round 4 P2-1): the
        // job is queued first and holds the queue while this future builds the record (the
        // computer, the pinned spec copy, the slot-code registry row), writes it and the
        // machine-id, then runs the steps after them. A queue that refuses the job (an
        // exclusive job owns the id), or a caller that goes away while it waits, refuses the
        // create before anything is built: nothing is left to clean up. `build_with_cluster`
        // never submits to this slot's queue itself (no deadlock).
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
                    // A dropped sender: the writes failed and were rolled back; the queue moves on.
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
        // A build that fails (or is cancelled) undoes its own steps (`PinGuard`,
        // `ComputerGuard`); dropping `go_tx` lets the queued job end.
        let live = self.live_records();
        let built = factory
            .build_with_cluster(&id, idx, &live, self.deps.cluster.as_deref())
            .await?;
        // From here every failure, and the caller dropping this future at any await, rolls the
        // create back (round 4 P2-1): no record (nor its PG row), no computer, no exit, no
        // pinned spec copy, no active registry row; the id is free again. Disarmed only when
        // the record and the machine-id are written, right before the hand-over.
        let mut undo = CreateUndo {
            lc: self.clone(),
            factory,
            built: &built,
            reservation,
            wrote: false,
            mirrored: false,
            armed: true,
        };
        // `write` stores the record, then mirrors it: either may be done when it is cancelled.
        undo.wrote = true;
        undo.mirrored = true;
        if let Err(e) = self.write(&id, &built.record).await {
            // The record write failed before the mirror was reached.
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
        // `create_after_write` answers 200 with `start_error` when only the boot failed.
        let _ = go_tx.send(merge_spec(&spec, &built));
        match job.await {
            Ok(Ok(Some(r))) => r,
            Ok(Ok(None)) => Err(slot_job_failed(&"slot job ended before the create")),
            Ok(Err(e)) => Err(slot_job_failed(&e)),
            Err(e) => Err(slot_job_failed(&e)),
        }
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
                // Node `bindVmProxy` (patchVmRecord): stamp and mirror the record the exit rewrote.
                Ok(Some(_)) => {
                    self.patch(id, |_| Patch::Mutated).await;
                }
                Ok(None) => {}
                // Node: a failed auto-allocation is silent; a failed pick reports its error.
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
            } else if crate::kind::is_codex_vm(&JsValue::Object(cur_vm.clone()))
                && !is_local_egress_proxy(cur_vm.get("proxy"))
            {
                let row = crate::exit::bound_proxy_id(&JsValue::Object(cur_vm.clone()))
                    .and_then(|pid| self.deps.exit.proxy_row(&pid));
                let row_status = row
                    .as_ref()
                    .and_then(|r| r.get("status"))
                    .and_then(JsValue::as_str);
                let vm_status = cur_vm
                    .get("proxy")
                    .and_then(|p| p.get("status"))
                    .and_then(JsValue::as_str);
                if matches!(row_status.or(vm_status), Some("fail" | "dead")) {
                    reject = Some(StepError::new(
                        409,
                        "proxy_unavailable",
                        "所选代理探测失败，暂不可用于导入凭证，请更换代理或重新探测",
                    ));
                }
            }
            if let Some(err) = reject {
                self.deps.exit.release_create(id);
                let _ = std::fs::remove_file(self.deps.store.record_path(id));
                let _ = self.deps.mirror.delete(id).await;
                self.deps
                    .scheduler
                    .mark_slot_inactive(id, Self::provider_of(&cur_vm));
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
                return Err(StepError::new(
                    500,
                    "codex_dir_init_failed",
                    &format!("初始化 Codex 槽位运行目录失败: {e}"),
                ));
            }
            // `resolveProxyGeoAndIp(proxyPool, allocated?.id || pickedProxyId, preboundProxy)`
            // (panel-routes.mjs:9512): the bound exit's pool row has the geo and exit IP the
            // identity's network section is drawn from; `vm.proxy` has neither.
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
                            self.deps.exit.release_create(id);
                            let _ = std::fs::remove_file(self.deps.store.record_path(id));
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
                    self.deps.exit.release_create(id);
                    let _ = std::fs::remove_file(self.deps.store.record_path(id));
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
            // `setActiveVm` (vms/active.json, mirrored to settings.active_vm) + the panel's reload.
            // P1-5 (N1) + P2-2 (N3): Serialize through the shared `active.json` pointer lock and
            // record any activation failure SEPARATELY from `start_error` so the requested slot
            // boot is NEVER skipped and saved `status` accurately reflects boot outcome!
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

/// What the steps after the first write need.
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

#[cfg(test)]
pub(crate) mod codex_lifecycle_tests {
    use super::*;
    use crate::env::SlotEnv;
    use crate::exit_control::{BootKind, ControlError, ExitAudit};
    use crate::lifecycle::{
        Boot, CredentialPort, Deps, Destroy, Diagnosis, ExitPort, Halt, LifecycleSink, PanelPort,
        Reloaded, ResetMode, SchedulerPort, SlotCmd, SlotRuntime, StartBy, VmPgMirror,
        WatchdogPort, remove::IdentitySource,
    };
    use crate::machine_spec::SystemRandom;
    use crate::trash::SlotTrash;
    use crate::util::SystemClock;
    use crate::vm_file::VmStore;
    use std::sync::{Arc, Mutex};

    struct TestCreateEnv {
        providers: Mutex<Vec<String>>,
        probes: Mutex<Vec<JsObject>>,
        specs_root: Option<std::path::PathBuf>,
    }
    impl TestCreateEnv {
        fn new() -> Self {
            Self {
                providers: Mutex::new(Vec::new()),
                probes: Mutex::new(Vec::new()),
                specs_root: None,
            }
        }
    }
    impl CreateEnv for TestCreateEnv {
        fn probe_kvm<'a>(&'a self) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn local_crag_supported(&self) -> bool {
            false
        }
        fn preflight_kernels(&self, _vm: &JsObject) -> Result<(), String> {
            Ok(())
        }
        fn computer_pack(
            &self,
            probe: &JsObject,
            _live: &[JsObject],
        ) -> Result<JsObject, (String, String)> {
            self.probes.lock().unwrap().push(probe.clone());
            let mut o = JsObject::new();
            o.set("hostname", "codex-box");
            o.set("guest_machine_id", "0123456789abcdef0123456789abcdef");
            o.set("device_id", "dev-01");
            o.set("locale", "en_US.UTF-8");
            Ok(o)
        }
        fn ensure_slot(
            &self,
            id: &str,
            display_name: Option<&str>,
            created_at: &str,
        ) -> Option<(String, f64)> {
            self.ensure_slot_for_provider(id, "anthropic", display_name, created_at)
        }
        fn ensure_slot_for_provider(
            &self,
            _id: &str,
            provider: &str,
            _display_name: Option<&str>,
            _created_at: &str,
        ) -> Option<(String, f64)> {
            let mut list = self.providers.lock().unwrap();
            list.push(provider.to_string());
            let seq = list.iter().filter(|p| p.as_str() == provider).count() as f64;
            let prefix = if provider == "openai" { "c" } else { "a" };
            Some((format!("vm-{prefix}-{:02}", seq as u64), seq))
        }
        fn picked_proxy_state(
            &self,
            proxy_id: &str,
            _owner: Option<&str>,
            _role: &str,
        ) -> Option<bool> {
            Some(proxy_id == "px-ok" || crate::naming::is_local_egress_id(proxy_id))
        }
        fn random(&self) -> &dyn MachineRandom {
            &SystemRandom
        }
        fn computer_specs(&self) -> Option<ComputerSpecStore> {
            self.specs_root.as_ref().map(ComputerSpecStore::new)
        }
    }

    pub(crate) struct StubRuntime {
        pub(crate) ops: Mutex<Vec<String>>,
        /// `seed_fresh_home` fails (a reset step after the record write).
        pub(crate) fail_seed: std::sync::atomic::AtomicBool,
        /// `start_ready` fails (a reset's boot after the rebuild).
        pub(crate) fail_start: std::sync::atomic::AtomicBool,
        /// With `fail_start`: this record path becomes a directory, so writing the old record
        /// back fails (no chmod: tests may run as root).
        pub(crate) break_record_on_start: Mutex<Option<String>>,
    }
    impl StubRuntime {
        pub(crate) fn new() -> Self {
            Self {
                ops: Mutex::new(Vec::new()),
                fail_seed: std::sync::atomic::AtomicBool::new(false),
                fail_start: std::sync::atomic::AtomicBool::new(false),
                break_record_on_start: Mutex::new(None),
            }
        }
    }
    impl SlotRuntime for StubRuntime {
        fn start_ready<'a>(&'a self, vm: &'a JsObject, _opts: StartOpts) -> BoxFut<'a, Boot> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("start:{id}"));
            let mut rt = JsObject::new();
            rt.set("type", "host");
            rt.set("stopped", false);
            let fail = self.fail_start.load(std::sync::atomic::Ordering::SeqCst);
            if fail {
                if let Some(path) = self.break_record_on_start.lock().unwrap().as_deref() {
                    let _ = std::fs::remove_file(path);
                    std::fs::create_dir_all(path).unwrap();
                }
            }
            Box::pin(async move {
                if fail {
                    return Boot {
                        ok: false,
                        code: Some("runtime_start_failed".into()),
                        error: Some("boom".into()),
                        ..Boot::default()
                    };
                }
                Boot {
                    ok: true,
                    runtime: Some(rt),
                    ..Boot::default()
                }
            })
        }
        fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Halt> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("stop:{id}"));
            let mut rt = JsObject::new();
            rt.set("type", "host");
            rt.set("stopped", true);
            Box::pin(async move {
                Halt {
                    ok: true,
                    action: "stopped".into(),
                    runtime: Some(rt),
                    ..Halt::default()
                }
            })
        }
        fn reload<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Reloaded> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("reload:{id}"));
            Box::pin(async move {
                Reloaded {
                    ok: true,
                    action: "reloaded".into(),
                    ..Reloaded::default()
                }
            })
        }
        fn destroy<'a>(&'a self, vm: &'a JsObject, _reclaim: bool) -> BoxFut<'a, Destroy> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("destroy:{id}"));
            Box::pin(async move {
                Destroy {
                    ok: true,
                    action: "absent".into(),
                    ..Destroy::default()
                }
            })
        }
        fn diagnose<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Diagnosis> {
            Box::pin(async {
                Diagnosis {
                    ok: true,
                    ..Diagnosis::default()
                }
            })
        }
        fn seed_fresh_home<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            let id = vm.get("id").map(JsValue::to_js_string).unwrap_or_default();
            self.ops.lock().unwrap().push(format!("seed:{id}"));
            let fail = self.fail_seed.load(std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err(StepError::new(500, "seed_failed", "seed failed"))
                } else {
                    Ok(())
                }
            })
        }
        fn check_crag_license(&self, _vm: &JsObject) -> Result<(), StepError> {
            Ok(())
        }
        fn fill_timezone<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, ()> {
            Box::pin(async {})
        }
        fn wait_drained<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub(crate) struct StubExit {
        pub(crate) store: Arc<VmStore>,
    }
    impl ExitPort for StubExit {
        fn boot(
            &self,
            _vm_id: &str,
            _kind: BootKind,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            Ok(None)
        }
        fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
            Ok(())
        }
        fn create_exit(
            &self,
            vm_id: &str,
            _owner: Option<&str>,
        ) -> Result<Option<ExitAudit>, ControlError> {
            self.create_bind(vm_id, "px-ok")
        }
        fn create_bind(
            &self,
            vm_id: &str,
            proxy_id: &str,
        ) -> Result<Option<ExitAudit>, ControlError> {
            let pid = proxy_id.to_string();
            if let Ok(Some(mut r)) = self.store.read(vm_id) {
                let mut p = JsObject::new();
                p.set("id", pid.as_str());
                if pid == crate::naming::LOCAL_EGRESS_ID {
                    p.set("kind", "local");
                    p.set("direct", true);
                } else {
                    p.set("url", "socks5://127.0.0.1:1080");
                }
                r.set("proxy", p);
                let _ = self.store.write_exit(vm_id, &r);
            }
            Ok(Some(ExitAudit {
                vm_id: vm_id.into(),
                kind: "create",
                from: None,
                to: Some(proxy_id.into()),
                exit_changed: true,
                actor: "test".into(),
                at_ms: 0,
                detail: String::new(),
            }))
        }
        fn slot_deleted(&self, _vm_id: &str) {}
        fn release_create(&self, _vm_id: &str) {}
        fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
            // The pool row has the exit's geo columns; the record's `vm.proxy` has none.
            (proxy_id == "px-ok").then(|| {
                let mut r = JsObject::new();
                r.set("id", "px-ok");
                r.set("host", "127.0.0.1");
                r.set("geo_ip", "203.0.113.7");
                r.set("geo_timezone", "Asia/Tokyo");
                r
            })
        }
    }

    pub(crate) struct NoopMirror;
    impl VmPgMirror for NoopMirror {
        fn upsert<'a>(&'a self, _vm: &'a JsObject) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _vm_id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub(crate) struct NoopEvents;
    impl LifecycleSink for NoopEvents {
        fn record_event(&self, _event: JsObject) {}
        fn credential_state_change(&self, _event: JsObject) {}
        fn credential_ended(&self, _event: JsObject) {}
    }

    pub(crate) struct RecordingScheduler {
        pub(crate) sticky_deleted: Mutex<Vec<(String, String)>>,
        pub(crate) inactive: Mutex<Vec<(String, String)>>,
    }
    impl SchedulerPort for RecordingScheduler {
        fn unrest_node(&self, _node_key: &str) {}
        fn notify_capacity(&self, _key: &str) {}
        fn delete_sticky(&self, node_type: &str, node_id: &str) {
            self.sticky_deleted
                .lock()
                .unwrap()
                .push((node_type.into(), node_id.into()));
        }
        fn mark_slot_inactive(&self, vm_id: &str, provider: &str) {
            self.inactive
                .lock()
                .unwrap()
                .push((vm_id.into(), provider.into()));
        }
        fn reset_session_state(
            &self,
            _vm_id: &str,
            _account_id: Option<&str>,
            _epoch: Option<f64>,
        ) {
        }
    }

    pub(crate) struct NoopWatchdog;
    impl WatchdogPort for NoopWatchdog {
        fn hold(&self, _vm_id: &str, _tag: &str) {}
        fn release(&self, _vm_id: &str, _tag: &str) {}
        fn reset(&self, _vm_id: &str) -> bool {
            false
        }
        fn release_install_hold(&self, _vm_id: &str) {}
    }

    pub(crate) struct StubCreds;
    impl CredentialPort for StubCreds {
        fn has_schedulable_credential(&self, vm: &JsObject) -> bool {
            vm.get("codex")
                .and_then(|c| c.get("has_access"))
                .is_some_and(JsValue::truthy)
        }
        fn invalidate_live_cache(&self) {}
    }

    pub(crate) struct NoopPanel;
    impl PanelPort for NoopPanel {
        fn supplier_tag_remove(&self, _vm_id: &str) {}
        fn test_schedule_remove(&self, _vm_id: &str) {}
        fn active_cleared(&self) {}
    }

    /// The `(proxy_geo.timezone, proxy_ip)` each Codex identity creation received.
    static CODEX_IDENTITY_NET: Mutex<Vec<(Option<String>, Option<String>)>> =
        Mutex::new(Vec::new());

    struct StubIdentity;
    impl IdentitySource for StubIdentity {
        fn ensure_codex_identity(
            &self,
            _id: &str,
            _vm: &JsObject,
            _explicit_geo: Option<&JsValue>,
            proxy_geo: Option<&JsValue>,
            proxy_ip: Option<&str>,
        ) -> Result<Option<JsObject>, StepError> {
            let tz = proxy_geo
                .and_then(|g| g.get("timezone"))
                .and_then(JsValue::as_str)
                .map(str::to_owned);
            CODEX_IDENTITY_NET
                .lock()
                .unwrap()
                .push((tz, proxy_ip.map(str::to_owned)));
            Ok(None)
        }
        fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
            Ok(JsObject::new())
        }
        fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
            JsObject::new()
        }
        fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
            fp.clone()
        }
        fn rotate_machine_profile(
            &self,
            _prev: &JsObject,
            _nonce: &str,
            _tz: &JsValue,
            _loc: Option<&JsValue>,
        ) -> JsObject {
            JsObject::new()
        }
        fn nonce_hex(&self) -> String {
            "0123456789abcdef".into()
        }
    }

    fn make_lifecycle(
        root: &std::path::Path,
    ) -> (
        Arc<SlotLifecycle>,
        Arc<StubRuntime>,
        Arc<RecordingScheduler>,
    ) {
        let clock = Arc::new(SystemClock);
        let root_str = root.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let runtime = Arc::new(StubRuntime::new());
        let sched = Arc::new(RecordingScheduler {
            sticky_deleted: Mutex::new(Vec::new()),
            inactive: Mutex::new(Vec::new()),
        });
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash,
            runtime: runtime.clone(),
            exit: Arc::new(StubExit { store }),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEvents),
            scheduler: sched.clone(),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(StubIdentity),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });
        (lc, runtime, sched)
    }

    /// `computer_os`: Claude slots record the chosen system and the concrete computer the
    /// probe builds; `auto` resolves through the slot's 3-OS draw; bad values are a 400;
    /// Codex slots ignore it.
    #[tokio::test]
    async fn claude_create_records_the_computer_system() {
        let env = TestCreateEnv::new();
        let build = |body: JsObject, routing: JsValue| {
            let env = &env;
            async move {
                let f = BodyFactory {
                    body,
                    routing,
                    caller: Caller {
                        role: "admin".into(),
                        ..Default::default()
                    },
                    env,
                    now_ms: 1_700_000_000_000,
                    defaults: CreateDefaults::default(),
                };
                f.build("vm-a-07", 7, &[]).await
            }
        };
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);
        let no_routing = JsValue::Object(JsObject::new());

        let zone = JsObject::new().with("zone", "eu");
        let built = build(zone.clone(), no_routing.clone()).await.unwrap();
        assert_eq!(s(&built.record, "region").as_deref(), Some("eu"));
        let built = build(zone.with("region", "us"), no_routing.clone())
            .await
            .unwrap();
        assert_eq!(s(&built.record, "region").as_deref(), Some("us"));

        // Default (`routing.vm.default_computer_os` unset) is Linux.
        let built = build(JsObject::new(), no_routing.clone()).await.unwrap();
        assert_eq!(s(&built.record, "computer_os").as_deref(), Some("linux"));
        assert_eq!(
            s(&built.record, "target_computer_os").as_deref(),
            Some("linux")
        );
        assert_eq!(
            s(&built.record, "machine_profile_mode").as_deref(),
            Some("linux")
        );
        let probe = env.probes.lock().unwrap().last().cloned().unwrap();
        assert_eq!(s(&probe, "target_computer_os").as_deref(), Some("linux"));

        // Legacy persisted routing defaults (`win32`, `macos`, `auto`) coerce transparently to Linux.
        let routing = JsValue::Object(
            JsObject::new().with("vm", JsObject::new().with("default_computer_os", "win32")),
        );
        let built = build(JsObject::new(), routing.clone()).await.unwrap();
        assert_eq!(s(&built.record, "computer_os").as_deref(), Some("linux"));
        assert_eq!(
            s(&built.record, "target_computer_os").as_deref(),
            Some("linux")
        );
        let body = JsObject::new().with("computer_os", "Linux");
        let built = build(body, routing).await.unwrap();
        assert_eq!(s(&built.record, "computer_os").as_deref(), Some("linux"));
        assert_eq!(
            s(&built.record, "target_computer_os").as_deref(),
            Some("linux")
        );

        // Non-linux explicit computer_os values are rejected on new VM creation.
        for bad in [
            JsValue::from("macos"),
            JsValue::from("windows"),
            JsValue::from("auto"),
            JsValue::from("solaris"),
            JsValue::Number(1.0),
        ] {
            let body = JsObject::new().with("computer_os", bad);
            let err = build(body, no_routing.clone()).await.unwrap_err();
            assert_eq!(
                (err.status, err.code.as_str()),
                (400, "invalid_computer_os")
            );
        }

        // Codex slots keep their Linux computer and never record a system choice.
        let body = JsObject::new()
            .with("platform", "openai")
            .with("runtime_type", "docker")
            .with("computer_os", "macos");
        let built = build(body, no_routing).await.unwrap();
        assert!(built.record.get("computer_os").is_none());
        assert!(built.record.get("target_computer_os").is_none());
        let probe = env.probes.lock().unwrap().last().cloned().unwrap();
        assert!(probe.get("target_computer_os").is_none());
    }

    #[tokio::test]
    async fn lifecycle_policy_runs_inside_slot_queue() {
        use crate::lifecycle::{LifecyclePolicy, SlotCmd};
        struct Deny;
        impl LifecyclePolicy for Deny {
            fn check(&self, _: &JsObject, _: &SlotCmd) -> Result<(), StepError> {
                Err(StepError::new(409, "locked", "locked"))
            }
        }
        let root =
            std::env::temp_dir().join(format!("vm2-slot-hook-{}", super::super::power::uuid_v4()));
        std::fs::create_dir_all(root.join("vms")).unwrap();
        let (lc, _, _) = make_lifecycle(&root);
        lc.write(
            "vm-a-01",
            &JsObject::new()
                .with("id", "vm-a-01")
                .with("status", "stopped"),
        )
        .await
        .unwrap();
        assert!(lc.policy.get().is_none());
        assert!(lc.policy.set(Arc::new(Deny)).is_ok());
        let err = lc.execute("vm-a-01", SlotCmd::Reload).await.unwrap_err();
        assert_eq!(err.code, "locked");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn codex_host_slot_full_lifecycle_and_validation() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-codex-lc-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let (lc, rt, sched) = make_lifecycle(&tmp);
        let env = TestCreateEnv::new();

        // 1. Validation: Codex rejects dataplane, crag-debian13, and bad OpenAI schedule bounds.
        let mut bad_dp = JsObject::new();
        bad_dp.set("platform", "openai");
        bad_dp.set("dataplane", "crag");
        let f = BodyFactory {
            body: bad_dp,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err = lc.create(CreateSpec::default(), &f).await.unwrap_err();
        assert_eq!(err.code, "invalid_create_dataplane");

        let mut bad_sched = JsObject::new();
        bad_sched.set("platform", "openai");
        bad_sched.set("max_concurrency", 0.0);
        let f = BodyFactory {
            body: bad_sched,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err = lc.create(CreateSpec::default(), &f).await.unwrap_err();
        assert_eq!(err.code, "invalid_create_schedule");

        // 2. Create standard host Codex slot (defaults to runtime_type="host", kernel=null, vm-c-01).
        let mut body = JsObject::new();
        body.set("platform", "openai");
        body.set("max_concurrency", 4.0);
        body.set("max_sessions", 8.0);
        body.set("proxy_id", "px-ok");
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let done = lc
            .create(CreateSpec::default(), &f)
            .await
            .expect("create codex slot");
        let vm = done.vm.expect("vm record");
        let id = vm.get("id").unwrap().to_js_string();
        assert_eq!(vm.get("platform").and_then(JsValue::as_str), Some("openai"));
        assert_eq!(vm.get("family").and_then(JsValue::as_str), Some("codex"));
        assert_eq!(vm.get("codex_kernel"), Some(&JsValue::Bool(true)));
        assert_eq!(
            vm.get("runtime")
                .and_then(|r| r.get("type"))
                .and_then(JsValue::as_str),
            Some("host")
        );
        assert_eq!(vm.get("kernel"), Some(&JsValue::Null));
        assert_eq!(
            vm.get("slot_code").and_then(JsValue::as_str),
            Some("vm-c-01")
        );
        assert_eq!(vm.get("name").and_then(JsValue::as_str), Some("vm-c-01"));
        assert_eq!(vm.get("status").and_then(JsValue::as_str), Some("running"));
        assert!(vm.get("claude").is_none());
        assert!(vm.get("machine").is_none());
        assert_eq!(
            vm.get("policy").and_then(|p| p.get("maxConcurrency")),
            Some(&JsValue::Number(4.0))
        );
        assert_eq!(
            vm.get("policy").and_then(|p| p.get("maxSessions")),
            Some(&JsValue::Number(8.0))
        );
        let inst_id = vm
            .get("codex")
            .and_then(|c| c.get("installation_id"))
            .and_then(JsValue::as_str)
            .expect("installation_id");
        assert_eq!(vm.get("device_id").and_then(JsValue::as_str), Some(inst_id));
        let inst_file = tmp
            .join("vms")
            .join(&id)
            .join("run")
            .join("codex-installation-id");
        assert_eq!(std::fs::read_to_string(&inst_file).unwrap().trim(), inst_id);
        // The identity's network section is drawn from the bound exit's pool row
        // (`resolveProxyGeoAndIp`), not from `vm.proxy` (which carries no geo).
        assert!(
            CODEX_IDENTITY_NET
                .lock()
                .unwrap()
                .contains(&(Some("Asia/Tokyo".into()), Some("203.0.113.7".into()))),
            "codex identity got {:?}",
            CODEX_IDENTITY_NET.lock().unwrap()
        );
        // Host Codex skips Claude seed_fresh_home_with, and ran start_ready.
        let ops = rt.ops.lock().unwrap().clone();
        assert!(ops.contains(&format!("start:{id}")));
        assert!(!ops.iter().any(|o| o.starts_with("seed:")));

        // 3. Stop -> Start -> Reload -> Reset (keep & traits) -> Delete without CodexUnsupported.
        let stopped = lc
            .execute(
                &id,
                SlotCmd::Stop {
                    actor: "admin".into(),
                },
            )
            .await
            .expect("stop codex");
        assert_eq!(
            stopped.vm.unwrap().get("status").and_then(JsValue::as_str),
            Some("stopped")
        );
        let started = lc
            .execute(
                &id,
                SlotCmd::Start {
                    by: StartBy::Start,
                    bind_subscription: false,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("start codex");
        assert_eq!(
            started.vm.unwrap().get("status").and_then(JsValue::as_str),
            Some("running")
        );
        lc.execute(&id, SlotCmd::Reload)
            .await
            .expect("reload codex");

        // Write a codex-credentials.json and verify keep reset preserves it while traits clears it.
        let cred_path = tmp.join("vms").join(&id).join("codex-credentials.json");
        std::fs::write(&cred_path, r#"{"accounts":[{"access_token":"at-keep"}]}"#).unwrap();
        // A ChatGPT sign-in follows the same rule, file and metadata together.
        let siwc_path = tmp.join("vms").join(&id).join(crate::siwc::CREDENTIAL_FILE);
        std::fs::write(&siwc_path, r#"{"refresh_token":"rt-keep"}"#).unwrap();
        lc.deps
            .store
            .patch(&id, |r| {
                let mut codex = r
                    .get("codex")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                codex.set("siwc", JsObject::new().with("subject", "user-keep"));
                r.set("codex", codex);
                Patch::Mutated
            })
            .unwrap();
        let siwc_subject = || {
            let vm = lc.deps.store.read(&id).unwrap().unwrap();
            let subject = vm.get("codex")?.get("siwc")?.get("subject")?.as_str()?;
            Some(subject.to_owned())
        };
        let _ = lc
            .execute(
                &id,
                SlotCmd::Reset {
                    mode: ResetMode::Keep,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("reset keep codex");
        assert!(
            cred_path.exists(),
            "keep reset must preserve codex-credentials.json"
        );
        assert_eq!(
            std::fs::read_to_string(&siwc_path).unwrap(),
            r#"{"refresh_token":"rt-keep"}"#
        );
        assert_eq!(siwc_subject().as_deref(), Some("user-keep"));
        let kept = lc.deps.store.read(&id).unwrap().unwrap();
        assert_eq!(
            kept.get("unschedulable")
                .and_then(|u| u.get("reason"))
                .and_then(JsValue::as_str),
            Some("no_credential")
        );

        let _ = lc
            .execute(
                &id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("reset traits codex");
        assert!(
            !cred_path.exists(),
            "traits reset must wipe codex-credentials.json"
        );
        assert!(!siwc_path.exists());
        assert_eq!(siwc_subject(), None);
        assert!(
            sched
                .sticky_deleted
                .lock()
                .unwrap()
                .contains(&("codex_vm".into(), id.clone()))
        );

        let deleted = lc
            .execute(
                &id,
                SlotCmd::Delete {
                    force: false,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("delete codex");
        assert_eq!(deleted.status, 200);
        assert!(!lc.deps.store.exists(&id));
        assert!(
            sched
                .inactive
                .lock()
                .unwrap()
                .contains(&(id.clone(), "openai".into()))
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn codex_docker_spec_and_recreate_stale_detection() {
        let mut vm = JsObject::new();
        vm.set("id", "vm-09");
        vm.set("platform", "openai");
        vm.set("family", "codex");
        vm.set("codex_kernel", true);
        vm.set("kernel", "ubuntu-24.04");
        vm.set("runtime", JsObject::new().with("type", "docker"));
        let vm_val = JsValue::Object(vm);
        let env = SlotEnv::empty();
        let routing = JsValue::Object(JsObject::new());

        assert_eq!(
            crate::spec::slot_container_command(&vm_val, &routing, false, &env),
            vec!["sleep".to_string(), "infinity".to_string()]
        );

        let stale_info = crate::naming::InspectInfo {
            name: "kin-vm-09".into(),
            running: true,
            restarting: false,
            pid: 100.0,
            ip: None,
            network_mode: Some("kin-eg-px-1".into()),
            started_at: None,
            image: None,
            image_id: None,
            hostname: None,
            runtime: Some("docker".into()),
            role: None,
            restart_policy: Some("no".into()),
            security_opts: JsValue::Array(Vec::new()),
            init: false,
        };
        assert!(crate::recreate::codex_container_stale(&stale_info, &vm_val));
        assert!(!crate::recreate::slot_kernel_alive(
            &stale_info,
            &vm_val,
            false
        ));

        let mut fresh_info = stale_info.clone();
        fresh_info.role = Some(crate::recreate::CODEX_SLOT_ROLE.into());
        assert!(!crate::recreate::codex_container_stale(
            &fresh_info,
            &vm_val
        ));
        assert!(crate::recreate::slot_kernel_alive(
            &fresh_info,
            &vm_val,
            false
        ));
    }

    struct StubClusterPort {
        calls: Mutex<Vec<(String, bool, bool, String)>>,
    }

    impl crate::lifecycle::ClusterPort for StubClusterPort {
        fn ensure_link_ready<'a>(&'a self, _node_id: &'a str) -> BoxFut<'a, Result<(), StepError>> {
            Box::pin(async { Ok(()) })
        }
        fn heal_slot_bridges<'a>(
            &'a self,
            _node_id: &'a str,
            _vm_id: &'a str,
        ) -> BoxFut<'a, Result<Vec<String>, StepError>> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn confirm_node_unreachable<'a>(
            &'a self,
            _node_id: &'a str,
        ) -> BoxFut<'a, Result<String, StepError>> {
            Box::pin(async { Ok("missing".into()) })
        }
        fn drop_slot_relays(&self, _vm_id: &str) {}
        fn preflight_create<'a>(
            &'a self,
            node_id: &'a str,
            codex_create: bool,
            crag_selected: bool,
            runtime: &'a str,
            _kernel: Option<&'a str>,
        ) -> BoxFut<'a, Result<bool, StepError>> {
            self.calls.lock().unwrap().push((
                node_id.to_owned(),
                codex_create,
                crag_selected,
                runtime.to_owned(),
            ));
            Box::pin(async move {
                if codex_create && runtime == "host" {
                    return Err(StepError::new(
                        400,
                        "remote_unsupported",
                        "集群节点上的虚拟机暂不支持此操作",
                    ));
                }
                Ok(false)
            })
        }
    }

    #[tokio::test]
    async fn codex_remote_node_create_enforces_host_rejection_and_docker_preflight() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-codex-remote-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();

        let clock = Arc::new(SystemClock);
        let root_str = tmp.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let cluster = Arc::new(StubClusterPort {
            calls: Mutex::new(Vec::new()),
        });
        let make_lc =
            |env: SlotEnv, cluster_port: Option<Arc<dyn crate::lifecycle::ClusterPort>>| {
                let sched = Arc::new(RecordingScheduler {
                    sticky_deleted: Mutex::new(Vec::new()),
                    inactive: Mutex::new(Vec::new()),
                });
                SlotLifecycle::new(Deps {
                    project_root: root_str.clone(),
                    store: store.clone(),
                    trash: trash.clone(),
                    runtime: Arc::new(StubRuntime::new()),
                    exit: Arc::new(StubExit {
                        store: store.clone(),
                    }),
                    mirror: Arc::new(NoopMirror),
                    events: Arc::new(NoopEvents),
                    scheduler: sched,
                    watchdog: Arc::new(NoopWatchdog),
                    credentials: Arc::new(StubCreds),
                    panel: Arc::new(NoopPanel),
                    identity: Arc::new(StubIdentity),
                    clock: clock.clone(),
                    env,
                    recover_settle_ms: 0,
                    cluster: cluster_port,
                })
            };

        let env = TestCreateEnv::new();

        // 1. Non-admin placing on node_id -> 403 placement_forbidden.
        let lc_host = make_lc(SlotEnv::empty(), Some(cluster.clone()));
        let mut body = JsObject::new();
        body.set("platform", "openai");
        body.set("node_id", "node-1");
        let f = BodyFactory {
            body: body.clone(),
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "user".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err = lc_host.create(CreateSpec::default(), &f).await.unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.code, "placement_forbidden");

        // 2. Admin creating host Codex with node_id -> 400 remote_unsupported (not silently local).
        let f = BodyFactory {
            body: body.clone(),
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err = lc_host.create(CreateSpec::default(), &f).await.unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.code, "remote_unsupported");

        // 3. Docker Codex with node_id and no cluster -> 503 cluster_unavailable.
        let require_vm_env = SlotEnv::empty().with("KIN_CODEX_REQUIRE_VM", "1");
        let lc_no_cluster = make_lc(require_vm_env.clone(), None);
        let mut docker_body = JsObject::new();
        docker_body.set("platform", "openai");
        docker_body.set("runtime_type", "docker");
        docker_body.set("node_id", "node-1");
        docker_body.set("proxy_id", crate::naming::LOCAL_EGRESS_ID);
        let f = BodyFactory {
            body: docker_body.clone(),
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err = lc_no_cluster
            .create(CreateSpec::default(), &f)
            .await
            .unwrap_err();
        assert_eq!(err.status, 503);
        assert_eq!(err.code, "cluster_unavailable");

        // 4. Docker Codex with node_id and cluster -> succeeds, preflight called, node_id & remote local egress set.
        let lc_docker = make_lc(require_vm_env, Some(cluster.clone()));
        let created = lc_docker
            .create(CreateSpec::default(), &f)
            .await
            .expect("remote docker codex create succeeds");
        assert_eq!(created.status, 200);
        let vm = created.vm.expect("vm record");
        assert_eq!(vm.get("node_id").and_then(JsValue::as_str), Some("node-1"));
        assert_eq!(
            vm.get("runtime")
                .and_then(|r| r.get("type"))
                .and_then(JsValue::as_str),
            Some("docker")
        );
        assert_eq!(
            cluster.calls.lock().unwrap().as_slice(),
            &[("node-1".to_owned(), true, false, "docker".to_owned())]
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn codex_host_reset_rebuilds_identity_and_keeps_installation_id() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-codex-reset-id-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        struct RebuildingIdentity(std::path::PathBuf);
        impl IdentitySource for RebuildingIdentity {
            fn ensure_codex_identity(
                &self,
                id: &str,
                _vm: &JsObject,
                _explicit_geo: Option<&JsValue>,
                _proxy_geo: Option<&JsValue>,
                _proxy_ip: Option<&str>,
            ) -> Result<Option<JsObject>, StepError> {
                let comp = self.0.join("data").join("computers").join(id);
                std::fs::create_dir_all(&comp).unwrap();
                std::fs::write(comp.join("profile.json"), r#"{"rebuilt":true}"#).unwrap();
                let mut dev = JsObject::new();
                dev.set("installation_id", "inst-rebuilt-999");
                dev.set("machine_id", "dev-rebuilt-999");
                let mut prof = JsObject::new();
                prof.set("device", dev);
                Ok(Some(prof))
            }
            fn computer_pack(&self, _prev: &JsObject) -> Result<JsObject, StepError> {
                Ok(JsObject::new())
            }
            fn regenerate_machine(&self, _machine: Option<&JsObject>) -> JsObject {
                JsObject::new()
            }
            fn project_profile(&self, _p: &JsObject, fp: &JsObject) -> JsObject {
                fp.clone()
            }
            fn rotate_machine_profile(
                &self,
                _prev: &JsObject,
                _nonce: &str,
                _tz: &JsValue,
                _loc: Option<&JsValue>,
            ) -> JsObject {
                JsObject::new()
            }
            fn nonce_hex(&self) -> String {
                "0123456789abcdef".into()
            }
        }
        let clock = Arc::new(SystemClock);
        let root_str = tmp.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let sched = Arc::new(RecordingScheduler {
            sticky_deleted: Mutex::new(Vec::new()),
            inactive: Mutex::new(Vec::new()),
        });
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash,
            runtime: Arc::new(StubRuntime::new()),
            exit: Arc::new(StubExit { store }),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEvents),
            scheduler: sched,
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(RebuildingIdentity(tmp.clone())),
            clock,
            env: SlotEnv::empty(),
            recover_settle_ms: 0,
            cluster: None,
        });
        let env = TestCreateEnv::new();

        let mut body = JsObject::new();
        body.set("platform", "openai");
        body.set("proxy_id", "px-ok");
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let created = lc
            .create(CreateSpec::default(), &f)
            .await
            .expect("create host codex");
        let id = created
            .vm
            .as_ref()
            .and_then(|v| v.get("id"))
            .and_then(JsValue::as_str)
            .expect("created vm id")
            .to_owned();

        let install_file = tmp
            .join("vms")
            .join(&id)
            .join("run")
            .join("codex-installation-id");
        std::fs::create_dir_all(install_file.parent().unwrap()).unwrap();
        std::fs::write(
            &install_file,
            "inst-keep-123
",
        )
        .unwrap();
        let comp_dir = tmp.join("data").join("computers").join(&id);
        std::fs::create_dir_all(&comp_dir).unwrap();
        std::fs::write(comp_dir.join("profile.json"), r#"{"old":true}"#).unwrap();

        // Keep mode preserves run/codex-installation-id.
        lc.execute(
            &id,
            SlotCmd::Reset {
                mode: ResetMode::Keep,
                actor: "admin".into(),
            },
        )
        .await
        .expect("keep reset");
        assert_eq!(
            std::fs::read_to_string(&install_file).unwrap().trim(),
            "inst-keep-123"
        );

        // Traits mode removes old data/computers/<id> and reconstructs identity + installation_id.
        let traits = lc
            .execute(
                &id,
                SlotCmd::Reset {
                    mode: ResetMode::Traits,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("traits reset");
        let vm = traits.vm.expect("vm after traits reset");
        assert!(
            comp_dir.join("profile.json").exists(),
            "traits reset must rebuild data/computers/<id>/profile.json"
        );
        let new_inst = std::fs::read_to_string(&install_file)
            .expect("run/codex-installation-id must exist after traits reset");
        assert!(!new_inst.trim().is_empty());
        assert_ne!(new_inst.trim(), "inst-keep-123");
        assert_eq!(
            vm.get("codex")
                .and_then(|c| c.get("installation_id"))
                .and_then(JsValue::as_str),
            Some(new_inst.trim())
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    // ------------------------------------------------------------ computer_source on create

    async fn build_as(
        env: &TestCreateEnv,
        role: &str,
        user: Option<&str>,
        body: JsObject,
    ) -> Result<BuiltRecord, StepError> {
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: role.into(),
                user_id: user.map(str::to_string),
                ..Default::default()
            },
            env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        f.build("vm-a-07", 7, &[]).await
    }

    #[tokio::test]
    async fn create_records_each_computer_source_and_keeps_builtin_unchanged() {
        let root = std::env::temp_dir().join(format!(
            "vm2-slot-create-src-{}-{}",
            std::process::id(),
            crate::util::random_hex(4).unwrap()
        ));
        let mut env = TestCreateEnv::new();
        env.specs_root = Some(root.clone());
        let store = ComputerSpecStore::new(&root);
        let now = "2026-01-01T00:00:00.000Z";
        let pc: &str =
            include_str!("../../tests/fixtures/computer-corpus/pc_dmi_profiles.sample.json");
        // User A fills in a Linux spec; nothing is in the shared database yet.
        let (spec, _) = store
            .create_spec(
                Some("u-a"),
                &serde_json::json!({ "name": "Dell", "os": "linux", "hardware": {
                    "manufacturer": "Dell Inc.", "product_name": "OptiPlex 7010",
                    "cpu_model": "i5-13500", "ram_gb": 16 } }),
                now,
            )
            .unwrap();
        let id = |v: &serde_json::Value| v["id"].as_str().unwrap().to_string();
        let s = |o: &JsObject, k: &str| o.get(k).and_then(JsValue::as_str).map(str::to_owned);

        // builtin (absent or explicit) writes none of the new keys and pins nothing.
        let plain = build_as(&env, "user", Some("u-a"), JsObject::new())
            .await
            .unwrap();
        let explicit = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new().with("computer_source", "builtin"),
        )
        .await
        .unwrap();
        for b in [&plain, &explicit] {
            for k in [
                "computer_source",
                "computer_spec_id",
                "computer_db_id",
                "computer_spec_snapshot",
            ] {
                assert!(b.record.get(k).is_none(), "{k} on a builtin record");
            }
        }
        // Same record shape (random machine draws and the slot counter aside).
        let keys = |o: &JsObject| o.keys().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(keys(&plain.record), keys(&explicit.record));
        assert!(!root.join("slots").exists());

        // The shared database is empty: user_db is a clear 400, merged falls back to builtin and
        // records that it did.
        let e = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "user_db")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "computer_db_empty"));
        let built = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "merged_prefer_user")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(snap.get("entries").and_then(JsValue::as_f64), Some(0.0));
        assert!(snap.get("file").is_some_and(JsValue::is_null));

        // A imports PC templates into the shared database.
        store
            .import_database(Some("u-a"), &serde_json::json!({ "content": pc }), now)
            .unwrap();

        // custom_spec: B builds from A's Linux spec.
        let built = build_as(
            &env,
            "user",
            Some("u-b"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str()),
        )
        .await
        .unwrap();
        assert_eq!(
            s(&built.record, "computer_source").as_deref(),
            Some("custom_spec")
        );
        assert_eq!(s(&built.record, "computer_spec_id"), Some(id(&spec)));
        assert_eq!(
            s(&built.record, "target_computer_os").as_deref(),
            Some("linux")
        );
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("spec.json")
        );
        assert!(root.join("slots/vm-a-07/spec.json").exists());
        let probe = env.probes.lock().unwrap().last().cloned().unwrap();
        assert_eq!(s(&probe, "computer_source").as_deref(), Some("custom_spec"));
        // A non-linux explicit system is refused.
        let e = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str())
                .with("computer_os", "macos"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "invalid_computer_os"));

        // user_db (and its shared_db alias) / merged_prefer_user against the shared database,
        // with or without `computer_db_id: "shared"`.
        let built = build_as(
            &env,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "shared_db")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        assert_eq!(
            s(&built.record, "computer_source").as_deref(),
            Some("user_db")
        );
        assert_eq!(
            s(&built.record, "computer_db_id").as_deref(),
            Some("shared")
        );
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("corpus_mode").and_then(JsValue::as_str),
            Some("replace")
        );
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("pc-corpus.json")
        );
        assert!(
            !root.join("slots/vm-a-07/spec.json").exists(),
            "the previous pin is replaced"
        );
        let built = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("computer_source", "merged_prefer_user")
                .with("computer_db_id", "shared")
                .with("computer_os", "linux"),
        )
        .await
        .unwrap();
        let snap = built.record.get("computer_spec_snapshot").unwrap();
        assert_eq!(
            snap.get("corpus_mode").and_then(JsValue::as_str),
            Some("merge_prefer_custom")
        );
        assert_eq!(
            snap.get("file").and_then(JsValue::as_str),
            Some("pc-corpus.json")
        );
        assert_eq!(snap.get("entries").and_then(JsValue::as_f64), Some(3.0));

        // Validation and placement.
        for (body, status, code) in [
            (
                JsObject::new().with("computer_source", "nope"),
                400,
                "invalid_computer_source",
            ),
            (
                JsObject::new().with("computer_source", 1.0),
                400,
                "invalid_computer_source",
            ),
            (
                JsObject::new().with("computer_source", "custom_spec"),
                400,
                "computer_spec_required",
            ),
            (
                JsObject::new()
                    .with("computer_source", "user_db")
                    .with("computer_db_id", "../x"),
                404,
                "not_found",
            ),
            (
                JsObject::new()
                    .with("computer_source", "custom_spec")
                    .with("computer_spec_id", "../../x"),
                404,
                "not_found",
            ),
        ] {
            let e = build_as(&env, "user", Some("u-a"), body).await.unwrap_err();
            assert_eq!((e.status, e.code.as_str()), (status, code));
        }
        let e = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("computer_source", "user_db")
                .with("computer_os", "linux")
                .with("node_id", "node-2"),
        )
        .await
        .unwrap_err();
        assert_eq!((e.status, e.code.as_str()), (400, "remote_unsupported"));
        let e = build_as(
            &env,
            "admin",
            None,
            JsObject::new()
                .with("platform", "openai")
                .with("runtime_type", "docker")
                .with("computer_source", "user_db"),
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, "computer_source_unsupported");
        // A host without the store refuses instead of building a builtin computer.
        let bare = TestCreateEnv::new();
        let e = build_as(
            &bare,
            "user",
            Some("u-a"),
            JsObject::new()
                .with("computer_source", "custom_spec")
                .with("computer_spec_id", id(&spec).as_str()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            (e.status, e.code.as_str()),
            (503, "computer_source_unavailable")
        );
        // Emptying the database leaves the pinned copy of the slot (last built: pc) alone.
        store.clear_database(Some("u-a"), "all", now).unwrap();
        assert!(root.join("slots/vm-a-07/pc-corpus.json").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn p1_5_create_activate_lock_failure_still_boots_and_records_accurate_status() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-p15-create-activate-{}",
            super::super::power::uuid_v4()
        ));
        let vms = tmp.join("vms");
        std::fs::create_dir_all(&vms).unwrap();
        // Force `.active.json.lock` open failure by placing a directory at the lockfile path.
        std::fs::create_dir_all(vms.join(".active.json.lock")).unwrap();

        let (lc, rt, _sched) = make_lifecycle(&tmp);
        let env = TestCreateEnv::new();

        // Case 1: `activate=true` fails on pointer lock, `start=true` on non-CRAG slot MUST still
        // boot (`start_ready`), record `status="running"`, leave `start_error` absent, and expose
        // `active_pointer_error` separately.
        let mut body1 = JsObject::new();
        body1.set("name", "p15-boot-ok");
        body1.set("activate", true);
        body1.set("start", true);
        let f1 = BodyFactory {
            body: body1,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let done1 = lc
            .create(
                CreateSpec {
                    requested_id: Some("vm-p15-ok".into()),
                    ..CreateSpec::default()
                },
                &f1,
            )
            .await
            .expect("create must succeed even when active pointer lock fails");
        let ops1 = rt.ops.lock().unwrap().clone();
        assert_eq!(
            ops1.iter().filter(|op| *op == "start:vm-p15-ok").count(),
            1,
            "P1-5: start_ready must still execute once despite activate failure; ops={ops1:?}"
        );
        assert_eq!(
            done1
                .vm
                .as_ref()
                .and_then(|v| v.get("status"))
                .and_then(JsValue::as_str),
            Some("running"),
            "P1-5: returned vm record must reflect actual running status"
        );
        let disk1: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(vms.join("vm-p15-ok.json")).unwrap())
                .unwrap();
        assert_eq!(
            disk1["status"],
            serde_json::json!("running"),
            "P1-5: persisted vm record must reflect actual running status"
        );
        assert!(
            done1.extra.get("start_error").is_none(),
            "P1-5: start_error must be absent when boot succeeded"
        );
        let ptr_err1 = done1
            .extra
            .get("active_pointer_error")
            .and_then(JsValue::as_str)
            .expect("P1-5: active_pointer_error must be reported");
        assert!(
            ptr_err1.starts_with("active_pointer_lock_open_failed"),
            "unexpected active_pointer_error: {ptr_err1}"
        );

        // Case 2: Both `activate=true` AND `start_ready` fail -> saved `status="error"`, BOTH
        // `start_error` and `active_pointer_error` are accurately reported.
        rt.fail_start
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut body2 = JsObject::new();
        body2.set("name", "p15-boot-fail");
        body2.set("activate", true);
        body2.set("start", true);
        let f2 = BodyFactory {
            body: body2,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let done2 = lc
            .create(
                CreateSpec {
                    requested_id: Some("vm-p15-fail".into()),
                    ..CreateSpec::default()
                },
                &f2,
            )
            .await
            .expect("create returns 200 with start_error when boot fails");
        let ops2 = rt.ops.lock().unwrap().clone();
        assert_eq!(
            ops2.iter().filter(|op| *op == "start:vm-p15-fail").count(),
            1,
            "P1-5: start_ready must execute for failing boot too; ops={ops2:?}"
        );
        let disk2: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(vms.join("vm-p15-fail.json")).unwrap())
                .unwrap();
        assert_eq!(disk2["status"], serde_json::json!("error"));
        assert_eq!(
            done2.extra.get("start_error").and_then(JsValue::as_str),
            Some("boom")
        );
        let ptr_err2 = done2
            .extra
            .get("active_pointer_error")
            .and_then(JsValue::as_str)
            .expect("P1-5: active_pointer_error must also be reported");
        assert!(ptr_err2.starts_with("active_pointer_lock_open_failed"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn restart_clears_stopped_schedule_off_preserves_manual_off_and_enforces_credentials() {
        use crate::schedule_state::{apply_schedule_off, apply_unschedulable};

        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-restart-sched-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let (lc, _rt, _sched) = make_lifecycle(&tmp);
        let now = 1_700_000_000_000_i64;

        let seed_slot = |id: &str, status: &str, has_cred: bool| {
            let mut rec = JsObject::new();
            rec.set("id", id);
            rec.set("platform", "openai");
            rec.set("runtime_type", "host");
            rec.set("status", status);
            rec.set("schedulable", true);
            rec.set("schedule_manual", false);
            rec.set("schedule_disabled_reason", JsValue::Null);
            let mut codex = JsObject::new();
            codex.set("has_access", has_cred);
            rec.set("codex", codex);
            let mut runtime = JsObject::new();
            runtime.set("stopped", status == "stopped");
            rec.set("runtime", runtime);
            rec
        };

        // Case A: running + schedulable slot restarted via restart_route stays running & schedulable.
        let id_a = "vm-restart-a";
        lc.deps
            .store
            .write(id_a, &seed_slot(id_a, "running", true))
            .unwrap();
        let res_a = lc
            .execute(
                id_a,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case A");
        let vm_a = res_a.vm.expect("vm_a");
        assert_eq!(
            vm_a.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_a.get("schedulable"), Some(&JsValue::Bool(true)));
        assert_ne!(vm_a.get("schedule_off"), Some(&JsValue::Bool(true)));
        assert!(vm_a.get("schedule_off_reason").is_none());
        assert_eq!(vm_a.get("schedule_manual"), Some(&JsValue::Bool(false)));
        assert_eq!(vm_a.get("schedule_disabled_reason"), Some(&JsValue::Null));

        // Case B1: slot manually turned off with explicit reason (`manual`) preserves manual off across restart.
        let id_b1 = "vm-restart-b-manual";
        let mut rec_b1 = seed_slot(id_b1, "running", true);
        apply_schedule_off(&mut rec_b1, true, Some("manual"), now, true);
        lc.deps.store.write(id_b1, &rec_b1).unwrap();
        let res_b1 = lc
            .execute(
                id_b1,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case B1");
        let vm_b1 = res_b1.vm.expect("vm_b1");
        assert_eq!(
            vm_b1.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_b1.get("schedulable"), Some(&JsValue::Bool(false)));
        assert_eq!(vm_b1.get("schedule_off"), Some(&JsValue::Bool(true)));
        assert_eq!(
            vm_b1.get("schedule_off_reason").and_then(JsValue::as_str),
            Some("manual")
        );
        assert_eq!(
            vm_b1
                .get("schedule_disabled_reason")
                .and_then(JsValue::as_str),
            Some("manual")
        );

        // Case B2: slot manually turned off via default panel toggle (no reason -> `disabled`) preserves off across restart.
        let id_b2 = "vm-restart-b-disabled";
        let mut rec_b2 = seed_slot(id_b2, "running", true);
        apply_schedule_off(&mut rec_b2, true, None, now, true);
        lc.deps.store.write(id_b2, &rec_b2).unwrap();
        let res_b2 = lc
            .execute(
                id_b2,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case B2");
        let vm_b2 = res_b2.vm.expect("vm_b2");
        assert_eq!(
            vm_b2.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_b2.get("schedulable"), Some(&JsValue::Bool(false)));
        assert_eq!(vm_b2.get("schedule_off"), Some(&JsValue::Bool(true)));
        assert!(vm_b2.get("schedule_off_reason").is_none());
        assert_eq!(
            vm_b2
                .get("schedule_disabled_reason")
                .and_then(JsValue::as_str),
            Some("disabled")
        );

        // Case C1: stopped slot (`schedule_off_reason = "stopped"`) becomes schedulable on both Start and Restart.
        let id_c1_start = "vm-restart-c1-start";
        let mut rec_c1_start = seed_slot(id_c1_start, "stopped", true);
        apply_schedule_off(&mut rec_c1_start, true, Some("stopped"), now, true);
        lc.deps.store.write(id_c1_start, &rec_c1_start).unwrap();
        let vm_c1_start = lc
            .execute(
                id_c1_start,
                SlotCmd::Start {
                    by: StartBy::Start,
                    bind_subscription: false,
                    actor: "admin".into(),
                },
            )
            .await
            .expect("start Case C1")
            .vm
            .expect("vm_c1_start");
        assert_eq!(
            vm_c1_start.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_c1_start.get("schedulable"), Some(&JsValue::Bool(true)));
        assert!(vm_c1_start.get("schedule_off").is_none());
        assert_eq!(
            vm_c1_start.get("schedule_disabled_reason"),
            Some(&JsValue::Null)
        );

        let id_c1_restart = "vm-restart-c1-restart";
        let mut rec_c1_restart = seed_slot(id_c1_restart, "stopped", true);
        apply_schedule_off(&mut rec_c1_restart, true, Some("stopped"), now, true);
        lc.deps.store.write(id_c1_restart, &rec_c1_restart).unwrap();
        let vm_c1_restart = lc
            .execute(
                id_c1_restart,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case C1")
            .vm
            .expect("vm_c1_restart");
        assert_eq!(
            vm_c1_restart.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_c1_restart.get("schedulable"), Some(&JsValue::Bool(true)));
        assert!(vm_c1_restart.get("schedule_off").is_none());
        assert_eq!(
            vm_c1_restart.get("schedule_disabled_reason"),
            Some(&JsValue::Null)
        );

        // Case C2: stopped slot without credentials stays unschedulable (`no_credential`) after restart.
        let id_c2 = "vm-restart-c2-nocred";
        let mut rec_c2 = seed_slot(id_c2, "stopped", false);
        apply_schedule_off(&mut rec_c2, true, Some("stopped"), now, true);
        lc.deps.store.write(id_c2, &rec_c2).unwrap();
        let vm_c2 = lc
            .execute(
                id_c2,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case C2")
            .vm
            .expect("vm_c2");
        assert_eq!(
            vm_c2.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_c2.get("schedulable"), Some(&JsValue::Bool(false)));
        assert!(vm_c2.get("schedule_off").is_none());
        assert_eq!(
            vm_c2
                .get("unschedulable")
                .and_then(|u| u.get("reason"))
                .and_then(JsValue::as_str),
            Some("no_credential")
        );
        assert_eq!(
            vm_c2
                .get("schedule_disabled_reason")
                .and_then(JsValue::as_str),
            Some("no_credential")
        );

        // Case C3: slot with `unschedulable.reason = "runtime_start_failed"` and credentials recovers cleanly on restart.
        let id_c3 = "vm-restart-c3-start-failed";
        let mut rec_c3 = seed_slot(id_c3, "stopped", true);
        apply_unschedulable(&mut rec_c3, "runtime_start_failed", None, now).unwrap();
        lc.deps.store.write(id_c3, &rec_c3).unwrap();
        let vm_c3 = lc
            .execute(
                id_c3,
                SlotCmd::Restart {
                    bind_subscription: false,
                },
            )
            .await
            .expect("restart Case C3")
            .vm
            .expect("vm_c3");
        assert_eq!(
            vm_c3.get("status").and_then(JsValue::as_str),
            Some("running")
        );
        assert_eq!(vm_c3.get("schedulable"), Some(&JsValue::Bool(true)));
        assert!(vm_c3.get("unschedulable").is_none());
        assert_eq!(vm_c3.get("schedule_disabled_reason"), Some(&JsValue::Null));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn create_skips_historic_deleted_slot_id_gap() {
        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-historic-gap-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let (lc, _, _) = make_lifecycle(&tmp);
        let env = TestCreateEnv::new();
        lc.deps
            .store
            .write(
                "vm-02",
                &JsObject::new()
                    .with("id", "vm-02")
                    .with("status", "stopped"),
            )
            .unwrap();
        let mut body = JsObject::new();
        body.set("platform", "openai");
        body.set("proxy_id", "px-ok");
        let f = BodyFactory {
            body,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let done = lc
            .create(
                CreateSpec {
                    historic_ids: vec!["vm-01".into()],
                    ..CreateSpec::default()
                },
                &f,
            )
            .await
            .expect("create slot skipping historic gap");
        let vm = done.vm.expect("vm record");
        assert_eq!(vm.get("id").and_then(JsValue::as_str), Some("vm-03"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn create_require_proxy_rolls_back_when_exit_missing_or_full_or_failed() {
        #[derive(Clone, Copy)]
        enum ExitMode {
            NoneAvailable,
            BindLimit,
            FailStatus,
        }
        struct ModeExit {
            store: Arc<VmStore>,
            mode: std::sync::Mutex<ExitMode>,
            released: std::sync::Mutex<Vec<String>>,
        }
        impl ExitPort for ModeExit {
            fn boot(
                &self,
                _vm_id: &str,
                _kind: BootKind,
                _owner: Option<&str>,
            ) -> Result<Option<ExitAudit>, ControlError> {
                Ok(None)
            }
            fn check_boot(&self, _vm_id: &str, _owner: Option<&str>) -> Result<(), ControlError> {
                Ok(())
            }
            fn create_exit(
                &self,
                _vm_id: &str,
                _owner: Option<&str>,
            ) -> Result<Option<ExitAudit>, ControlError> {
                Ok(None)
            }
            fn create_bind(
                &self,
                vm_id: &str,
                proxy_id: &str,
            ) -> Result<Option<ExitAudit>, ControlError> {
                match *self.mode.lock().unwrap() {
                    ExitMode::NoneAvailable => Ok(None),
                    ExitMode::BindLimit => Err(ControlError::Pool("proxy_bind_limit".into())),
                    ExitMode::FailStatus => {
                        if let Ok(Some(mut r)) = self.store.read(vm_id) {
                            let mut p = JsObject::new();
                            p.set("id", proxy_id);
                            p.set("url", "socks5://198.51.100.1:1080");
                            p.set("status", "fail");
                            r.set("proxy", p);
                            let _ = self.store.write_exit(vm_id, &r);
                        }
                        Ok(Some(ExitAudit {
                            vm_id: vm_id.into(),
                            kind: "create",
                            from: None,
                            to: Some(proxy_id.into()),
                            exit_changed: true,
                            actor: "test".into(),
                            at_ms: 0,
                            detail: String::new(),
                        }))
                    }
                }
            }
            fn slot_deleted(&self, _vm_id: &str) {}
            fn release_create(&self, vm_id: &str) {
                self.released.lock().unwrap().push(vm_id.to_owned());
            }
            fn proxy_row(&self, proxy_id: &str) -> Option<JsObject> {
                let mut r = JsObject::new();
                r.set("id", proxy_id);
                r.set("host", "198.51.100.1");
                r.set("enabled", true);
                r.set(
                    "status",
                    match *self.mode.lock().unwrap() {
                        ExitMode::FailStatus => "fail",
                        _ => "ok",
                    },
                );
                Some(r)
            }
        }

        let tmp = std::env::temp_dir().join(format!(
            "vm2-slot-require-proxy-{}",
            super::super::power::uuid_v4()
        ));
        std::fs::create_dir_all(tmp.join("vms")).unwrap();
        let clock = Arc::new(SystemClock);
        let root_str = tmp.to_string_lossy().to_string();
        let store = Arc::new(VmStore::new(root_str.clone(), clock.clone()));
        let trash = Arc::new(SlotTrash::new(root_str.clone(), clock.clone()));
        let exit = Arc::new(ModeExit {
            store: store.clone(),
            mode: std::sync::Mutex::new(ExitMode::NoneAvailable),
            released: std::sync::Mutex::new(Vec::new()),
        });
        let lc = SlotLifecycle::new(Deps {
            project_root: root_str,
            store: store.clone(),
            trash,
            runtime: Arc::new(StubRuntime::new()),
            exit: exit.clone(),
            mirror: Arc::new(NoopMirror),
            events: Arc::new(NoopEvents),
            scheduler: Arc::new(RecordingScheduler {
                sticky_deleted: Mutex::new(Vec::new()),
                inactive: Mutex::new(Vec::new()),
            }),
            watchdog: Arc::new(NoopWatchdog),
            credentials: Arc::new(StubCreds),
            panel: Arc::new(NoopPanel),
            identity: Arc::new(StubIdentity),
            cluster: None,
            clock,
            env: SlotEnv::default(),
            recover_settle_ms: 0,
        });
        let env = TestCreateEnv::new();

        // 1. Auto-allocate with no proxies available -> 409 proxy_required and no orphan slot file.
        let mut body_none = JsObject::new();
        body_none.set("platform", "openai");
        body_none.set("family", "codex");
        body_none.set("runtime_type", "host");
        body_none.set("start", false);
        body_none.set("auto_allocate_proxy", true);
        body_none.set("require_proxy", true);
        let f_none = BodyFactory {
            body: body_none,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err_none = lc
            .create(CreateSpec::default(), &f_none)
            .await
            .expect_err("require_proxy must fail when no proxy is available");
        assert_eq!(err_none.status, 409);
        assert_eq!(err_none.code, "proxy_required");
        assert!(
            !lc.deps.store.exists("vm-01"),
            "orphan slot must be rolled back"
        );

        // 2. Explicit proxy hits concurrent bind_limit race inside create_after_write -> 409 proxy_bind_limit and no orphan slot.
        *exit.mode.lock().unwrap() = ExitMode::BindLimit;
        let mut body_full = JsObject::new();
        body_full.set("platform", "openai");
        body_full.set("family", "codex");
        body_full.set("runtime_type", "host");
        body_full.set("start", false);
        body_full.set("auto_allocate_proxy", false);
        body_full.set("proxy_id", "px-ok");
        body_full.set("require_proxy", true);
        let f_full = BodyFactory {
            body: body_full,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err_full = lc
            .create(CreateSpec::default(), &f_full)
            .await
            .expect_err("require_proxy must fail on bind_limit race");
        assert_eq!(err_full.status, 409);
        assert_eq!(err_full.code, "proxy_bind_limit");
        assert!(
            !lc.deps.store.exists("vm-01"),
            "orphan slot must be rolled back on bind_limit"
        );

        // 3. Explicit proxy with status='fail' on Codex require_proxy -> 409 proxy_unavailable and no orphan slot.
        *exit.mode.lock().unwrap() = ExitMode::FailStatus;
        let mut body_fail = JsObject::new();
        body_fail.set("platform", "openai");
        body_fail.set("family", "codex");
        body_fail.set("runtime_type", "host");
        body_fail.set("start", false);
        body_fail.set("auto_allocate_proxy", false);
        body_fail.set("proxy_id", "px-ok");
        body_fail.set("require_proxy", true);
        let f_fail = BodyFactory {
            body: body_fail,
            routing: JsValue::Object(JsObject::new()),
            caller: Caller {
                role: "admin".into(),
                ..Default::default()
            },
            env: &env,
            now_ms: 1_700_000_000_000,
            defaults: CreateDefaults::default(),
        };
        let err_fail = lc
            .create(CreateSpec::default(), &f_fail)
            .await
            .expect_err("require_proxy must refuse status=fail proxy for codex");
        assert_eq!(err_fail.status, 409);
        assert_eq!(err_fail.code, "proxy_unavailable");
        assert!(
            !lc.deps.store.exists("vm-01"),
            "orphan slot must be rolled back on fail proxy"
        );
        assert!(exit.released.lock().unwrap().iter().any(|id| id == "vm-01"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
