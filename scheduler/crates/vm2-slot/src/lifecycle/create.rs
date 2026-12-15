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

use crate::jscompat_local::json::{JsObject, JsValue, js_trim};
use crate::kind::{VmKind, is_codex_vm, is_crag_debian13_kernel, normalize_vm_kind};
use crate::machine_spec::{MachineRandom, normalize_vm_config, resolve_machine_spec};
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
    /// `body.auto_allocate_proxy === true || startNow || !!pickedProxyId`.
    pub want_proxy: bool,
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
}

/// Builds the new record (Node create route lines 8893-9337), after the id is reserved.
pub trait RecordFactory: Send + Sync {
    fn build<'a>(
        &'a self,
        id: &'a str,
        index: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>>;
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
    /// `process.platform === 'linux' && cragTargetArch(project) === 'amd64'`.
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
    /// Proxy row for a picked exit: `Some(true)` usable, `Some(false)` disabled /
    /// dead / blocked / full, `None` missing or not bindable by this owner.
    fn picked_proxy_state(&self, proxy_id: &str, owner: Option<&str>, role: &str) -> Option<bool>;
    /// The machine identity draws.
    fn random(&self) -> &dyn MachineRandom;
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

/// `SLOT_LOCALES`.
pub const SLOT_LOCALES: [&str; 4] = ["en_US.UTF-8", "zh_CN.UTF-8", "ja_JP.UTF-8", "C.UTF-8"];

/// `standardSeedPolicy({}, { defaultEnabled })`.
pub fn standard_seed_policy(default_enabled: bool) -> JsObject {
    let mut partial = JsObject::new();
    partial.set("telemetry_disabled", !default_enabled);
    super::remove::default_seed_policy(Some(&partial))
}

impl RecordFactory for BodyFactory<'_> {
    fn build<'a>(
        &'a self,
        id: &'a str,
        idx: u64,
        live: &'a [JsObject],
    ) -> BoxFut<'a, Result<BuiltRecord, StepError>> {
        Box::pin(async move { self.assemble(id, idx, live).await })
    }
}

impl BodyFactory<'_> {
    async fn assemble(
        &self,
        id: &str,
        idx: u64,
        live: &[JsObject],
    ) -> Result<BuiltRecord, StepError> {
        let body = &self.body;
        let role = self.caller.role.as_str();
        let now_iso = iso_from_ms(self.now_ms);
        // Tenants: quota is the panel's (P3); never reach here over quota.
        let start_now = body.get("start") != Some(&JsValue::Bool(false))
            && body.get("auto_start") != Some(&JsValue::Bool(false))
            && body.get("status").and_then(JsValue::as_str) != Some("stopped");
        if normalize_vm_kind(&JsValue::Object(body.clone())) == VmKind::Codex {
            return Err(bad(400, "invalid_runtime_type", "Codex/GPT 槽位已不再支持"));
        }
        let vm_cfg = normalize_vm_config(self.routing.get("vm"));
        let default_runtime = self
            .defaults
            .runtime
            .clone()
            .unwrap_or_else(|| vm_cfg.default_runtime.clone());
        let runtime = match body.get("runtime_type") {
            None | Some(JsValue::Null) => default_runtime.clone(),
            Some(JsValue::String(s)) if s.is_empty() => default_runtime.clone(),
            Some(v) => {
                let k = js_trim(&v.to_js_string()).to_lowercase();
                if k != "docker" && k != "kvm" {
                    return Err(bad(
                        400,
                        "invalid_runtime_type",
                        "runtime_type 必须是 docker 或 kvm",
                    ));
                }
                k
            }
        };
        let explicit_kernel = normalize_os_kernel(
            &body
                .get("kernel")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        let want_kernel = if !explicit_kernel.is_empty() {
            explicit_kernel
        } else if let Some(k) = self.defaults.kernel.clone().filter(|k| !k.is_empty()) {
            k
        } else {
            kernel_for_index(idx).to_string()
        };
        let crag_debian13 = is_crag_debian13_kernel(&want_kernel);
        if has(body, "dataplane")
            && !matches!(
                body.get("dataplane").and_then(JsValue::as_str),
                Some("wrap" | "crag")
            )
        {
            return Err(bad(
                400,
                "invalid_create_dataplane",
                "仅 Anthropic 支持选择 cli-node 或 CRAG 推理内核",
            ));
        }
        let dataplane = if crag_debian13 {
            "crag".to_string()
        } else {
            body.get("dataplane")
                .and_then(JsValue::as_str)
                .unwrap_or("wrap")
                .to_string()
        };
        let crag_selected = dataplane == "crag";
        let machine =
            resolve_machine_spec(&vm_cfg, body.get("machine"), &runtime, self.env.random())
                .map_err(|e| bad(400, "invalid_machine", &e.0))?;
        // Cluster placement (S10): `node_id` / auto placement are not available here.
        if body.get("node_id").is_some_and(JsValue::truthy) {
            if role != "admin" {
                return Err(bad(
                    403,
                    "placement_forbidden",
                    "只有管理员可以把虚拟机放到集群节点",
                ));
            }
            return Err(bad(503, "cluster_unavailable", "集群未初始化"));
        }
        let crag_supported = self.env.local_crag_supported();
        if crag_selected && !crag_supported {
            return Err(bad(
                409,
                "crag_v2_unsupported_placement",
                "此机器不支持 CRAG，只安装标准内核",
            ));
        }
        let preinstall_both = crag_supported;
        let mut picked = body
            .get("proxy_id")
            .and_then(JsValue::as_str)
            .map(|s| js_trim(s).to_string())
            .unwrap_or_default();
        if !picked.is_empty() && is_local_egress_id(&picked) {
            // Local egress on the control plane: the generic id is this host's row.
            picked = crate::naming::LOCAL_EGRESS_ID.to_string();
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
        if runtime == "kvm" {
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
        let tz = crate::machine_profile::valid_timezone(
            &body
                .get("timezone")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        );
        let locale = match body.get("locale") {
            None | Some(JsValue::Null) => "en_US.UTF-8".to_string(),
            Some(JsValue::String(s)) if s.is_empty() => "en_US.UTF-8".to_string(),
            Some(v) => v.to_js_string(),
        };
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
        let mut probe = JsObject::new();
        probe.set("id", id);
        probe.set("kernel", want_kernel.as_str());
        probe.set("timezone", tz.as_str());
        probe.set("locale", locale.as_str());
        probe.set("runtime", JsObject::new().with("type", runtime.as_str()));
        let generated = self.env.computer_pack(&probe, live).map_err(|(c, m)| {
            bad(
                400,
                if c.is_empty() {
                    "computer_create_failed"
                } else {
                    &c
                },
                &m,
            )
        })?;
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
        vm.set("kernel", want_kernel.as_str());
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
                .get("locale")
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
        let pretty = os_spec(&want_kernel)
            .map(|s| s.pretty)
            .unwrap_or(&want_kernel);
        vm.set(
            "note",
            body.get("note")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsValue::from(format!("{pretty} · Go slot worker"))),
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
        vm.set("machine_profile_opt_in", true);
        vm.set(
            "fingerprint",
            super::remove::apply_generated_fingerprint(&JsObject::new(), &generated),
        );
        vm.set("stats", JsObject::new());
        vm.set("created_at", now_iso.as_str());
        vm.set("updated_at", now_iso.as_str());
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
        if runtime != "kvm" && role == "admin" && body.get("desktop") == Some(&JsValue::Bool(true))
        {
            vm.set("desktop", JsObject::new().with("enabled", true));
        }
        vm.set("proxy_required", false);
        let telemetry_default = self
            .routing
            .get("telemetry")
            .and_then(|t| t.get("default_enabled"))
            == Some(&JsValue::Bool(true));
        vm.set("seed_policy", standard_seed_policy(telemetry_default));
        vm.set("runtime", JsObject::new().with("type", runtime.as_str()));
        vm.set("machine", machine);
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
        // stampVmKind(vm, body) → Claude.
        vm.set("platform", "anthropic");
        vm.set("family", "claude");
        vm.set("dataplane", dataplane.as_str());
        if crag_selected {
            vm.set("crag_kernel_version", "v2");
            // Do not publish a running record before the selected CRAG has passed licensing.
            vm.set("status", "stopped");
        }
        let has_conc = has(body, "max_concurrency") || has(body, "maxConcurrency");
        let has_rpm = has(body, "max_rpm") || has(body, "maxRpm") || has(body, "rpm_limit");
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
        let invalid = |v: Option<&JsValue>, min: f64, max: f64| {
            !matches!(v, Some(JsValue::Null)) && !strict_int(v, min, max)
        };
        if (has_conc && invalid(raw_conc, 0.0, 256.0))
            || (has_rpm && invalid(raw_rpm, 0.0, 1e6))
            || has(body, "max_sessions")
        {
            return Err(bad(
                400,
                "invalid_create_schedule",
                "Claude scheduling values are invalid or unsupported",
            ));
        }
        let conc_default = crate::engine::js_number(
            self.routing
                .get("concurrency")
                .and_then(|c| c.get("default_max_per_account"))
                .filter(|v| !v.is_null())
                .or(Some(&JsValue::Number(2.0))),
        );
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
        if preinstall_both {
            self.env.preflight_kernels(&vm).map_err(|c| {
                bad(
                    409,
                    if c.is_empty() {
                        "kernel_package_missing"
                    } else {
                        &c
                    },
                    "请在「内核」页拉取可信内核包后重试。",
                )
            })?;
        }
        let display = explicit_name.then(|| label.clone());
        if let Some((code, seq)) = self.env.ensure_slot(id, display.as_deref(), &now_iso) {
            vm.set("slot_code", code);
            vm.set("slot_seq", seq);
        }
        let want_proxy = body.get("auto_allocate_proxy") == Some(&JsValue::Bool(true))
            || start_now
            || !picked.is_empty();
        let machine_id = generated
            .get("guest_machine_id")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string);
        Ok(BuiltRecord {
            record: vm,
            machine_id,
            start_now,
            want_proxy,
            picked_proxy: (!picked.is_empty()).then_some(picked),
            crag_selected,
            preinstall_both,
            bind_subscription: self.caller.bind_subscription,
            activate: body.get("activate") == Some(&JsValue::Bool(true)),
            display_name: display,
        })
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
        let id: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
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
        let live = self.live_records();
        let built = factory.build(&id, idx, &live).await?;
        if is_codex_vm(&JsValue::Object(built.record.clone())) {
            return Err(StepError::new(
                400,
                "invalid_runtime_type",
                "Codex/GPT 槽位已不再支持",
            ));
        }
        if let Err(e) = self.write(&id, &built.record).await {
            // Roll back: no record, no exit, id free again.
            let _ = std::fs::remove_file(self.deps.store.record_path(&id));
            self.deps.exit.release_create(&id);
            reservation.release();
            return Err(e);
        }
        reservation.release();
        drop(reservation);
        if let Some(mid) = &built.machine_id {
            let p = crate::naming::guest_machine_id_path(&self.deps.project_root, &id);
            crate::protocols::write_guest_machine_id(&p, mid)
                .map_err(|e| StepError::new(500, "machine_id_write_failed", &e.to_string()))?;
        }
        let this = self.clone();
        let id2 = id.clone();
        let spec2 = merge_spec(&spec, &built);
        let r = self
            .exec
            .run(&id, move || async move {
                this.create_after_write(&id2, &spec2).await
            })
            .await;
        r.unwrap_or_else(|e| Err(StepError::new(500, "slot_job_failed", &e.to_string())))
    }

    async fn create_after_write(&self, id: &str, spec: &AfterWrite) -> Result<Done, StepError> {
        let mut extra = JsObject::new();
        let vm = self
            .read(id)
            .ok_or_else(|| StepError::new(404, "vm_not_found", "vm not found"))?;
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
                Err(crate::exit_control::ControlError::Pool(code))
                    if spec.picked_proxy.is_some() =>
                {
                    extra.set("proxy_error", code);
                }
                Err(_) if spec.picked_proxy.is_some() => {
                    extra.set("proxy_error", "proxy_bind_failed");
                }
                Err(_) => {}
            }
        }
        self.deps.runtime.fill_timezone(id).await;
        let vm = self.read(id).unwrap_or(vm);
        let mut start_error: Option<String> = None;
        if let Err(e) = self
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
        if start_error.is_none() && spec.activate {
            // `setActiveVm` (vms/active.json, mirrored to settings.active_vm) + the panel's reload.
            let mut a = JsObject::new();
            a.set("active_vm", id);
            a.set("updated_at", self.iso_now());
            let file =
                crate::jscompat_local::path::join(&[&self.deps.store.vms_dir(), "active.json"]);
            let _ = self
                .deps
                .store
                .atomic_write_json(&file, &JsValue::Object(a), None);
            self.deps.panel.activate(id);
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
                self.patch(id, |r| {
                    r.set("status", "running");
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
    picked_proxy: Option<String>,
    owner_user_id: Option<String>,
    crag_selected: bool,
    preinstall_both: bool,
    bind_subscription: bool,
    activate: bool,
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
        picked_proxy: built.picked_proxy.clone(),
        owner_user_id: owner,
        crag_selected: built.crag_selected || spec.crag_selected,
        preinstall_both: built.preinstall_both,
        bind_subscription: built.bind_subscription || spec.bind_subscription,
        activate: built.activate,
    }
}
