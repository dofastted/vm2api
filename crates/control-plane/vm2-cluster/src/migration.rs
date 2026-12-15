//! Administrator-initiated cold KVM migration between nodes (`cluster/slot-migration.mjs`).
//!
//! Journal + maintenance hold are one atomic record write. Phases: preflight → draining (≤ 120 s,
//! two quiet 3 s polls) → stopping (record goes `stopped` first, so watchdog and revive leave the
//! slot alone across a restart) → preserve (old container renamed aside, restart policy `no`) →
//! copying (only between nodes: SSH stream, 1 MiB/s, 30 min, SHA-256 receipt) → switching
//! (publish, record points at the target) → starting → verifying → cleanup. Any failure after
//! the source was touched rolls back automatically (replacement removed, original restored and
//! booted, diagnosed); a failed rollback leaves `needs_attention` with the maintenance hold in
//! place. While `slot_migration.status` is `running` or `needs_attention`, every lifecycle
//! command, revive and the watchdog stay away ([`migration_blocks`]).
//!
//! The remote primitives are behind [`MigrationOps`] (Node's `ops` injection points); the
//! node implementation is [`crate::migration_remote`].

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use parking_lot::Mutex;
use vm2_slot::capacity::{VM_MEMORY_OPTIONS, slot_memory};
use vm2_slot::engine::resolve_kernel_dataplane;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{RuntimeKind, is_codex_vm, runtime_kind};
use vm2_slot::schedule_state::{apply_clear_hold, apply_hold};
use vm2_slot::vm_file::{Patch, VmStore, is_valid_vm_id};

use crate::error::ClusterError;
use crate::placement::parse_memory_bytes;

pub const LOCAL_TARGET: &str = "local";
pub const DRAIN_LIMIT_MS: i64 = 120_000;
pub const DRAIN_POLL_MS: u64 = 3000;
pub const VERIFY_SETTLE_MS: u64 = 3000;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub fn migration_error(code: &str, message: &str, status: u16) -> ClusterError {
    ClusterError::new(status, code, message)
}

/// `migrationActive(vm)`: a migration is running or interrupted.
pub fn migration_active(vm: &JsObject) -> bool {
    vm2_slot::state::migration_blocks(vm)
}

/// The guard revive and the watchdog apply (`slot-recovery.mjs:739`, `kernel-watchdog.mjs:115`):
/// a slot with `migration_pending` or a running / interrupted migration is never touched.
pub fn migration_blocks(vm: &JsObject) -> bool {
    vm.get("migration_pending").is_some_and(JsValue::truthy) || migration_active(vm)
}

fn obj_str(vm: &JsObject, k: &str) -> String {
    match vm.get(k) {
        Some(JsValue::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// `migrationRequest(vm, body, routing)` → `(target_node_id, memory)`.
pub fn migration_request(
    vm: Option<&JsObject>,
    body: &JsValue,
    routing: &JsValue,
) -> Result<(String, String), ClusterError> {
    let Some(vm) = vm else {
        return Err(migration_error("vm_not_found", "槽位不存在", 404));
    };
    let v = JsValue::Object(vm.clone());
    if runtime_kind(&v) != RuntimeKind::Kvm || is_codex_vm(&v) {
        return Err(migration_error(
            "migration_unsupported",
            "仅支持 Claude KVM 槽",
            409,
        ));
    }
    let node_id = vm.get("node_id").filter(|n| n.truthy());
    if node_id.is_some() && resolve_kernel_dataplane(&v, routing) == Some("crag") {
        return Err(migration_error(
            "migration_unsupported",
            "远程节点上的 crag 槽暂不支持迁移",
            409,
        ));
    }
    if obj_str(vm, "status") != "running" {
        return Err(migration_error(
            "migration_not_running",
            "请先确认原槽已正常运行",
            409,
        ));
    }
    if migration_active(vm) || vm.get("schedule_hold").is_some_and(JsValue::truthy) {
        return Err(migration_error(
            "migration_busy",
            "槽位正在迁移或维护中，请先完成原任务",
            409,
        ));
    }
    let JsValue::Object(b) = body else {
        return Err(migration_error(
            "migration_invalid",
            "仅接受 target_node_id 和 memory",
            400,
        ));
    };
    if b.iter()
        .any(|(k, _)| k != "target_node_id" && k != "memory")
    {
        return Err(migration_error(
            "migration_invalid",
            "仅接受 target_node_id 和 memory",
            400,
        ));
    }
    let target = match b.get("target_node_id") {
        Some(JsValue::String(s))
            if (1..=64).contains(&s.len())
                && s.bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-') =>
        {
            s.clone()
        }
        _ => return Err(migration_error("migration_invalid", "请选择目标节点", 400)),
    };
    if node_id.is_none() && target != LOCAL_TARGET {
        return Err(migration_error(
            "migration_unsupported",
            "主控本机的槽只支持原地扩容",
            400,
        ));
    }
    if node_id.is_some() && target == LOCAL_TARGET {
        return Err(migration_error(
            "migration_invalid",
            "远程槽请选择节点",
            400,
        ));
    }
    let current = slot_memory(&v, routing);
    let memory = match b.get("memory") {
        None | Some(JsValue::Null) => current.clone(),
        Some(JsValue::String(s)) => s.clone(),
        Some(_) => String::from("\u{0}invalid"),
    };
    if !VM_MEMORY_OPTIONS.contains(&memory.as_str())
        || parse_memory_bytes(&memory) < parse_memory_bytes(&current)
    {
        return Err(migration_error(
            "migration_invalid_memory",
            "只支持保留内存或扩容，不能缩容",
            400,
        ));
    }
    let same = node_id.and_then(JsValue::as_str) == Some(target.as_str())
        || (node_id.is_none() && target == LOCAL_TARGET);
    if same && memory == current {
        return Err(migration_error(
            "migration_no_change",
            "请选择其他节点或更大的内存",
            400,
        ));
    }
    Ok((target, memory))
}

/// What preflight hands to the later steps.
#[derive(Clone, Debug)]
pub struct MigrationPlan {
    pub same_node: bool,
    /// `plan.backupName` (`<container>-migration-<job>`): the preserved source container.
    pub backup_name: String,
    pub backup_dir: String,
    pub from: String,
    /// `sourceInfo.Image` (the runner image the replacement must boot on).
    pub source_image: Option<String>,
    /// Fields merged into the public job (`plan.summary`).
    pub summary: JsObject,
    /// Opaque state of the remote implementation.
    pub state: Arc<dyn std::any::Any + Send + Sync>,
}

/// Result of a boot (`powerOnSlot`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BootOutcome {
    pub ok: bool,
    pub code: Option<String>,
    pub cause_code: Option<String>,
    /// `boot.rust_ok === false`.
    pub rust_not_ready: bool,
    /// `boot.kernel.ok === false`.
    pub kernel_not_ready: bool,
}

/// `bootFailure(result)`.
pub fn boot_failure(r: &BootOutcome) -> String {
    if !r.ok {
        let cause = r
            .cause_code
            .as_ref()
            .map(|c| format!(" <- {c}"))
            .unwrap_or_default();
        return format!(
            "{}{cause}",
            r.code.clone().unwrap_or_else(|| "start_failed".into())
        );
    }
    if r.rust_not_ready {
        "rust_not_ready"
    } else {
        "kernel_not_ready"
    }
    .into()
}

/// The steps of one migration (Node's `ops`).
pub trait MigrationOps: Send + Sync {
    fn preflight<'a>(
        &'a self,
        vm: &'a JsObject,
        target: &'a str,
        memory: &'a str,
        job_id: &'a str,
    ) -> BoxFut<'a, Result<MigrationPlan, ClusterError>>;
    fn stop<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, bool>;
    fn preserve<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>>;
    /// `→ (copied_bytes, sha256)`.
    fn copy<'a>(
        &'a self,
        plan: &'a MigrationPlan,
    ) -> BoxFut<'a, Result<(f64, String), ClusterError>>;
    fn publish<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>>;
    /// `powerOnSlot({ by: 'migration', runtimeOptions: { pinnedImageId, bindSubscription } })`.
    fn power_on<'a>(
        &'a self,
        vm_id: &'a str,
        pinned_image: Option<&'a str>,
        bind_subscription: bool,
    ) -> BoxFut<'a, BootOutcome>;
    fn diagnose<'a>(&'a self, vm_id: &'a str) -> BoxFut<'a, bool>;
    fn rollback<'a>(
        &'a self,
        plan: Option<&'a MigrationPlan>,
    ) -> BoxFut<'a, Result<(), ClusterError>>;
    fn finish<'a>(&'a self, plan: &'a MigrationPlan) -> BoxFut<'a, Result<(), ClusterError>>;
    fn wait(&self, ms: u64) -> BoxFut<'_, ()>;
    fn now_ms(&self) -> i64;
}

/// `poolScheduler` as the drain sees it: `None` = no way to count in-flight requests.
pub trait DrainSource: Send + Sync {
    /// In-flight requests on the slot, or `None` when the authoritative snapshot is unavailable.
    fn inflight(&self, vm_id: &str) -> Option<f64>;
}

pub trait MigrationWatchdog: Send + Sync {
    fn hold(&self, vm_id: &str, tag: &str);
    fn release(&self, vm_id: &str, tag: &str);
    fn reset(&self, vm_id: &str);
}

/// `redactSecrets(text)` (`slot-recovery.mjs:90`).
pub fn redact_secrets(text: &str) -> String {
    use std::sync::LazyLock;
    static URL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)([a-z][\w+.-]*://)[^/@\s]+@").unwrap());
    static BEARER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)(bearer\s+)[\w.~+/=-]+").unwrap());
    static SECRET: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)(["']?(?:[a-z_]*token|api[_-]?key|secret|password|passwd|authorization|cookie|session[_-]?key)["']?\s*[:=]\s*["']?)[^"'\s,;&}]+"#,
        )
        .unwrap()
    });
    static SK: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\bsk-[\w-]{6,}").unwrap());
    let t = URL.replace_all(text, "${1}***@");
    let t = BEARER.replace_all(&t, "${1}***");
    let t = SECRET.replace_all(&t, "${1}***");
    SK.replace_all(&t, "sk-***").into_owned()
}

/// The in-memory job (`job.public`).
#[derive(Clone, Debug, Default)]
pub struct Job {
    pub vm_id: String,
    pub public: JsObject,
}

/// One migration at a time per control plane (`active` map keyed by project root).
#[derive(Default)]
pub struct Migrations {
    active: Mutex<Option<Arc<Mutex<Job>>>>,
}

impl Migrations {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// `slotMigrationBusy(projectRoot, id)`.
    pub fn busy(&self, store: &VmStore, id: &str) -> bool {
        if self
            .active
            .lock()
            .as_ref()
            .is_some_and(|j| j.lock().vm_id == id)
        {
            return true;
        }
        store
            .read(id)
            .ok()
            .flatten()
            .is_some_and(|vm| migration_active(&vm))
    }

    /// `slotMigrationJob(projectRoot, id)`: the live job, or the journal (a record still `running`
    /// was interrupted by a controller restart and reads as `needs_attention`).
    pub fn job_view(&self, store: &VmStore, id: &str) -> Option<JsObject> {
        if let Some(j) = self.active.lock().as_ref() {
            let j = j.lock();
            if j.vm_id == id {
                return Some(j.public.clone());
            }
        }
        let vm = store.read(id).ok().flatten()?;
        let JsValue::Object(mut view) = vm.get("slot_migration")?.clone() else {
            return None;
        };
        view.remove("rollback");
        if view.get("status").and_then(JsValue::as_str) == Some("running") {
            view.set("status", "needs_attention");
            view.set(
                "error",
                "主控在迁移中重启；调度保持暂停，请按迁移文档核对两端后恢复，勿同时启动两份槽位",
            );
        }
        Some(view)
    }
}

/// Everything one run needs.
pub struct MigrationArgs {
    pub store: Arc<VmStore>,
    pub id: String,
    pub body: JsValue,
    pub routing: JsValue,
    pub ops: Arc<dyn MigrationOps>,
    pub watchdog: Option<Arc<dyn MigrationWatchdog>>,
    pub scheduler: Option<Arc<dyn DrainSource>>,
    pub bind_subscription: bool,
    /// The job id (`crypto.randomUUID()`).
    pub job_id: String,
}

/// `startSlotMigration(args)` → the initial job and the run (the caller holds the slot's
/// serial queue — vm2-slot's executor — for the run, like Node's `withVmLock`).
pub fn start_slot_migration(
    reg: &Arc<Migrations>,
    args: MigrationArgs,
) -> Result<(JsObject, BoxFut<'static, ()>), ClusterError> {
    if !is_valid_vm_id(&args.id) {
        return Err(migration_error("invalid_vm_id", "非法槽位 ID", 400));
    }
    let vm = args.store.read(&args.id).ok().flatten();
    migration_request(vm.as_ref(), &args.body, &args.routing)?;
    let target = match &args.body {
        JsValue::Object(b) => b.get("target_node_id").cloned().unwrap_or(JsValue::Null),
        _ => JsValue::Null,
    };
    let job = {
        let mut g = reg.active.lock();
        if g.is_some() {
            return Err(migration_error(
                "migration_busy",
                "已有迁移任务正在进行，请稍后再试",
                409,
            ));
        }
        let mut public = JsObject::new();
        public.set("id", args.job_id.as_str());
        public.set("vm_id", args.id.as_str());
        public.set("status", "running");
        public.set("phase", "queued");
        public.set("target_node_id", target);
        public.set("started_at", vm2_slot::util::iso_from_ms(args.ops.now_ms()));
        let job = Arc::new(Mutex::new(Job {
            vm_id: args.id.clone(),
            public,
        }));
        *g = Some(job.clone());
        job
    };
    let initial = job.lock().public.clone();
    let reg2 = reg.clone();
    let run = Box::pin(async move {
        if let Err(e) = run_migration(&args, &job).await {
            let mut j = job.lock();
            j.public.set("status", "needs_attention");
            j.public.set("error", redact_secrets(&e));
        }
        *reg2.active.lock() = None;
    });
    Ok((initial, run))
}

struct Run<'a> {
    args: &'a MigrationArgs,
    job: &'a Arc<Mutex<Job>>,
}

impl Run<'_> {
    fn now(&self) -> i64 {
        self.args.ops.now_ms()
    }

    /// `update(patch, persist)`: merge into the job and, when persisting, into `vm.slot_migration`.
    fn update(&self, patch: &[(&str, JsValue)], persist: bool) {
        let public = {
            let mut j = self.job.lock();
            for (k, v) in patch {
                j.public.set(*k, v.clone());
            }
            j.public.clone()
        };
        if persist {
            let now = self.now();
            let _ = patch_record(&self.args.store, &self.args.id, now, |vm| {
                let mut m = match vm.get("slot_migration") {
                    Some(JsValue::Object(o)) => o.clone(),
                    _ => JsObject::new(),
                };
                m.assign(&public);
                vm.set("slot_migration", m);
                Patch::Mutated
            });
        }
    }

    fn public(&self) -> JsObject {
        self.job.lock().public.clone()
    }
}

/// `patchVmRecord` with an injected clock (`updated_at`). Read → patch → write under the record
/// lock (`VmStore::update`, SLOTRISK): no other writer lands in between, the exit never moves.
fn patch_record(
    store: &VmStore,
    id: &str,
    now: i64,
    f: impl FnOnce(&mut JsObject) -> Patch,
) -> Result<Option<JsObject>, String> {
    store
        .update(id, |vm| {
            match f(vm) {
                Patch::Skip => return false,
                Patch::Mutated => {}
                Patch::Assign(next) => vm.assign(&next),
            }
            vm.set("updated_at", vm2_slot::util::iso_from_ms(now));
            true
        })
        .map_err(|e| e.to_string())
}

/// `writeSchedule` (no `updated_at` bump beyond the schedule stamp), under the record lock.
fn write_schedule(store: &VmStore, id: &str, f: impl FnOnce(&mut JsObject) -> bool) {
    let _ = store.update(id, |vm| {
        vm2_slot::schedule_state::migrate_schedule_record(vm);
        f(vm)
    });
}

async fn drain(args: &MigrationArgs) -> Result<(), ClusterError> {
    let Some(s) = &args.scheduler else {
        return Err(migration_error(
            "migration_drain_unavailable",
            "无法确认在途请求，未停止原槽",
            409,
        ));
    };
    let deadline = args.ops.now_ms() + DRAIN_LIMIT_MS;
    let mut quiet = 0;
    let mut unavailable;
    loop {
        match s.inflight(&args.id) {
            None => {
                unavailable = true;
                quiet = 0;
            }
            Some(n) => {
                unavailable = false;
                if n == 0.0 {
                    quiet += 1;
                } else {
                    quiet = 0;
                }
            }
        }
        if quiet >= 2 {
            return Ok(());
        }
        args.ops.wait(DRAIN_POLL_MS).await;
        if args.ops.now_ms() >= deadline {
            break;
        }
    }
    if unavailable {
        return Err(migration_error(
            "migration_drain_unavailable",
            "无法从调度器确认在途请求，未停止原槽",
            409,
        ));
    }
    Err(migration_error(
        "migration_slots_busy",
        "在途请求未排空，已放弃迁移",
        409,
    ))
}

fn str_val(s: impl Into<String>) -> JsValue {
    JsValue::String(s.into())
}

/// `runMigration(args, job)`. `Err` only for failures outside the guarded body (Node's
/// `job.done.catch`), which the caller turns into `needs_attention`.
async fn run_migration(args: &MigrationArgs, job: &Arc<Mutex<Job>>) -> Result<(), String> {
    let r = Run { args, job };
    let ops = &args.ops;
    let id = args.id.as_str();
    let mut plan: Option<MigrationPlan> = None;
    let mut held = false;
    let mut touched = false;
    let mut committed = false;
    let mut original: Option<JsObject> = None;
    let job_id = r
        .public()
        .get("id")
        .and_then(JsValue::as_str)
        .unwrap_or("")
        .to_string();
    let tag = format!("migration:{job_id}");

    let boot = |plan: Option<&MigrationPlan>| {
        let pinned = plan.and_then(|p| p.source_image.clone());
        async move {
            let res = ops
                .power_on(id, pinned.as_deref(), args.bind_subscription)
                .await;
            if !res.ok || res.rust_not_ready || res.kernel_not_ready {
                return Err(migration_error(
                    "migration_boot_failed",
                    &format!("槽位启动或内核就绪检查失败（{}）", boot_failure(&res)),
                    409,
                ));
            }
            Ok(())
        }
    };

    let body: Result<(), ClusterError> = async {
        let vm = args.store.read(id).ok().flatten();
        let (target, memory) = migration_request(vm.as_ref(), &args.body, &args.routing)?;
        let vm = vm.unwrap_or_default();
        r.update(&[("phase", str_val("preflight"))], false);
        let p = ops.preflight(&vm, &target, &memory, &job_id).await?;
        // `{ node_id, machine, runtime: runtime || {}, status }`; an absent field stays absent
        // (JS `undefined` is dropped by JSON and by the later `Object.assign` + write).
        let mut orig = JsObject::new();
        if let Some(n) = vm.get("node_id") {
            orig.set("node_id", n.clone());
        }
        if let Some(m) = vm.get("machine") {
            orig.set("machine", m.clone());
        }
        orig.set(
            "runtime",
            vm.get("runtime")
                .cloned()
                .filter(JsValue::truthy)
                .unwrap_or_else(JsValue::object),
        );
        if let Some(st) = vm.get("status") {
            orig.set("status", st.clone());
        }
        original = Some(orig.clone());
        {
            let mut j = job.lock();
            j.public.assign(&p.summary);
            j.public.set("phase", "draining");
        }
        plan = Some(p);
        // Journal + maintenance hold: one atomic write.
        let now = r.now();
        let public = r.public();
        let mut busy = false;
        let _ = patch_record(&args.store, id, now, |rec| {
            if rec.get("schedule_hold").is_some_and(JsValue::truthy) {
                busy = true;
                return Patch::Skip;
            }
            let mut detail = JsObject::new();
            detail.set("tag", tag.as_str());
            let _ = apply_hold(rec, "maintenance", Some(JsValue::Object(detail)), now);
            let mut m = public.clone();
            m.set("rollback", orig.clone());
            let mut next = JsObject::new();
            next.set("slot_migration", m);
            rec.assign(&next);
            Patch::Mutated
        });
        if busy {
            return Err(migration_error("migration_busy", "槽位已有维护任务", 409));
        }
        held = true;
        if let Some(w) = &args.watchdog {
            w.hold(id, &tag);
        }
        drain(args).await?;
        r.update(&[("phase", str_val("stopping"))], true);
        let now = r.now();
        let _ = patch_record(&args.store, id, now, |rec| {
            rec.set("status", "stopped");
            Patch::Mutated
        });
        touched = true;
        if !ops.stop(&vm).await {
            return Err(migration_error(
                "migration_stop_failed",
                "原节点关机失败",
                409,
            ));
        }
        let p = plan.as_ref().expect("plan set");
        ops.preserve(p).await?;
        if !p.same_node {
            r.update(&[("phase", str_val("copying"))], true);
            let (bytes, sha) = ops.copy(p).await?;
            r.update(
                &[
                    ("copied_bytes", JsValue::Number(bytes)),
                    ("checksum", str_val(sha)),
                ],
                true,
            );
        }
        r.update(&[("phase", str_val("switching"))], true);
        ops.publish(p).await?;
        let now = r.now();
        let _ = patch_record(&args.store, id, now, |rec| {
            let mut machine = match rec.get("machine") {
                Some(JsValue::Object(o)) => o.clone(),
                _ => JsObject::new(),
            };
            machine.set("memory", memory.as_str());
            let kind = runtime_kind(&JsValue::Object(rec.clone()));
            let mut rt = JsObject::new();
            rt.set("type", kind.as_str());
            let mut next = JsObject::new();
            next.set("node_id", target.as_str());
            next.set("machine", machine);
            next.set("runtime", rt);
            rec.assign(&next);
            Patch::Mutated
        });
        r.update(&[("phase", str_val("starting"))], true);
        boot(plan.as_ref()).await?;
        r.update(&[("phase", str_val("verifying"))], true);
        ops.wait(VERIFY_SETTLE_MS).await;
        if let Some(w) = &args.watchdog {
            w.reset(id);
        }
        if !ops.diagnose(id).await {
            return Err(migration_error(
                "migration_verification_failed",
                "迁移后服务检查未通过，正在回滚",
                409,
            ));
        }
        committed = true;
        r.update(&[("phase", str_val("cleanup"))], true);
        let p = plan.as_ref().expect("plan set");
        if ops.finish(p).await.is_err() {
            r.update(
                &[
                    (
                        "warning",
                        str_val("新槽已验证；旧容器/出口或备份整理未完成，请按文档核对保留资源"),
                    ),
                    ("source_container", str_val(p.backup_name.clone())),
                    ("source_directory", str_val(p.from.clone())),
                ],
                true,
            );
        }
        let warned = r.public().get("warning").is_some_and(JsValue::truthy);
        let backup = if p.same_node || warned {
            JsValue::Null
        } else {
            str_val(p.backup_dir.clone())
        };
        r.update(
            &[
                ("status", str_val("done")),
                ("phase", str_val("done")),
                ("backup_directory", backup),
            ],
            true,
        );
        Ok(())
    }
    .await;

    if let Err(err) = body {
        if !committed && touched {
            r.update(&[("phase", str_val("rolling_back"))], true);
            let rb: Result<(), ClusterError> = async {
                ops.rollback(plan.as_ref()).await?;
                if let Some(o) = &original {
                    let now = r.now();
                    let o = o.clone();
                    let _ = patch_record(&args.store, id, now, |_| Patch::Assign(o));
                }
                boot(plan.as_ref()).await?;
                ops.wait(VERIFY_SETTLE_MS).await;
                if !ops.diagnose(id).await {
                    return Err(migration_error(
                        "migration_rollback_unhealthy",
                        "原槽服务尚未恢复",
                        409,
                    ));
                }
                Ok(())
            }
            .await;
            match rb {
                Ok(()) => r.update(
                    &[
                        ("status", str_val("failed")),
                        ("phase", str_val("rolled_back")),
                        ("error", str_val(redact_secrets(&err.message))),
                    ],
                    true,
                ),
                Err(rb_err) => r.update(
                    &[
                        ("status", str_val("needs_attention")),
                        ("phase", str_val("rollback_failed")),
                        (
                            "error",
                            str_val(redact_secrets(&format!(
                                "自动回滚未完成（{}）；保持维护暂停，请按文档核对两端，禁止同时启动两份槽位",
                                rb_err.message
                            ))),
                        ),
                    ],
                    true,
                ),
            }
        } else {
            r.update(
                &[
                    ("status", str_val("failed")),
                    ("phase", str_val("failed")),
                    ("error", str_val(redact_secrets(&err.message))),
                ],
                true,
            );
        }
    }
    let needs_attention =
        r.public().get("status").and_then(JsValue::as_str) == Some("needs_attention");
    if held && !needs_attention {
        let now = r.now();
        write_schedule(&args.store, id, |vm| {
            if vm
                .get("schedule_hold")
                .and_then(|h| h.get("reason"))
                .and_then(JsValue::as_str)
                != Some("maintenance")
            {
                return false;
            }
            apply_clear_hold(vm, "maintenance", Some(&str_val(tag.clone())), now);
            true
        });
    }
    if held {
        if let Some(w) = &args.watchdog {
            w.release(id, &tag);
        }
    }
    Ok(())
}
