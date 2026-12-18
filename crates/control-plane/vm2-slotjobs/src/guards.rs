//! In-slot guards: the cli-node guard (vm/cli-node-guard.mjs, leader-only, 15 s) and the CRAG zombie
//! guard (vm/crag-zombie-guard.mjs, leader-only, 600 s, default off). Both run a shell script inside the
//! slot through the normal exec path (`slotExecCmd`: Docker exec, or kin-guest-exec on KVM); the scripts
//! are byte-identical to Node's (golden `units.json`).

use std::collections::HashMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use vm2_slot::engine::{resolve_crag_kernel_version, resolve_kernel_dataplane};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{is_codex_vm, is_kvm_runtime};
use vm2_slot::slot_exec::{SlotExecOpts, slot_exec_cmd};

use crate::common::{ActionLog, KernelFaults, hard_down, migrating, status_of, vm_id};
use crate::world::{BoxFut, SchedulerHooks, SlotRecords};

pub const CLI_NODE_GUARD_INTERVAL_MS: u64 = 15_000;
pub const NODE_SETUP_INTERVAL_MS: i64 = 60_000;

/// `GUARD_SCRIPT` (cli-node-guard.mjs:44).
pub const GUARD_SCRIPT: &str = concat!(
    "\nproc=${KIN_GUARD_PROC:-/proc}\nkeep=\nprefer=\nfor d in \"$proc\"/[0-9]*; do\n  pid=${d##*/}\n",
    "  cmd=$(tr '\\0' ' ' < \"$d/cmdline\" 2>/dev/null || true)\n  case \"$cmd\" in *cli-node*) ;; *) continue ;; esac\n",
    "  env=$(tr '\\0' '\\n' < \"$d/environ\" 2>/dev/null) || continue\n",
    "  if printf '%s\\n' \"$env\" | grep -q '^CLAUDE_CODE_NATIVE_SLOTS='; then\n",
    "    if [ -z \"$prefer\" ] || [ \"$pid\" -lt \"$prefer\" ]; then prefer=$pid; fi\n",
    "  elif printf '%s\\n' \"$env\" | grep -q '^CLAUDE_CODE_KIN_NATIVE_SLOTS='; then\n",
    "    if [ -z \"$keep\" ] || [ \"$pid\" -lt \"$keep\" ]; then keep=$pid; fi\n  fi\ndone\nkeep=${prefer:-$keep}\n",
    "for d in \"$proc\"/[0-9]*; do\n  pid=${d##*/}\n  [ \"$pid\" = \"$keep\" ] && continue\n",
    "  cmd=$(tr '\\0' ' ' < \"$d/cmdline\" 2>/dev/null || true)\n  case \"$cmd\" in *cli-node*) ;; *) continue ;; esac\n",
    "  env=$(tr '\\0' '\\n' < \"$d/environ\" 2>/dev/null) || continue\n  [ -n \"$env\" ] || continue\n",
    "  if printf '%s\\n' \"$env\" | grep -q -e '^CLAUDE_CODE_NATIVE_SLOTS=' -e '^CLAUDE_CODE_KIN_NATIVE_SLOTS='; then\n",
    "    kill -KILL \"$pid\" 2>/dev/null || true\n    continue\n  fi\n",
    "  printf '%s\\n' \"$env\" | grep -qx -e 'KIN_OFFICIAL_CC=1' -e 'KIN_SETUP_TOKEN=1' -e 'KIN_AUTH_LOGIN=1' && continue\n",
    "  panel=$(printf '%s\\n' \"$env\" | sed -n 's/^KIN_PANEL_SHELL=//p' | head -n 1)\n",
    "  if [ -n \"$panel\" ]; then\n    for token in \"$@\"; do\n      [ \"$token\" = \"$panel\" ] && continue 2\n    done\n  fi\n",
    "  kill -KILL \"$pid\" 2>/dev/null || true\ndone\nexit 0\n",
);

pub const ZOMBIE_SCAN_MARKER: &str = "kin-zombie-scan";

/// `ZOMBIE_SCAN_SCRIPT` (crag-zombie-guard.mjs:57).
pub const ZOMBIE_SCAN_SCRIPT: &str = concat!(
    "\nproc=${KIN_GUARD_PROC:-/proc}\n",
    "# Built at runtime: this script's own argv (sh -c, kin-guest-exec) carries the\n",
    "# script text, and a literal flag here would count the scanner as a gateway.\n",
    "flag=--gateway\nflag=\"$flag-worker\"\ngw=' '\ngwn=0\nfor d in \"$proc\"/[0-9]*; do\n",
    "  [ \"${d##*/}\" = \"$$\" ] && continue\n  cmd=$(tr '\\0' ' ' < \"$d/cmdline\" 2>/dev/null) || continue\n",
    "  case \" $cmd \" in *\" $flag \"*) gw=\"$gw${d##*/} \"; gwn=$((gwn + 1)) ;; esac\ndone\nz=0\nzt=0\ncomms=\n",
    "for d in \"$proc\"/[0-9]*; do\n  stat=$(cat \"$d/stat\" 2>/dev/null) || continue\n  rest=${stat##*\") \"}\n",
    "  state=${rest%% *}\n  [ \"$state\" = Z ] || continue\n  zt=$((zt + 1))\n  rest=${rest#* }\n  ppid=${rest%% *}\n",
    "  case \"$gw\" in *\" $ppid \"*) ;; *) continue ;; esac\n  z=$((z + 1))\n  if [ \"$z\" -le 8 ]; then\n",
    "    comm=${stat#*(}\n    comm=${comm%\")\"*}\n    comm=$(printf '%s' \"$comm\" | tr -c 'A-Za-z0-9._-' '_')\n",
    "    comms=\"${comms:+$comms,}$comm\"\n  fi\ndone\n",
    "printf 'kin-zombie-scan gateway=%s zombies=%s total=%s comms=%s\\n' \"$gwn\" \"$z\" \"$zt\" \"$comms\"\n",
);

/// One in-slot exec (Engine API exec on the slot's host; S10 routes node slots).
pub trait SlotShell: Send + Sync {
    /// Detached exec (`execDetached`).
    fn exec_detached<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
    ) -> BoxFut<'a, Result<(), String>>;
    /// Captured exec (`execCapture`): `(exit_code, stdout)`.
    fn exec_capture<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<(i64, String), String>>;
    /// `host.native` (a macOS node: no /proc).
    fn native_host(&self, _vm: &JsObject) -> bool {
        false
    }
    /// `host.bakedKernel && !kvm` → re-assert the onboarding flags (`NODE_CLAUDE_SETUP_PY`) every 60 s.
    fn baked_kernel_setup(&self, _vm: &JsObject) -> Option<(Vec<String>, String)> {
        None
    }
    /// Live panel shell tokens (`slotShell.liveShellTokens()`).
    fn live_tokens(&self) -> Vec<String> {
        Vec::new()
    }
}

fn is_crag_v2_slot(vm: &JsObject, routing: &JsValue) -> bool {
    if vm
        .get("kernel_installation")
        .and_then(|k| k.get("kernel"))
        .and_then(JsValue::as_str)
        == Some("crag")
    {
        return true;
    }
    if vm
        .get("runtime")
        .and_then(|r| r.get("runtime_variant"))
        .and_then(JsValue::as_str)
        == Some("crag-v2")
    {
        return true;
    }
    resolve_kernel_dataplane(&JsValue::Object(vm.clone()), routing) == Some("crag")
}

/// `isCliNodeGuardTarget(vm, routing)`.
pub fn is_cli_node_guard_target(vm: &JsObject, routing: &JsValue) -> bool {
    if vm.get("id").is_none_or(|v| !v.truthy()) || is_codex_vm(&JsValue::Object(vm.clone())) {
        return false;
    }
    if is_crag_v2_slot(vm, routing) {
        return false;
    }
    !hard_down(vm)
}

pub struct CliNodeGuard {
    pub records: Arc<dyn SlotRecords>,
    pub shell: Arc<dyn SlotShell>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    setup_at: Mutex<HashMap<String, i64>>,
}

impl CliNodeGuard {
    pub fn new(
        records: Arc<dyn SlotRecords>,
        shell: Arc<dyn SlotShell>,
        log: Arc<dyn ActionLog>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            records,
            shell,
            log,
            now,
            setup_at: Mutex::new(HashMap::new()),
        })
    }

    /// `tick()`.
    pub async fn tick(&self) {
        let tokens: Vec<String> = self
            .shell
            .live_tokens()
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect();
        let routing = self.records.routing();
        let list = self.records.list();
        for vm in list
            .iter()
            .filter(|vm| is_cli_node_guard_target(vm, &routing))
        {
            let id = vm_id(vm);
            if self.shell.native_host(vm) {
                continue;
            }
            let jv = JsValue::Object((**vm).clone());
            let mut argv: Vec<String> = vec![
                "/bin/sh".into(),
                "-c".into(),
                GUARD_SCRIPT.into(),
                "guard".into(),
            ];
            argv.extend(tokens.iter().cloned());
            let opts = SlotExecOpts {
                detach: true,
                user: is_kvm_runtime(&jv).then(|| "0".to_string()),
                ..SlotExecOpts::default()
            };
            let (cmd, user) = slot_exec_cmd(&jv, &argv, &opts);
            self.log.log(format!("guard_exec {id}"));
            if let Err(e) = self.shell.exec_detached(vm, cmd, user).await {
                tracing::warn!(vm = %id, "cli-node-guard {e}");
                continue;
            }
            if !is_kvm_runtime(&jv) {
                if let Some((cmd, user)) = self.shell.baked_kernel_setup(vm) {
                    let now = (self.now)();
                    let due = now - self.setup_at.lock().get(&id).copied().unwrap_or(0)
                        >= NODE_SETUP_INTERVAL_MS;
                    if due {
                        if let Err(e) = self.shell.exec_detached(vm, cmd, user).await {
                            tracing::warn!(vm = %id, "cli-node-guard setup {e}");
                            continue;
                        }
                        self.setup_at.lock().insert(id, (self.now)());
                    }
                }
            }
        }
    }
}

// ---- CRAG zombie guard ---------------------------------------------------------------------------

/// `normalizeCragZombieGuardConfig(raw)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZombieConfig {
    pub enabled: bool,
    pub interval_sec: u64,
    pub zombie_threshold: u64,
    pub cooldown_sec: u64,
    pub restart_on_kernel_fault: bool,
    pub scan_timeout_ms: u64,
}

fn clamp_int(v: Option<&JsValue>, min: f64, max: f64, fallback: u64) -> u64 {
    let n = vm2_slot::engine::js_number(v);
    if !n.is_finite() || n <= 0.0 {
        return fallback;
    }
    vm2_slot::engine::js_round(n.clamp(min, max)) as u64
}

impl ZombieConfig {
    pub fn normalize(raw: Option<&JsValue>) -> Self {
        let src = raw.filter(|v| matches!(v, JsValue::Object(_) | JsValue::Array(_)));
        let g = |k: &str| src.and_then(|s| s.get(k));
        Self {
            enabled: g("enabled") == Some(&JsValue::Bool(true)),
            interval_sec: clamp_int(g("interval_sec"), 60.0, 86_400.0, 600),
            zombie_threshold: clamp_int(g("zombie_threshold"), 1.0, 10_000.0, 4),
            cooldown_sec: clamp_int(g("cooldown_sec"), 600.0, 7.0 * 86_400.0, 3600),
            restart_on_kernel_fault: g("restart_on_kernel_fault") != Some(&JsValue::Bool(false)),
            scan_timeout_ms: clamp_int(g("scan_timeout_ms"), 2000.0, 30_000.0, 8000),
        }
    }
}

/// `parseZombieScan(stdout)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZombieScan {
    pub gateway: u64,
    pub zombies: u64,
    pub total: u64,
    pub comms: Vec<String>,
}

pub fn parse_zombie_scan(stdout: &str) -> Option<ZombieScan> {
    let line = stdout
        .split('\n')
        .find(|r| r.starts_with("kin-zombie-scan "))?;
    let field = |name: &str| -> Option<u64> {
        let key = format!("{name}=");
        let mut pos = None;
        let mut search = 0;
        while let Some(i) = line[search..].find(&key) {
            let at = search + i;
            if at == 0 || line.as_bytes()[at - 1] == b' ' {
                pos = Some(at + key.len());
                break;
            }
            search = at + 1;
        }
        let start = pos?;
        let val: &str = line[start..]
            .split(|c: char| c.is_whitespace())
            .next()
            .unwrap_or("");
        (!val.is_empty() && val.bytes().all(|b| b.is_ascii_digit())).then(|| val.parse().ok())?
    };
    let gateway = field("gateway")?;
    let zombies = field("zombies")?;
    let total = field("total")?;
    let comms = line
        .split(' ')
        .find_map(|t| t.strip_prefix("comms="))
        .unwrap_or("")
        .to_string();
    Some(ZombieScan {
        gateway,
        zombies,
        total,
        comms: if comms.is_empty() {
            Vec::new()
        } else {
            comms.split(',').map(str::to_string).collect()
        },
    })
}

fn safe_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|x| x.fract() == 0.0 && x.abs() <= 9_007_199_254_740_991.0)
            .map(|x| x as i64),
        _ => None,
    }
}

/// `nativeKernelBusy(report)`: `Some(true)` busy, `Some(false)` proven idle, `None` unknown.
pub fn native_kernel_busy(report: Option<&Value>) -> Option<bool> {
    let r = report.filter(|r| !r.is_null())?;
    if r.get("ok") == Some(&Value::Bool(false)) {
        return None;
    }
    if let Some(st) = r.get("status").filter(|s| !s.is_null()) {
        if st.as_f64() != Some(200.0) {
            return None;
        }
    }
    if r.get("recovering") == Some(&Value::Bool(true)) {
        return Some(true);
    }
    let keys: Vec<&str> = [
        "active_requests",
        "continuations",
        "queued",
        "active",
        "waiting",
        "cleaning",
    ]
    .into_iter()
    .filter(|k| r.get(*k).is_some())
    .collect();
    if !keys.contains(&"active_requests") {
        return None;
    }
    let mut vals = Vec::new();
    for k in &keys {
        match safe_int(r.get(*k)) {
            Some(v) if v >= 0 => vals.push(v),
            _ => return None,
        }
    }
    if vals.iter().any(|v| *v > 0) {
        return Some(true);
    }
    let pids = r.get("pids").and_then(Value::as_array).map(Vec::len);
    if r.get("idle").is_some() {
        let idle = safe_int(r.get("idle")).filter(|v| *v >= 0)?;
        return Some(pids.is_some_and(|p| p as i64 > idle));
    }
    Some(pids.is_some_and(|p| p > 0))
}

/// `isCragZombieGuardTarget(vm, routing)`.
pub fn is_zombie_guard_target(vm: &JsObject, routing: &JsValue) -> bool {
    let jv = JsValue::Object(vm.clone());
    if vm.get("id").is_none_or(|v| !v.truthy()) || is_codex_vm(&jv) {
        return false;
    }
    if status_of(vm) != "running" {
        return false;
    }
    if migrating(vm) {
        return false;
    }
    resolve_kernel_dataplane(&jv, routing) == Some("crag")
        && resolve_crag_kernel_version(&jv, routing) == Some("v2")
}

/// `isCragZombieGuardSchedulable(vm, { ignoreMaintenanceHold })`.
pub fn is_zombie_guard_schedulable(vm: &JsObject, ignore_maintenance_hold: bool) -> bool {
    if vm.get("schedule_off") == Some(&JsValue::Bool(true))
        || vm.get("unschedulable").is_some_and(JsValue::truthy)
    {
        return false;
    }
    if let Some(h) = vm.get("schedule_hold").filter(|h| h.truthy()) {
        let maint = h.get("reason").and_then(JsValue::as_str) == Some("maintenance");
        if !(ignore_maintenance_hold && maint) {
            return false;
        }
    }
    true
}

fn egress_fingerprint(vm: &JsObject) -> Option<String> {
    let p = vm.get("proxy").filter(|p| p.truthy())?;
    let f = |k: &str| p.get(k).cloned().unwrap_or(JsValue::Null);
    Some(vm2_slot::jscompat_local::json::stringify(&JsValue::Array(
        vec![f("id"), f("host"), f("port"), f("url")],
    )))
}

/// What the recover path reports (`recoverSlot` result fields the guard reads).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoverOutcome {
    pub ok: bool,
    pub code: Option<String>,
    /// `report.ok === true`.
    pub report_ok: bool,
    /// First failed step `(id, code)`.
    pub failed_step: Option<(String, Option<String>)>,
    pub first_failure: Option<String>,
    /// `verifyAfter` ran inside the recover (with this result).
    pub post_verify: Option<Result<u64, String>>,
}

/// Pre-stop / post-check callbacks handed to the recover path.
pub type BeforeStop =
    Box<dyn FnOnce(Option<JsObject>) -> BoxFut<'static, Result<(), String>> + Send>;
pub type VerifyAfter =
    Box<dyn FnOnce(Option<JsObject>) -> BoxFut<'static, Result<u64, String>> + Send>;

/// The 恢复服务 path for a guard cycle (vm2-slot `SlotCmd::Recover { internal: true }` with
/// `clearUnschedulable: false`, on the slot queue, re-checking target and schedulability).
pub trait GuardRecover: Send + Sync {
    fn recover<'a>(
        &'a self,
        vm: &'a JsObject,
        reason: &'a str,
        before_stop: BeforeStop,
        verify_after: VerifyAfter,
    ) -> BoxFut<'a, RecoverOutcome>;
    /// `markUnschedulable(id, 'maintenance_failed', detail)`.
    fn park(&self, vm_id: &str, code: &str, detail: Value);
    /// `dispatchNotify(...)` when notifications are on.
    fn notify(&self, _title: String, _text: String) {}
    /// `vmLockBusy(path)`: the slot queue is busy.
    fn lock_busy(&self, _vm_id: &str) -> bool {
        false
    }
    /// `rustKernelHealth(slotExec(...), { timeoutMs: 2000 })`.
    fn native_health<'a>(&'a self, vm: &'a JsObject) -> BoxFut<'a, Option<Value>>;
}

pub struct ZombieGuard {
    pub records: Arc<dyn SlotRecords>,
    pub shell: Arc<dyn SlotShell>,
    pub recover: Arc<dyn GuardRecover>,
    pub scheduler: Arc<dyn SchedulerHooks>,
    pub faults: Arc<KernelFaults>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    /// `postScanRetryDelayMs`.
    pub post_scan_retry_ms: u64,
    last_cycle_at: Mutex<HashMap<String, i64>>,
}

/// One tick row (`{ id, action, reason, ok, code }`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ZombieRow {
    pub id: String,
    pub action: &'static str,
    pub reason: Option<String>,
    pub ok: Option<bool>,
    pub code: Option<String>,
    cycled: bool,
}

impl ZombieRow {
    fn skip(id: &str, reason: &str) -> Self {
        Self {
            id: id.into(),
            action: "skip",
            reason: Some(reason.into()),
            ok: None,
            code: None,
            cycled: false,
        }
    }
}

impl ZombieGuard {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        records: Arc<dyn SlotRecords>,
        shell: Arc<dyn SlotShell>,
        recover: Arc<dyn GuardRecover>,
        scheduler: Arc<dyn SchedulerHooks>,
        faults: Arc<KernelFaults>,
        log: Arc<dyn ActionLog>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
        post_scan_retry_ms: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            records,
            shell,
            recover,
            scheduler,
            faults,
            log,
            now,
            post_scan_retry_ms,
            last_cycle_at: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> ZombieConfig {
        ZombieConfig::normalize(self.records.routing().get("crag_zombie_guard"))
    }

    /// `scanSlotZombies(vm, { timeoutMs })`.
    pub async fn scan(&self, vm: &JsObject, timeout_ms: u64) -> Option<ZombieScan> {
        let id = vm_id(vm);
        let r = self.scan_inner(vm, timeout_ms).await;
        self.log.log(format!(
            "scan {id} {}",
            r.as_ref()
                .map_or("null".to_string(), |s| s.zombies.to_string())
        ));
        r
    }

    async fn scan_inner(&self, vm: &JsObject, timeout_ms: u64) -> Option<ZombieScan> {
        if self.shell.native_host(vm) {
            return None;
        }
        let jv = JsValue::Object(vm.clone());
        let argv: Vec<String> = vec![
            "/bin/sh".into(),
            "-c".into(),
            ZOMBIE_SCAN_SCRIPT.into(),
            "scan".into(),
        ];
        let opts = SlotExecOpts {
            user: is_kvm_runtime(&jv).then(|| "0".to_string()),
            ..SlotExecOpts::default()
        };
        let (cmd, user) = slot_exec_cmd(&jv, &argv, &opts);
        match self.shell.exec_capture(vm, cmd, user, timeout_ms).await {
            Ok((0, stdout)) => parse_zombie_scan(&stdout),
            _ => None,
        }
    }

    fn report_failure(&self, vm: &JsObject, code: &str, detail: Value) {
        let id = vm_id(vm);
        self.log.log(format!("park {id} {code}"));
        tracing::warn!(vm = %id, "crag-zombie-guard maintenance failed ({code}); slot left unschedulable");
        let mut d = serde_json::Map::new();
        d.insert("code".into(), Value::String(code.into()));
        if let Value::Object(m) = detail {
            d.extend(m);
        }
        self.recover.park(&id, code, Value::Object(d));
        let name = vm
            .get("name")
            .filter(|v| v.truthy())
            .map(JsValue::to_js_string)
            .unwrap_or_else(|| id.clone());
        self.recover.notify(
            format!("CRAG 槽位自动维护失败：{name}"),
            format!("槽位 {name}（{id}）僵尸进程自动重启后检查未通过（{code}），已设为不可调度，请在面板「恢复服务」后确认。"),
        );
    }

    async fn check_vm(
        self: &Arc<Self>,
        cfg: &ZombieConfig,
        vm: &JsObject,
        routing: &JsValue,
    ) -> ZombieRow {
        let id = vm_id(vm);
        let at = (self.now)();
        if !is_zombie_guard_schedulable(vm, false) {
            return ZombieRow::skip(&id, "not_schedulable");
        }
        if let Some(prev) = self.last_cycle_at.lock().get(&id) {
            if at - prev < cfg.cooldown_sec as i64 * 1000 {
                return ZombieRow::skip(&id, "cooldown");
            }
        }
        if self.recover.lock_busy(&id) {
            return ZombieRow::skip(&id, "locked");
        }
        if self.scheduler.inflight(&id) > 0 {
            return ZombieRow::skip(&id, "inflight");
        }
        let faulted = cfg.restart_on_kernel_fault && self.faults.has(&id);
        let counts = self.scan(vm, cfg.scan_timeout_ms).await;
        let over = counts.as_ref().map_or(0, |c| c.zombies) >= cfg.zombie_threshold;
        if !over && !faulted {
            return ZombieRow::skip(
                &id,
                if counts.is_some() {
                    "below_threshold"
                } else {
                    "scan_unavailable"
                },
            );
        }
        let busy = native_kernel_busy(self.recover.native_health(vm).await.as_ref());
        if busy == Some(true) {
            return ZombieRow::skip(&id, "native_busy");
        }
        if busy.is_none() && !faulted {
            return ZombieRow::skip(&id, "native_unknown");
        }
        if self.scheduler.inflight(&id) > 0 {
            return ZombieRow::skip(&id, "inflight");
        }
        let reason = if over {
            format!("zombies={}", counts.as_ref().map_or(0, |c| c.zombies))
        } else {
            "kernel_fault".to_string()
        };
        self.log.log(format!("recover {id} {reason}"));
        self.last_cycle_at.lock().insert(id.clone(), at);
        let egress_before = Arc::new(Mutex::new(egress_fingerprint(vm)));

        let me = self.clone();
        let vm_b = vm.clone();
        let routing_b = routing.clone();
        let eb = egress_before.clone();
        let before_stop: BeforeStop = Box::new(move |fresh: Option<JsObject>| {
            Box::pin(async move {
                let current = fresh.or_else(|| me.records.get(&vm_id(&vm_b)));
                if let Some(cur) = &current {
                    if !is_zombie_guard_target(cur, &routing_b) {
                        return Err("target_changed".into());
                    }
                    if !is_zombie_guard_schedulable(cur, true) {
                        return Err("slot_state_changed".into());
                    }
                    *eb.lock() = egress_fingerprint(cur);
                }
                let target = current.unwrap_or(vm_b.clone());
                let busy = native_kernel_busy(me.recover.native_health(&target).await.as_ref());
                if busy == Some(true) {
                    return Err("native_busy".into());
                }
                if busy.is_none() && !faulted {
                    return Err("native_unknown".into());
                }
                if me.scheduler.inflight(&vm_id(&vm_b)) > 0 {
                    return Err("inflight".into());
                }
                Ok(())
            })
        });
        let me2 = self.clone();
        let vm_a = vm.clone();
        let reason_a = reason.clone();
        let eb2 = egress_before.clone();
        let cfg_a = cfg.clone();
        let verify_after: VerifyAfter = Box::new(move |after: Option<JsObject>| {
            Box::pin(async move { me2.post_checks(&cfg_a, &vm_a, after, &reason_a, &eb2).await })
        });
        let res = self
            .recover
            .recover(vm, &reason, before_stop, verify_after)
            .await;
        if !res.ok && res.code.as_deref() != Some("recover_threw") {
            self.last_cycle_at.lock().remove(&id);
            tracing::warn!(vm = %id, "crag-zombie-guard cycle refused ({:?}); will retry later", res.code);
            return ZombieRow {
                id,
                action: "refused",
                reason: res.code,
                ok: None,
                code: None,
                cycled: false,
            };
        }
        let cycled = ZombieRow {
            id: id.clone(),
            action: "cycled",
            reason: Some(reason.clone()),
            ok: None,
            code: None,
            cycled: true,
        };
        if !res.ok || !res.report_ok {
            let step_code = res
                .failed_step
                .as_ref()
                .and_then(|s| s.1.clone())
                .or(res.first_failure.clone())
                .or(res.code.clone())
                .unwrap_or_else(|| "recover_failed".into());
            let step = res.failed_step.as_ref().map(|s| s.0.clone());
            self.report_failure(
                vm,
                "recover_failed",
                serde_json::json!({ "step": step, "step_code": step_code, "trigger": reason }),
            );
            return ZombieRow {
                ok: Some(false),
                code: Some("recover_failed".into()),
                ..cycled
            };
        }
        let outcome = match res.post_verify {
            Some(r) => r,
            None => {
                self.post_checks(cfg, vm, None, &reason, &egress_before)
                    .await
            }
        };
        match outcome {
            Ok(_) => ZombieRow {
                ok: Some(true),
                ..cycled
            },
            Err(code) => ZombieRow {
                ok: Some(false),
                code: Some(code),
                ..cycled
            },
        }
    }

    async fn post_checks(
        &self,
        cfg: &ZombieConfig,
        vm: &JsObject,
        after: Option<JsObject>,
        reason: &str,
        egress_before: &Mutex<Option<String>>,
    ) -> Result<u64, String> {
        let id = vm_id(vm);
        let after = after
            .or_else(|| self.records.get(&id))
            .unwrap_or_else(|| vm.clone());
        if egress_fingerprint(&after) != *egress_before.lock() {
            self.report_failure(
                vm,
                "egress_changed",
                serde_json::json!({ "trigger": reason }),
            );
            return Err("egress_changed".into());
        }
        let mut recheck = None;
        for attempt in 0..2 {
            recheck = self.scan(&after, cfg.scan_timeout_ms).await;
            if recheck.is_some() {
                break;
            }
            if attempt == 0 && self.post_scan_retry_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.post_scan_retry_ms)).await;
            }
        }
        match recheck {
            Some(r) if r.gateway >= 1 && r.zombies < cfg.zombie_threshold => {
                tracing::warn!(vm = %id, "crag-zombie-guard power cycle ok; zombies now {}", r.zombies);
                Ok(r.zombies)
            }
            r => {
                self.report_failure(
                    vm,
                    "post_check_failed",
                    serde_json::json!({ "trigger": reason, "gateway": r.as_ref().map(|r| r.gateway), "zombies": r.as_ref().map(|r| r.zombies) }),
                );
                Err("post_check_failed".into())
            }
        }
    }

    /// `tick()`: at most one slot is cycled per tick.
    pub async fn tick(self: &Arc<Self>) -> Vec<ZombieRow> {
        let cfg = self.config();
        if !cfg.enabled {
            return Vec::new();
        }
        let routing = self.records.routing();
        let list = self.records.list();
        let mut rows = Vec::new();
        for vm in list
            .iter()
            .filter(|vm| is_zombie_guard_target(vm, &routing))
        {
            let row = self.check_vm(&cfg, vm, &routing).await;
            let stop = row.cycled;
            rows.push(row);
            if stop {
                break;
            }
        }
        rows
    }
}
