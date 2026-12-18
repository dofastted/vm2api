//! The slot kernel supervisor (`src/lib/transport/rust-kernel-supervisor.mjs`):
//! `restartRustKernel` / `ensureRustKernel(force)` for local and node Docker or KVM slots,
//! `cancelRustKernelStart`, and the health wait — over the slot's own Docker
//! host and vm2-kernelops' kernel health client.
//!
//! In order (`launchRustKernel` :1309, `startKvmGuestKernel` :1079):
//! * Docker: pid-1 kernel → `docker restart <slot>`; otherwise kill the old dataplane processes
//!   (by `/proc/*/exe`, never `pkill -f`), retire the legacy telemetry sender, remove a host-owned
//!   kernel socket, then `docker exec -d <slot> [kin-kernel-cpu wrapper] kin-kernel
//!   --gateway-worker --config /run/kin/kernel.json` with the launch env;
//! * legacy KVM: CRAG license projection (caller), AppArmor prep (`kin-crag-apparmor`), retire,
//!   kill, `systemctl restart kin-kernel.service`;
//! * custom-erofs KVM: wait for the guest agent, project the license, sync slot files and wait
//!   for any signaled crag-v2 PID to exit before accepting health;
//! * then wait for `/health` (`runtimeReady`) or the process to die (Docker, after 1.2 s).
//!
//! Nothing here creates, recreates or removes a container.

use crate::crag::SlotAgentRpc;
use crate::host::{DockerHosts, SlotDocker, node_id};
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;
use vm2_kernelops::health::{HealthOpts, KernelExec, kernel_paths, process_up, reachable};
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsValue, js_string_to_number};
use vm2_slot::json_bridge::from_serde;
use vm2_slot::kind::ModeOpts;
use vm2_slot::slot_agent::{
    AgentClient, AgentReply, AgentRpc, CallOpts, sync_custom_kvm_slot_files_in,
};
use vm2_slot::slot_exec::{SlotExecOpts, SlotRun, cli_view, slot_exec_container};

/// `RETIRE_RAN_MARKER`.
pub const RETIRE_RAN_MARKER: &str = "kin-retire:ran";

/// `RETIRE_LEGACY_TELEMETRY` (slot-process-status.mjs:32-49).
pub const RETIRE_LEGACY_TELEMETRY: &str = r#"
set -eu
printf 'kin-retire:ran\n'
legacy_pids() { ps -eo pid,args | awk '$2 ~ /(^|\/)kin-worker$/ && $3 == "telemetry" {print $1}'; }
pids=$(legacy_pids)
for pid in $pids; do
  case "$pid" in ''|*[!0-9]*) exit 1;; esac
  command=$(tr '\000' ' ' < /proc/$pid/cmdline 2>/dev/null || true)
  case "$command" in *kin-worker\ telemetry\ --config\ *) kill -TERM "$pid";; *) exit 1;; esac
done
attempt=0
while [ -n "$(legacy_pids)" ]; do
  attempt=$((attempt + 1))
  [ "$attempt" -lt 20 ] || exit 1
  sleep 0.1
done
printf '{"ok":true}\n'
"#;

/// The `killWrapDataplane` script (rust-kernel-supervisor.mjs:572-589).
pub const KILL_WRAP_DATAPLANE: &str = concat!(
    "for d in /proc/[0-9]*; do\n",
    "  exe=$(readlink \"$d/exe\" 2>/dev/null || true)\n",
    "  case \"$exe\" in */qemu-*) exe=$(tr \"\\000\" \"\\n\" < \"$d/cmdline\" 2>/dev/null | sed -n 2p) ;; esac\n",
    "  case \"$exe\" in */.kin/crag-v2/crag-v2)\n",
    "    case \"$(tr \"\\000\" \" \" < \"$d/cmdline\" 2>/dev/null)\" in *\" --internal-execution-guard \"*) continue ;; esac ;;\n",
    "  esac\n",
    "  case \"$exe\" in\n",
    "    */.kin/crag-v2/*|*/.kin/cli-node*|*/.kin/kin-kernel*|*/.kin/glibc239/ld-linux*|*/.kin/glibc239/arm64/ld-linux*|/opt/kin/cli-node*|/opt/kin/kin-kernel*|/opt/kin/glibc239/ld-linux*|/opt/kin/glibc239/arm64/ld-linux*)\n",
    "      kill -KILL \"${d#/proc/}\" 2>/dev/null || true\n",
    "  esac\n",
    "done\n",
    "true",
);

/// `CONTAINER_KERNEL_CONFIG`.
pub const CONTAINER_KERNEL_CONFIG: &str = concat!("/run", "/kin/kernel.json");
const WEDGED_READY_WAIT_MS: u64 = 3000;

/// `buildKernelLaunchEnv(env)`.
pub fn build_kernel_launch_env(env: &SlotEnv) -> Vec<String> {
    let mut v = vec![
        "KIN_SUBMIT_WAIT_MS=30000".to_owned(),
        "KIN_SLOT_MAX_LIFETIME_SECS=604800".to_owned(),
    ];
    let spec = env.trimmed("CRAG_PROTOCOL_SPEC_PATH");
    if !spec.is_empty() {
        v.push(format!("CRAG_PROTOCOL_SPEC_PATH={spec}"));
    }
    v
}

/// The `reason` of a refused kernel launch (rust-kernel-supervisor.mjs:1393-1399).
pub fn launch_failure_reason(error: &str) -> &'static str {
    let low = error.to_lowercase();
    if low.contains("no such container") || low.contains("not running") {
        "container_unavailable"
    } else if low.contains("no such file") || low.contains("executable file not found") {
        "kernel_mount_missing"
    } else {
        "start_failed"
    }
}

#[cfg(test)]
#[path = "kernel_tests.rs"]
mod tests;

/// `kvmBootBudget(vm, timeoutMs)`.
pub fn kvm_boot_budget(vm: &Value, timeout_ms: u64) -> u64 {
    let accel = vm
        .get("runtime")
        .and_then(|r| r.get("accel"))
        .and_then(Value::as_str);
    let budget = if accel == Some("kvm") {
        120_000
    } else {
        480_000
    };
    timeout_ms.max(budget)
}

/// `runtimeReady(health, allowMissingCredential)`.
pub fn runtime_ready(h: &Value, allow_missing_credential: bool) -> bool {
    if !allow_missing_credential {
        return reachable(h);
    }
    if !process_up(h) || h.get("healthy") == Some(&Value::Bool(false)) {
        return false;
    }
    h.get("cli_pid")
        .and_then(Value::as_f64)
        .is_some_and(|p| p > 0.0)
        || h.get("execution_mode").and_then(Value::as_str) == Some("v2_process_pool")
        || h.get("transport").and_then(Value::as_str) == Some("headless_bridge")
        || vm2_slot::engine::is_headless_bridge_caps(Some(&from_serde(
            h.get("capabilities").unwrap_or(&Value::Null),
        )))
}

/// `{ ok, reason?, error?, health? }` of a kernel start.
pub type KernelResult = Value;

/// The options of `launchRustKernel` (rust-kernel-supervisor.mjs:1309) the launch itself reads.
#[derive(Clone, Debug, Default)]
pub struct LaunchOpts {
    pub timeout_ms: u64,
    pub allow_missing_credential: bool,
    /// `restartRustKernel` (kill first, never wait for a booting kernel).
    pub force: bool,
    /// Cold boot of a CRAG v2 KVM guest: AppArmor must be prepared even when the kernel answers.
    pub prepare_guest_apparmor: bool,
    /// `rustKernelProcessUp(existing) && !rustKernelReachable(existing) && !occupied`.
    pub wedged: bool,
    /// `wrapNewerThanKernel` (a newer wrap is installed: relaunch without waiting).
    pub stale_wrap: bool,
    /// kernel.json slot count differs from the expected one (relaunch without waiting).
    pub slot_mismatch: bool,
}

fn fail(reason: &str, error: Option<String>) -> KernelResult {
    let mut o = json!({ "ok": false, "reason": reason });
    if let Some(e) = error {
        o["error"] = json!(e);
    }
    o
}

fn agent_failure(reply: &AgentReply, reason: &str, message: &str) -> KernelResult {
    let error = reply.error();
    let detail = reply.message();
    fail(
        if error.is_empty() { reason } else { &error },
        Some(if detail.is_empty() {
            message.into()
        } else {
            detail
        }),
    )
}

fn agent_status_opts() -> CallOpts {
    CallOpts {
        timeout_ms: Some(2500),
        ..Default::default()
    }
}

fn retryable_agent_status(reply: &AgentReply) -> bool {
    matches!(
        reply.error().as_str(),
        "agent_unreachable" | "agent_timeout" | "agent_eof" | "agent_transport_error"
    )
}

fn agent_pid(reply: &AgentReply, field: &str) -> f64 {
    match reply.result().and_then(|result| result.get(field)) {
        Some(JsValue::Number(pid)) => *pid,
        Some(JsValue::String(pid)) => js_string_to_number(pid),
        Some(JsValue::Bool(true)) => 1.0,
        _ => 0.0,
    }
}

fn valid_pid(pid: f64) -> bool {
    pid.is_finite() && pid > 0.0 && pid.fract() == 0.0
}

async fn wait_crag_restart<R: AgentRpc>(
    client: &AgentClient<R>,
    old_pid: f64,
    deadline: Instant,
    cancelled: &AtomicBool,
) -> Result<(), KernelResult> {
    let exit_budget = deadline
        .saturating_duration_since(Instant::now())
        .clamp(Duration::from_millis(200), Duration::from_secs(5));
    let exit_deadline = Instant::now() + exit_budget;
    let opts = agent_status_opts();
    while !cancelled.load(Ordering::SeqCst) {
        let status = client.status(&opts).await;
        if cancelled.load(Ordering::SeqCst) {
            break;
        }
        if status.ok() {
            if agent_pid(&status, "crag_pid") != old_pid {
                return Ok(());
            }
        } else if !retryable_agent_status(&status) {
            return Err(agent_failure(
                &status,
                "crag_restart_failed",
                "KVM slot agent failed while waiting for crag-v2 restart",
            ));
        }
        if Instant::now() >= exit_deadline {
            return Err(fail(
                "crag_restart_timeout",
                Some(format!(
                    "Timed out waiting for guest crag-v2 pid {old_pid} to exit after SIGTERM"
                )),
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(fail("start_cancelled", None))
}

/// Hooks the supervisor needs from the rest of vm2d.
pub trait KernelHooks: Send + Sync {
    /// `host.syncRun(vm, slotDir)` (node slots: push run/ to the node; local: no-op).
    fn sync_run<'a>(&'a self, vm: &'a Value) -> crate::BoxFut<'a, Result<(), String>>;
    /// `publishKvmCragLicense(projectRoot, vm, { force: true })` for a KVM CRAG guest:
    /// `Ok(false)` = guest not running, `Err((code, message, retryable))`.
    fn publish_kvm_license<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<bool, (String, String, bool)>>;
    /// `clearKvmCragSubscription(projectRoot, vm)` for a non-CRAG local KVM guest.
    fn clear_kvm_subscription<'a>(
        &'a self,
        vm: &'a Value,
    ) -> crate::BoxFut<'a, Result<(), (String, String)>>;
    /// `checkCragLicense(projectRoot, vm, { inference: { dataplane } })` → `(ok, has_license,
    /// failure object)` (the start's license gate; `license` decides CRAG for KVM guests).
    fn check_license(&self, vm: &Value, dataplane: &str) -> Value;
    /// The kin-kernel-cpu wrapper script (`docker/kin-kvm/guest/kin-kernel-cpu`).
    fn kernel_cpu_script(&self) -> Option<String>;
    /// The KVM AppArmor guest script (`docker/kin-kvm/guest/kin-crag-apparmor`).
    fn apparmor_script(&self) -> Option<String>;
    /// `usesKernelCpuLimit({ ...vm, dataplane })`.
    fn uses_cpu_limit(&self, vm: &Value, dataplane: &str) -> bool {
        let mut v = vm.clone();
        if !dataplane.is_empty() {
            v["dataplane"] = json!(dataplane);
        }
        !vm2_slot::kind::is_codex_vm(&from_serde(&v))
            && vm2_slot::engine::resolve_kernel_dataplane(&from_serde(&v), &JsValue::Null)
                != Some("crag")
    }
    /// The rest of `reconcileCliHopRuntime` (`acceptNodeClaudeSetup` for a baked node slot,
    /// `setVmSchedulable` of a `paused` record) → the action names it took.
    fn after_start<'a>(&'a self, vm: &'a Value) -> crate::BoxFut<'a, Vec<String>> {
        let _ = vm;
        Box::pin(async { Vec::new() })
    }
    fn now_ms(&self) -> i64;
}

struct Start {
    cancelled: Arc<AtomicBool>,
}

/// Removes this start's own `starts` entry when the start ends — finished, failed or dropped.
struct StartMark<'a> {
    starts: &'a Mutex<HashMap<String, Start>>,
    id: String,
    cancelled: Arc<AtomicBool>,
}

impl Drop for StartMark<'_> {
    fn drop(&mut self) {
        let mut m = self.starts.lock();
        if m.get(&self.id)
            .is_some_and(|s| Arc::ptr_eq(&s.cancelled, &self.cancelled))
        {
            m.remove(&self.id);
        }
    }
}

/// The process's kernel starts (`starts` map): one control per slot.
pub struct KernelSupervisor {
    pub project_root: PathBuf,
    pub env: SlotEnv,
    pub docker: Arc<dyn DockerHosts>,
    pub hooks: Arc<dyn KernelHooks>,
    starts: Mutex<HashMap<String, Start>>,
}

fn vm_id(vm: &Value) -> String {
    vm.get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn read_kernel_config(path: Option<&PathBuf>) -> Value {
    path.and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}))
}

impl KernelSupervisor {
    pub fn new(
        project_root: PathBuf,
        env: SlotEnv,
        docker: Arc<dyn DockerHosts>,
        hooks: Arc<dyn KernelHooks>,
    ) -> Self {
        Self {
            project_root,
            env,
            docker,
            hooks,
            starts: Mutex::new(HashMap::new()),
        }
    }

    fn exec_of(&self, vm: &Value) -> KernelExec {
        KernelExec::new(&self.project_root, vm)
    }

    /// `rustKernelHealth(slotExec(...), { timeoutMs })`.
    pub async fn health(&self, vm: &Value, timeout_ms: u64) -> Value {
        vm2_kernelops::health::rust_kernel_health(
            &self.exec_of(vm),
            HealthOpts {
                timeout: Duration::from_millis(timeout_ms),
                require_internal_token: false,
            },
            self.hooks.now_ms() as f64,
        )
        .await
    }

    /// `rustKernelHealth(slotExec(...), { requireInternalToken: true })` (default timeout).
    pub async fn health_authenticated(&self, vm: &Value) -> Value {
        vm2_kernelops::health::rust_kernel_health(
            &self.exec_of(vm),
            HealthOpts {
                require_internal_token: true,
                ..HealthOpts::default()
            },
            self.hooks.now_ms() as f64,
        )
        .await
    }

    /// `starts.has(vmId)`: a kernel start of this process is in flight for the slot.
    pub fn starting(&self, id: &str) -> bool {
        self.starts.lock().contains_key(id)
    }

    /// `cancelRustKernelStart(vmId)`.
    pub fn cancel(&self, id: &str) -> bool {
        match self.starts.lock().get(id) {
            Some(s) => {
                s.cancelled.store(true, Ordering::SeqCst);
                true
            }
            None => false,
        }
    }

    /// `clusterProbeMs(exec, baseMs)`.
    fn probe_ms(vm: &Value, base: u64) -> u64 {
        if node_id(vm).is_some() {
            base.max(3000)
        } else {
            base
        }
    }

    async fn run(
        &self,
        docker: &SlotDocker,
        vm: &Value,
        argv: Vec<String>,
        opts: SlotExecOpts,
        timeout_ms: u64,
    ) -> vm2_slot::slot_exec::CliExecResult {
        let run = SlotRun {
            argv,
            opts,
            stdin: None,
            timeout: Duration::from_millis(timeout_ms),
            max_output: 1 << 20,
        };
        cli_view(&docker.run_in_slot(vm, &run).await, timeout_ms)
    }

    async fn kill_wrap_dataplane(&self, docker: &SlotDocker, vm: &Value) {
        let _ = self
            .run(
                docker,
                vm,
                vec!["sh".into(), "-c".into(), KILL_WRAP_DATAPLANE.into()],
                SlotExecOpts::default(),
                3000,
            )
            .await;
    }

    /// `retireLegacyTelemetryChecked`: one retry, fail open on transport errors.
    async fn retire_legacy_telemetry(
        &self,
        docker: &SlotDocker,
        vm: &Value,
    ) -> Result<(), KernelResult> {
        let argv = vec!["sh".into(), "-c".into(), RETIRE_LEGACY_TELEMETRY.into()];
        for _ in 0..2 {
            let r = self
                .run(docker, vm, argv.clone(), SlotExecOpts::default(), 5000)
                .await;
            if r.ok {
                return Ok(());
            }
            if r.code.is_some() && r.stdout.contains(RETIRE_RAN_MARKER) {
                return Err(fail(
                    "legacy_telemetry_stop_failed",
                    Some("Legacy telemetry process did not stop".into()),
                ));
            }
        }
        tracing::warn!(vm = %vm_id(vm), "[rust-kernel] legacy telemetry retire unverified; boot continues");
        Ok(())
    }

    /// `containerKernelIsPid1(container)` (Docker slots).
    async fn kernel_is_pid1(&self, docker: &SlotDocker, vm: &Value, container: &str) -> bool {
        if vm2_slot::kind::is_kvm_runtime(&from_serde(vm)) {
            return false;
        }
        let Ok(Some(doc)) = docker.inspect_container(container).await else {
            return false;
        };
        let exe = doc.get("Path").and_then(Value::as_str).unwrap_or("");
        if exe.contains("kin-kernel") || exe.ends_with("/crag-v2") || exe == "crag-v2" {
            return true;
        }
        // `REMOTE_CRAG_ENTRY` (slot-engine.mjs:46).
        if exe == concat!("/opt", "/kin-live/crag-kernel") {
            return true;
        }
        let mut argv = vec![exe.to_owned()];
        if let Some(a) = doc.get("Args").and_then(Value::as_array) {
            argv.extend(a.iter().filter_map(Value::as_str).map(str::to_owned));
        }
        argv.len() > 4
            && argv[0] == "/bin/sh"
            && argv[1] == "-c"
            && !argv[2].is_empty()
            && argv[3] == "kin-kernel-cpu"
            && (argv[4] == "kin-kernel" || argv[4].ends_with("/kin-kernel"))
    }

    async fn kernel_process_alive(&self, docker: &SlotDocker, vm: &Value, config: &Value) -> bool {
        let home = vm2_slot::kind::slot_home(&from_serde(vm), &ModeOpts::default(), &self.env);
        let bin = format!("{home}/.kin/kin-kernel");
        let probe = if config.get("dataplane").and_then(Value::as_str) == Some("crag")
            && config.get("crag_kernel_version").and_then(Value::as_str) == Some("v2")
        {
            [
                "for p in $(pidof crag-v2 2>/dev/null); do",
                "  case \"$(tr \"\\000\" \" \" < \"/proc/$p/cmdline\" 2>/dev/null)\" in",
                "    *\" --gateway-worker \"*) exit 0 ;;",
                "  esac",
                "done",
                "exit 1",
            ]
            .join("\n")
        } else {
            format!(
                "pgrep -f {bin}.bin >/dev/null || pgrep -f {bin} >/dev/null || pidof kin-kernel >/dev/null"
            )
        };
        self.run(
            docker,
            vm,
            vec!["sh".into(), "-c".into(), probe],
            SlotExecOpts::default(),
            Self::probe_ms(vm, 1500),
        )
        .await
        .ok
    }

    async fn wait_health(
        &self,
        vm: &Value,
        timeout_ms: u64,
        allow_missing: bool,
        cancelled: &AtomicBool,
        process_check: Option<(&SlotDocker, &Value)>,
    ) -> KernelResult {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(200));
        let started = Instant::now();
        let mut last = json!({ "ok": false, "reason": "not_ready" });
        let mut checked = false;
        while Instant::now() < deadline {
            if cancelled.load(Ordering::SeqCst) {
                return fail("start_cancelled", None);
            }
            last = self.health(vm, Self::probe_ms(vm, 400)).await;
            if runtime_ready(&last, allow_missing) {
                return json!({ "ok": true, "reason": "started_in_vm", "health": last });
            }
            if let Some((docker, config)) = process_check {
                if !checked && started.elapsed() >= Duration::from_millis(1200) {
                    checked = true;
                    if !self.kernel_process_alive(docker, vm, config).await {
                        let e = last
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("kernel process exited")
                            .to_owned();
                        return json!({ "ok": false, "reason": "start_failed", "error": e, "health": last });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        let e = last
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("rust kernel health timeout")
            .to_owned();
        json!({ "ok": false, "reason": "health_timeout", "health": last, "error": e })
    }

    /// `restartRustKernel(slotExec(projectRoot, vm), { timeoutMs })` → `ensureRustKernel(force)`.
    /// (`admitKernelLaunch` — the CRAG runtime admission — is the caller's: vm2-kernelops'
    /// `runtime_admission` / the lifecycle's start path wrap this call.)
    pub async fn restart(
        &self,
        vm: &Value,
        timeout_ms: u64,
        allow_missing_credential: bool,
    ) -> KernelResult {
        self.start(
            vm,
            &LaunchOpts {
                timeout_ms,
                allow_missing_credential,
                force: true,
                ..LaunchOpts::default()
            },
        )
        .await
    }

    /// `launchRustKernel(exec, { force, … })` (:1309) under the start control of `ensureRustKernel`
    /// (:514): `force` is `restartRustKernel`'s path (the old dataplane killed and a host-owned
    /// socket removed first, no waiting); without it a Docker kernel that is PID 1 or wedged gets
    /// up to 3 s to become ready before it is relaunched (`bootWaitMs`), a legacy non-CRAG KVM guest
    /// gets its whole boot budget, and `prepare_guest_apparmor` keeps retrying AppArmor while the
    /// guest's sshd is still coming up. The slot-count sync of kernel.json is the caller's.
    pub async fn start(&self, vm: &Value, o: &LaunchOpts) -> KernelResult {
        let id = vm_id(vm);
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let mut m = self.starts.lock();
            if let Some(prev) = m.get(&id) {
                prev.cancelled.store(true, Ordering::SeqCst);
            }
            m.insert(
                id.clone(),
                Start {
                    cancelled: cancelled.clone(),
                },
            );
        }
        // `finally { if (starts.get(vmId) === start) starts.delete(vmId) }` (:558-562): also when
        // this future is dropped mid-launch (a request whose client went away), or the slot would
        // read as "start in flight" for good (the watchdog keeps handing it off).
        let _mark = StartMark {
            starts: &self.starts,
            id,
            cancelled: cancelled.clone(),
        };
        self.launch(vm, o, &cancelled).await
    }

    /// `reconcileCliHopRuntime(exec)` on its own (an already-up or busy kernel): reap zombies, the
    /// hooks' node-setup / `paused` fixes.
    pub async fn reconcile(&self, vm: &Value) -> KernelResult {
        if slot_exec_container(&from_serde(vm)).is_empty() {
            return json!({ "ok": false, "reason": "missing" });
        }
        let docker = match self.docker.docker_for(vm).await {
            Ok(d) => d,
            Err(_) => return json!({ "ok": false, "reason": "missing" }),
        };
        self.with_reconcile(&docker, vm, json!({ "ok": true }))
            .await
            .get("reconcile")
            .cloned()
            .unwrap_or(Value::Null)
    }

    async fn launch(&self, vm: &Value, o: &LaunchOpts, cancelled: &AtomicBool) -> KernelResult {
        let (timeout_ms, allow_missing) = (o.timeout_ms, o.allow_missing_credential);
        let js = from_serde(vm);
        let exec = self.exec_of(vm);
        let paths = kernel_paths(&exec);
        let config = read_kernel_config(paths.config_path.as_ref());
        let dataplane = config
            .get("dataplane")
            .and_then(Value::as_str)
            .unwrap_or("");
        let licensed = self.hooks.check_license(vm, dataplane);
        if licensed.get("ok") != Some(&Value::Bool(true)) {
            let mut l = licensed.clone();
            l["reason"] = l.get("code").cloned().unwrap_or(Value::Null);
            return l;
        }
        if paths.socket_path.is_none() {
            return fail("socket_missing", None);
        }
        if !paths.config_path.as_ref().is_some_and(|p| p.is_file()) {
            return fail("config_missing", None);
        }
        if let Err(e) = self.hooks.sync_run(vm).await {
            return fail("slot_sync_failed", Some(e));
        }
        let container = slot_exec_container(&js);
        if container.is_empty() {
            return fail("container_missing", None);
        }
        let docker = match self.docker.docker_for(vm).await {
            Ok(d) => d,
            Err(e) => return fail("container_unavailable", Some(e)),
        };
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        if kvm {
            let crag = licensed.get("license").is_some_and(|l| !l.is_null());
            if vm2_slot::kind::is_custom_kvm_mode(&js, &ModeOpts::default(), &self.env) {
                if cancelled.load(Ordering::SeqCst) {
                    return fail("start_cancelled", None);
                }
                let rpc = match SlotAgentRpc::for_vm(&self.project_root, &docker, vm) {
                    Ok(rpc) => rpc,
                    Err((reason, msg)) => return fail(reason, Some(msg.into())),
                };
                return self
                    .launch_custom_kvm(
                        &docker,
                        vm,
                        o,
                        crag,
                        cancelled,
                        &AgentClient::new(rpc, None),
                    )
                    .await;
            }
            return self.launch_kvm(&docker, vm, o, crag, cancelled).await;
        }
        // `restartAdmittedRustKernel` (:627): kill the old dataplane, drop a host-owned socket
        // (a node slot's relay socket is not the kernel's file), then `ensureRustKernel(force)`;
        // a forced launch never waits for a wedged boot.
        if o.force {
            self.kill_wrap_dataplane(&docker, vm).await;
            if node_id(vm).is_none() {
                if let Some(s) = &paths.socket_path {
                    let _ = std::fs::remove_file(s);
                }
            }
        }
        let pid1 = self.kernel_is_pid1(&docker, vm, &container).await;
        // :1360 `bootWaitMs`: a PID-1 or wedged kernel that is still booting gets up to 3 s.
        let wait_ms = if o.force || o.stale_wrap || o.slot_mismatch || !(pid1 || o.wedged) {
            0
        } else if timeout_ms > 0 {
            timeout_ms.min(WEDGED_READY_WAIT_MS)
        } else {
            WEDGED_READY_WAIT_MS
        };
        if wait_ms > 0 {
            let waited = self
                .wait_health(vm, wait_ms, allow_missing, cancelled, None)
                .await;
            if waited.get("ok") == Some(&Value::Bool(true)) {
                return self.with_reconcile(&docker, vm, waited).await;
            }
        }
        if let Err(r) = self.retire_legacy_telemetry(&docker, vm).await {
            return r;
        }
        if !o.force && node_id(vm).is_none() {
            if let Some(s) = &paths.socket_path {
                let _ = std::fs::remove_file(s);
            }
        }
        if !pid1 {
            self.kill_wrap_dataplane(&docker, vm).await;
        }
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }
        let launched = if pid1 {
            match docker.container_action(&container, "restart", None).await {
                Ok(()) => vm2_slot::slot_exec::CliExecResult {
                    ok: true,
                    code: Some(0),
                    ..Default::default()
                },
                Err(e) => vm2_slot::slot_exec::CliExecResult {
                    ok: false,
                    code: Some(1),
                    error: e.message,
                    ..Default::default()
                },
            }
        } else {
            let home = vm2_slot::kind::slot_home(&js, &ModeOpts::default(), &self.env);
            let argv = vec![
                format!("{home}/.kin/kin-kernel"),
                "--gateway-worker".into(),
                "--config".into(),
                CONTAINER_KERNEL_CONFIG.into(),
            ];
            let argv = match (
                self.hooks.uses_cpu_limit(vm, dataplane),
                self.hooks.kernel_cpu_script(),
            ) {
                (true, Some(script)) => {
                    let mut a = vec![
                        "/bin/sh".to_owned(),
                        "-c".into(),
                        script,
                        "kin-kernel-cpu".into(),
                    ];
                    a.extend(argv);
                    a
                }
                _ => argv,
            };
            self.run(
                &docker,
                vm,
                argv,
                SlotExecOpts {
                    detach: true,
                    env: build_kernel_launch_env(&self.env),
                    ..SlotExecOpts::default()
                },
                timeout_ms.min(5000),
            )
            .await
        };
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }
        if !launched.ok {
            let e = if launched.error.is_empty() {
                "docker exec failed".to_owned()
            } else {
                launched.error.clone()
            };
            return fail(launch_failure_reason(&e), Some(e));
        }
        let started = self
            .wait_health(
                vm,
                timeout_ms,
                allow_missing,
                cancelled,
                Some((&docker, &config)),
            )
            .await;
        self.with_reconcile(&docker, vm, started).await
    }

    /// `started.reconcile = await reconcileCliHopRuntime(exec)` after a healthy start: reap
    /// zombies in the container (`kill -CHLD 1`, skipped on local custom-erofs KVM); the node-slot
    /// onboarding flags and the `paused` → schedulable fix are the hooks'.
    async fn with_reconcile(
        &self,
        docker: &SlotDocker,
        vm: &Value,
        mut started: KernelResult,
    ) -> KernelResult {
        if started.get("ok") != Some(&Value::Bool(true)) {
            return started;
        }
        let js = from_serde(vm);
        let custom_kvm = node_id(vm).is_none()
            && vm2_slot::kind::is_kvm_runtime(&js)
            && vm2_slot::kind::is_custom_kvm_mode(&js, &ModeOpts::default(), &self.env);
        let mut actions = Vec::new();
        if !custom_kvm {
            let _ = self
                .run(
                    docker,
                    vm,
                    vec!["kill".into(), "-CHLD".into(), "1".into()],
                    SlotExecOpts::default(),
                    2000,
                )
                .await;
            actions.push(json!("reap_zombies"));
        }
        actions.extend(
            self.hooks
                .after_start(vm)
                .await
                .into_iter()
                .map(Value::from),
        );
        started["reconcile"] =
            json!({ "ok": true, "actions": actions, "reason": "transparent_egress" });
        started
    }

    async fn launch_custom_kvm<R: AgentRpc>(
        &self,
        docker: &SlotDocker,
        vm: &Value,
        opts: &LaunchOpts,
        crag: bool,
        cancelled: &AtomicBool,
        client: &AgentClient<R>,
    ) -> KernelResult {
        let budget = kvm_boot_budget(vm, opts.timeout_ms);
        let deadline = Instant::now() + Duration::from_millis(budget);
        let status_opts = agent_status_opts();
        let ready = loop {
            if cancelled.load(Ordering::SeqCst) {
                return fail("start_cancelled", None);
            }
            let status = client.status(&status_opts).await;
            if cancelled.load(Ordering::SeqCst) {
                return fail("start_cancelled", None);
            }
            if status.ok() {
                break status;
            }
            if !retryable_agent_status(&status) || Instant::now() >= deadline {
                return agent_failure(
                    &status,
                    "agent_unreachable",
                    "KVM slot agent did not become ready",
                );
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };

        if crag {
            if let Err(result) = self.publish_boot_license(vm, deadline, cancelled).await {
                return result;
            }
        } else if let Err((code, msg)) = self.hooks.clear_kvm_subscription(vm).await {
            let reason = if code.is_empty() {
                "crag_subscription_projection_failed"
            } else {
                &code
            };
            return fail(reason, Some(msg));
        }
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }

        let exec = self.exec_of(vm);
        let paths = kernel_paths(&exec);
        let (Some(home_dir), Some(run_dir)) = (exec.home_dir(), paths.run_dir) else {
            return fail(
                "kernel_config_missing",
                Some("Required host kernel.json is missing or empty".into()),
            );
        };
        let slot_dir = self.project_root.join("vms").join(vm_id(vm));
        let synced = sync_custom_kvm_slot_files_in(
            client,
            &slot_dir,
            &home_dir,
            &run_dir,
            None,
            &["kernel_config"],
            None,
        )
        .await;
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }
        if !synced.ok {
            let mut out = fail(
                synced.error.as_deref().unwrap_or("kvm_agent_sync_failed"),
                Some(
                    synced
                        .message
                        .unwrap_or_else(|| "Failed to sync custom-erofs KVM slot files".into()),
                ),
            );
            out["synced"] = json!(synced.synced);
            return out;
        }

        let crag_running = ready.result().and_then(|result| result.get("crag_running"))
            == Some(&JsValue::Bool(true))
            || agent_pid(&ready, "crag_pid") > 0.0;
        if opts.force || crag_running {
            let restarted = client.restart_crag(&CallOpts::default()).await;
            if cancelled.load(Ordering::SeqCst) {
                return fail("start_cancelled", None);
            }
            if !restarted.ok() {
                return agent_failure(
                    &restarted,
                    "crag_restart_failed",
                    "Failed to signal guest crag-v2 restart",
                );
            }
            let old_pid = agent_pid(&restarted, "pid");
            let signaled = restarted.result().and_then(|result| result.get("signaled"))
                == Some(&JsValue::Bool(true));
            if signaled && valid_pid(old_pid) {
                if let Err(result) = wait_crag_restart(client, old_pid, deadline, cancelled).await {
                    return result;
                }
            }
        }
        let started = self
            .wait_health(vm, budget, opts.allow_missing_credential, cancelled, None)
            .await;
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }
        self.with_reconcile(docker, vm, started).await
    }

    async fn publish_boot_license(
        &self,
        vm: &Value,
        deadline: Instant,
        cancelled: &AtomicBool,
    ) -> Result<(), KernelResult> {
        while !cancelled.load(Ordering::SeqCst) {
            match self.hooks.publish_kvm_license(vm).await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    return Err(fail(
                        "crag_guest_license_sync_failed",
                        Some("CRAG guest is not running".into()),
                    ));
                }
                Err((code, msg, retryable)) => {
                    if !retryable || Instant::now() >= deadline {
                        let reason = if code.is_empty() {
                            "crag_guest_license_sync_failed"
                        } else {
                            &code
                        };
                        return Err(fail(reason, Some(msg)));
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
        Err(fail("start_cancelled", None))
    }

    async fn launch_kvm(
        &self,
        docker: &SlotDocker,
        vm: &Value,
        o: &LaunchOpts,
        crag: bool,
        cancelled: &AtomicBool,
    ) -> KernelResult {
        let (timeout_ms, allow_missing) = (o.timeout_ms, o.allow_missing_credential);
        let budget = kvm_boot_budget(vm, timeout_ms);
        if crag {
            let deadline = Instant::now() + Duration::from_millis(budget);
            if let Err(result) = self.publish_boot_license(vm, deadline, cancelled).await {
                return result;
            }
        }
        // :1130 a legacy non-CRAG guest that is still booting is given its whole budget first.
        if !o.force && !crag {
            let waited = self
                .wait_health(vm, budget, allow_missing, cancelled, None)
                .await;
            if waited.get("ok") == Some(&Value::Bool(true)) && !o.prepare_guest_apparmor {
                return self.with_reconcile(docker, vm, waited).await;
            }
        }
        // AppArmor preparation (the guest relay can be up before sshd: retry while booting).
        let Some(apparmor) = self.hooks.apparmor_script() else {
            return fail(
                "guest_apparmor_failed",
                Some("kin-crag-apparmor script missing".into()),
            );
        };
        let ssh_deadline =
            Instant::now() + Duration::from_millis(if crag { budget } else { 15_000 });
        let prepared = loop {
            let r = self
                .run(
                    docker,
                    vm,
                    vec!["python3".into(), "-c".into(), apparmor.clone()],
                    SlotExecOpts {
                        user: Some("0".into()),
                        interactive: true,
                        ..SlotExecOpts::default()
                    },
                    30_000,
                )
                .await;
            if cancelled.load(Ordering::SeqCst) {
                return fail("start_cancelled", None);
            }
            let ssh_unavailable = r.error.contains("guest ssh unavailable");
            if r.ok
                || (!o.prepare_guest_apparmor && !crag)
                || !ssh_unavailable
                || Instant::now() >= ssh_deadline
            {
                break r;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        };
        if !prepared.ok {
            let e = if prepared.error.is_empty() {
                "Guest AppArmor preparation failed".to_owned()
            } else {
                prepared.error
            };
            return fail("guest_apparmor_failed", Some(e));
        }
        if node_id(vm).is_none() && !crag {
            if let Err((code, msg)) = self.hooks.clear_kvm_subscription(vm).await {
                return fail(&code, Some(msg));
            }
        }
        if let Err(r) = self.retire_legacy_telemetry(docker, vm).await {
            return r;
        }
        self.kill_wrap_dataplane(docker, vm).await;
        let launched = self
            .run(
                docker,
                vm,
                vec![
                    "systemctl".into(),
                    "restart".into(),
                    "kin-kernel.service".into(),
                ],
                SlotExecOpts {
                    user: Some("0".into()),
                    interactive: true,
                    ..SlotExecOpts::default()
                },
                budget.min(30_000),
            )
            .await;
        if cancelled.load(Ordering::SeqCst) {
            return fail("start_cancelled", None);
        }
        if !launched.ok {
            let waited = self
                .wait_health(vm, budget, allow_missing, cancelled, None)
                .await;
            if waited.get("ok") == Some(&Value::Bool(true)) {
                return self.with_reconcile(docker, vm, waited).await;
            }
            let e = if !launched.error.is_empty() {
                launched.error
            } else {
                waited
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("guest kernel restart failed")
                    .to_owned()
            };
            return fail("health_timeout", Some(e));
        }
        let started = self
            .wait_health(vm, budget, allow_missing, cancelled, None)
            .await;
        self.with_reconcile(docker, vm, started).await
    }
}
