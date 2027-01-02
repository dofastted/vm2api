use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::Value;
use vm2_slot::engine::{resolve_crag_kernel_version, resolve_kernel_dataplane};
use vm2_slot::jscompat_local::json::{JsObject, JsValue};
use vm2_slot::kind::{is_codex_vm, is_kvm_runtime};
use vm2_slot::slot_exec::{SlotExecOpts, slot_exec_cmd};

use crate::common::{ActionLog, KernelFaults, hard_down, migrating, status_of, vm_id};
use crate::world::{BoxFut, SchedulerHooks, SlotRecords};
pub const NODE_SETUP_INTERVAL_MS: i64 = 60_000;
/// Escalating probe backoff when a slot's remote cluster node is offline/missing: 60s -> 5m -> 15m.
pub const OFFLINE_BACKOFF_STEPS_MS: [i64; 3] = [60_000, 300_000, 900_000];
/// Minimum interval between repeated WARN logs for the same unchanged offline reason (6 hours).
pub const OFFLINE_WARN_REPEAT_MS: i64 = 6 * 3_600_000;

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

pub trait SlotShell: Send + Sync {
    fn exec_detached<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
    ) -> BoxFut<'a, Result<(), String>>;
    fn exec_capture<'a>(
        &'a self,
        vm: &'a JsObject,
        cmd: Vec<String>,
        user: String,
        timeout_ms: u64,
    ) -> BoxFut<'a, Result<(i64, String), String>>;
    fn native_host(&self, _vm: &JsObject) -> bool {
        false
    }
    fn baked_kernel_setup(&self, _vm: &JsObject) -> Option<(Vec<String>, String)> {
        None
    }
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

pub fn is_cli_node_guard_target(vm: &JsObject, routing: &JsValue) -> bool {
    if vm.get("id").is_none_or(|v| !v.truthy()) || is_codex_vm(&JsValue::Object(vm.clone())) {
        return false;
    }
    if is_crag_v2_slot(vm, routing) {
        return false;
    }
    if status_of(vm) == "paused" {
        return false;
    }
    !hard_down(vm)
}

fn is_node_unreachable_error(err: &str) -> bool {
    err.contains("节点未连接")
        || err.contains("节点不存在")
        || err.contains("node_not_connected")
        || err.contains("node_not_found")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OfflineBackoffState {
    reason: String,
    streak: u32,
    suppressed_ticks: u64,
    next_probe_at_ms: i64,
    last_warn_at_ms: i64,
}

pub struct CliNodeGuard {
    pub records: Arc<dyn SlotRecords>,
    pub shell: Arc<dyn SlotShell>,
    pub log: Arc<dyn ActionLog>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    setup_at: Mutex<HashMap<String, i64>>,
    offline: Mutex<HashMap<String, OfflineBackoffState>>,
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
            offline: Mutex::new(HashMap::new()),
        })
    }

    fn should_skip_offline(&self, id: &str, now: i64) -> bool {
        let mut map = self.offline.lock();
        if let Some(st) = map.get_mut(id).filter(|st| now < st.next_probe_at_ms) {
            st.suppressed_ticks = st.suppressed_ticks.saturating_add(1);
            return true;
        }
        false
    }

    fn record_offline_error(&self, id: &str, err: &str, now: i64) -> (bool, u64, i64) {
        let mut map = self.offline.lock();
        let prev = map.get(id).cloned();
        let streak = prev.as_ref().map_or(1, |p| p.streak.saturating_add(1));
        let idx = (streak.saturating_sub(1) as usize).min(OFFLINE_BACKOFF_STEPS_MS.len() - 1);
        let backoff_ms = OFFLINE_BACKOFF_STEPS_MS[idx];
        let next_probe_at_ms = now.saturating_add(backoff_ms);
        let should_warn = prev.as_ref().is_none_or(|p| {
            p.reason != err || now.saturating_sub(p.last_warn_at_ms) >= OFFLINE_WARN_REPEAT_MS
        });
        let (suppressed_out, next_state) = if should_warn {
            let suppressed = prev.as_ref().map_or(0, |p| p.suppressed_ticks);
            (
                suppressed,
                OfflineBackoffState {
                    reason: err.to_string(),
                    streak,
                    suppressed_ticks: 0,
                    next_probe_at_ms,
                    last_warn_at_ms: now,
                },
            )
        } else {
            let p = prev.unwrap();
            (
                0,
                OfflineBackoffState {
                    reason: p.reason,
                    streak,
                    suppressed_ticks: p.suppressed_ticks.saturating_add(1),
                    next_probe_at_ms,
                    last_warn_at_ms: p.last_warn_at_ms,
                },
            )
        };
        map.insert(id.to_string(), next_state);
        (should_warn, suppressed_out, backoff_ms)
    }

    fn clear_offline(&self, id: &str) {
        if let Some(prev) = self.offline.lock().remove(id) {
            tracing::info!(
                vm = %id,
                suppressed_ticks = prev.suppressed_ticks,
                prev_reason = %prev.reason,
                "cli-node-guard 节点已恢复连接"
            );
        }
    }

    fn handle_exec_err(&self, id: &str, stage: &str, err: &str) {
        if is_node_unreachable_error(err) {
            let now = (self.now)();
            let (should_warn, suppressed, backoff_ms) = self.record_offline_error(id, err, now);
            if should_warn {
                tracing::warn!(
                    vm = %id,
                    stage,
                    backoff_sec = backoff_ms / 1000,
                    suppressed_ticks = suppressed,
                    "cli-node-guard {err}"
                );
            }
        } else {
            self.clear_offline(id);
            if stage.is_empty() {
                tracing::warn!(vm = %id, "cli-node-guard {err}");
            } else {
                tracing::warn!(vm = %id, "cli-node-guard {stage} {err}");
            }
        }
    }

    pub async fn tick(&self) {
        let tokens: Vec<String> = self
            .shell
            .live_tokens()
            .into_iter()
            .filter(|t| !t.is_empty())
            .collect();
        let routing = self.records.routing();
        let list = self.records.list();
        let live_ids: HashSet<String> = list.iter().map(|vm| vm_id(vm)).collect();
        for vm in list
            .iter()
            .filter(|vm| is_cli_node_guard_target(vm, &routing))
        {
            let id = vm_id(vm);
            if self.shell.native_host(vm) {
                continue;
            }
            if self.should_skip_offline(&id, (self.now)()) {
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
                self.handle_exec_err(&id, "", &e);
                continue;
            }
            self.clear_offline(&id);
            if !is_kvm_runtime(&jv) {
                if let Some((cmd, user)) = self.shell.baked_kernel_setup(vm) {
                    let now = (self.now)();
                    let due = now - self.setup_at.lock().get(&id).copied().unwrap_or(0)
                        >= NODE_SETUP_INTERVAL_MS;
                    if due {
                        if let Err(e) = self.shell.exec_detached(vm, cmd, user).await {
                            self.handle_exec_err(&id, "setup", &e);
                            continue;
                        }
                        self.setup_at.lock().insert(id, (self.now)());
                    }
                }
            }
        }
        self.offline.lock().retain(|k, _| live_ids.contains(k));
        self.setup_at.lock().retain(|k, _| live_ids.contains(k));
    }
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoverOutcome {
    pub ok: bool,
    pub code: Option<String>,
    pub report_ok: bool,
    pub failed_step: Option<(String, Option<String>)>,
    pub first_failure: Option<String>,
    pub post_verify: Option<Result<u64, String>>,
}

pub type BeforeStop =
    Box<dyn FnOnce(Option<JsObject>) -> BoxFut<'static, Result<(), String>> + Send>;
pub type VerifyAfter =
    Box<dyn FnOnce(Option<JsObject>) -> BoxFut<'static, Result<u64, String>> + Send>;

pub trait GuardRecover: Send + Sync {
    fn recover<'a>(
        &'a self,
        vm: &'a JsObject,
        reason: &'a str,
        before_stop: BeforeStop,
        verify_after: VerifyAfter,
    ) -> BoxFut<'a, RecoverOutcome>;
    fn park(&self, vm_id: &str, code: &str, detail: Value);
    fn notify(&self, _title: String, _text: String) {}
    fn lock_busy(&self, _vm_id: &str) -> bool {
        false
    }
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
    pub post_scan_retry_ms: u64,
    last_cycle_at: Mutex<HashMap<String, i64>>,
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::VecLog;
    use crate::world::PatchFn;
    use std::sync::atomic::{AtomicI64, Ordering};

    struct FakeRecords {
        vms: Mutex<Vec<Arc<JsObject>>>,
        routing: Arc<JsValue>,
    }

    impl FakeRecords {
        fn new(vms: Vec<JsObject>) -> Arc<Self> {
            Arc::new(Self {
                vms: Mutex::new(vms.into_iter().map(Arc::new).collect()),
                routing: Arc::new(JsValue::Object(JsObject::new())),
            })
        }

        fn set(&self, vms: Vec<JsObject>) {
            *self.vms.lock() = vms.into_iter().map(Arc::new).collect();
        }
    }

    impl SlotRecords for FakeRecords {
        fn list(&self) -> Arc<Vec<Arc<JsObject>>> {
            Arc::new(self.vms.lock().clone())
        }
        fn get(&self, _id: &str) -> Option<JsObject> {
            None
        }
        fn patch<'a>(&'a self, _id: &'a str, _f: PatchFn) -> BoxFut<'a, Option<JsObject>> {
            Box::pin(async { None })
        }
        fn run_serial<'a>(&'a self, _id: &'a str, _job: BoxFut<'static, ()>) -> BoxFut<'a, bool> {
            Box::pin(async { false })
        }
        fn pending_deletes(&self) -> Vec<String> {
            Vec::new()
        }
        fn routing(&self) -> Arc<JsValue> {
            Arc::clone(&self.routing)
        }
    }

    struct FakeShell {
        responses: Mutex<HashMap<String, Result<(), String>>>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeShell {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(HashMap::new()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn set_result(&self, vm_id: &str, res: Result<(), String>) {
            self.responses.lock().insert(vm_id.to_string(), res);
        }

        fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.lock())
        }
    }

    impl SlotShell for FakeShell {
        fn exec_detached<'a>(
            &'a self,
            vm: &'a JsObject,
            _cmd: Vec<String>,
            _user: String,
        ) -> BoxFut<'a, Result<(), String>> {
            let id = vm_id(vm);
            Box::pin(async move {
                self.calls.lock().push(id.clone());
                self.responses.lock().get(&id).cloned().unwrap_or(Ok(()))
            })
        }

        fn exec_capture<'a>(
            &'a self,
            _vm: &'a JsObject,
            _cmd: Vec<String>,
            _user: String,
            _timeout_ms: u64,
        ) -> BoxFut<'a, Result<(i64, String), String>> {
            Box::pin(async { Ok((0, String::new())) })
        }
    }

    fn mk_vm(id: &str, status: &str) -> JsObject {
        let mut obj = JsObject::new();
        obj.set("id".to_string(), JsValue::String(id.to_string()));
        obj.set("status".to_string(), JsValue::String(status.to_string()));
        obj
    }

    #[test]
    fn paused_slot_is_skipped_by_cli_node_guard_without_changing_hard_down() {
        let routing = JsValue::Object(JsObject::new());
        let paused = mk_vm("vm-paused", "paused");
        let running = mk_vm("vm-running", "running");
        let stopped = mk_vm("vm-stopped", "stopped");

        assert!(!is_cli_node_guard_target(&paused, &routing));
        assert!(is_cli_node_guard_target(&running, &routing));
        assert!(!is_cli_node_guard_target(&stopped, &routing));
        // Shared `hard_down` stays untouched for watchdog/reaper compatibility.
        assert!(!hard_down(&paused));
        assert!(hard_down(&stopped));
    }

    #[tokio::test]
    async fn offline_node_backs_off_and_recovers_immediately_on_reconnect() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let now_fn = {
            let n = Arc::clone(&now);
            Arc::new(move || n.load(Ordering::Relaxed))
        };
        let records = FakeRecords::new(vec![
            mk_vm("vm-paused", "paused"),
            mk_vm("vm-offline", "running"),
            mk_vm("vm-online", "running"),
        ]);
        let shell = FakeShell::new();
        shell.set_result("vm-offline", Err("节点未连接（backoff）".to_string()));
        shell.set_result("vm-online", Ok(()));
        let log = Arc::new(VecLog::default());
        let guard = CliNodeGuard::new(records.clone(), shell.clone(), log.clone(), now_fn);

        // Tick 1 at t=0: paused skipped, offline + online probed; offline enters 60s backoff.
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-offline", "vm-online"]);

        // Tick 2 at t+15s: offline skipped during 60s backoff, online still probed every 15s.
        now.fetch_add(15_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-online"]);

        // Tick 3 at t+60s: offline due again, fails -> escalates to 300s (5m) backoff.
        now.fetch_add(45_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-offline", "vm-online"]);

        // Tick 4 at t+60s+299s: still skipped under 300s backoff.
        now.fetch_add(299_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-online"]);

        // Tick 5 at t+60s+300s: due again, fails -> escalates to 900s (15m) cap.
        now.fetch_add(1_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-offline", "vm-online"]);
        assert_eq!(
            guard
                .offline
                .lock()
                .get("vm-offline")
                .unwrap()
                .next_probe_at_ms
                - now.load(Ordering::Relaxed),
            900_000
        );

        // Tick 6 at +900s: node reconnects -> offline state cleared, next 15s tick probes normally.
        shell.set_result("vm-offline", Ok(()));
        now.fetch_add(900_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-offline", "vm-online"]);
        assert!(!guard.offline.lock().contains_key("vm-offline"));

        now.fetch_add(15_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-offline", "vm-online"]);

        // Deleted VMs are pruned from internal state.
        shell.set_result("vm-offline", Err("节点不存在".to_string()));
        guard.tick().await;
        assert!(guard.offline.lock().contains_key("vm-offline"));
        records.set(vec![mk_vm("vm-online", "running")]);
        guard.tick().await;
        assert!(!guard.offline.lock().contains_key("vm-offline"));
    }

    #[test]
    fn offline_warning_is_edge_triggered_and_repeats_after_six_hours_or_reason_change() {
        let now = Arc::new(AtomicI64::new(10_000));
        let records = FakeRecords::new(vec![]);
        let shell = FakeShell::new();
        let log = Arc::new(VecLog::default());
        let guard = CliNodeGuard::new(
            records,
            shell,
            log,
            Arc::new(move || now.load(Ordering::Relaxed)),
        );

        // First disconnect warns immediately with 60s backoff.
        assert_eq!(
            guard.record_offline_error("vm-1", "节点未连接（backoff）", 10_000),
            (true, 0, 60_000)
        );
        // Same reason within 6h does not re-warn; escalates to 300s.
        assert_eq!(
            guard.record_offline_error("vm-1", "节点未连接（backoff）", 70_000),
            (false, 0, 300_000)
        );
        // Reason changes -> warns immediately with suppressed count.
        assert_eq!(
            guard.record_offline_error("vm-1", "节点未连接（error）", 370_000),
            (true, 1, 900_000)
        );
        // Same reason after 6h -> warns again.
        assert_eq!(
            guard.record_offline_error(
                "vm-1",
                "节点未连接（error）",
                370_000 + OFFLINE_WARN_REPEAT_MS
            ),
            (true, 0, 900_000)
        );
    }

    #[tokio::test]
    async fn non_disconnect_exec_errors_keep_normal_cadence() {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let now_fn = {
            let n = Arc::clone(&now);
            Arc::new(move || n.load(Ordering::Relaxed))
        };
        let records = FakeRecords::new(vec![mk_vm("vm-err", "running")]);
        let shell = FakeShell::new();
        shell.set_result("vm-err", Err("docker exec exit 137".to_string()));
        let guard = CliNodeGuard::new(records, shell.clone(), Arc::new(VecLog::default()), now_fn);

        guard.tick().await;
        assert!(!guard.offline.lock().contains_key("vm-err"));
        now.fetch_add(15_000, Ordering::Relaxed);
        guard.tick().await;
        assert_eq!(shell.take_calls(), vec!["vm-err", "vm-err"]);
    }
}
