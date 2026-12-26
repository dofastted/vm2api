//! vm2-panel's [`SlotConsole`] over the slot's Docker host (`src/lib/vm/slot-shell.mjs`
//! :408-708 backend half). P2's nine requirements:
//!
//! 1. `check_shell` — record missing / GPT / native node / ok (`exit_ready`, `cli_bin`);
//! 2. `check_claude` — `assertAuthLoginReady` (container running, CLI staged, `test -f/-x`);
//! 3. `sync_credentials` — skip when the slot moved, else `prepareClaudeClientCredentials`;
//! 4. `open_tty` — [`crate::shell::panel_shell_launch`] / the native login launcher, session
//!    marker `KIN_PANEL_SHELL=<token>`, KVM through kin-guest-exec, `openExecTty`;
//! 5. `resize` — `resizeExec`, errors ignored;
//! 6. `exit_code` — `inspectExec`; login: 30 s per step inside the 180 s commit budget;
//! 7. `commit_login` — read back, re-check the slot, import with the actor (one deadline);
//! 8. `reap` — [`crate::shell::REAP_SCRIPT`] (KVM as root); login waits and removes
//!    `/tmp/kin-auth-<token>`, a plain session runs it detached;
//! 9. the slot reaper skips live sessions: vm2-slotjobs `SlotShell::live_tokens` must return
//!    vm2-panel's `SlotShell::live_tokens()` (wiring, README).
//!
//! The slot-layer steps without a Rust port of their own (credential reconcile, OAuth import,
//! CRAG CLI staging) come in through [`ConsoleSlot`].

use crate::BoxFut;
use crate::host::{DockerHosts, SlotDocker};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use vm2_panel::ws::console::{LoginCommit, SlotConsole, SlotShellCheck, SyncOutcome, TtySession};
use vm2_slot::docker_engine::ExecSpec;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::JsValue;
use vm2_slot::json_bridge::from_serde;
use vm2_slot::kind::ModeOpts;
use vm2_slot::slot_exec::{SlotExecOpts, slot_exec_cmd, slot_exec_container};

/// `LOGIN_STEP_TIMEOUT_MS`.
pub const LOGIN_STEP_TIMEOUT: Duration = Duration::from_secs(30);
/// `loginCommitDeadlineMs()` default.
pub const LOGIN_COMMIT_DEADLINE_MS: u64 = 180_000;

/// `loginCommitDeadlineMs()`: `max(1000, Number(KIN_LOGIN_COMMIT_DEADLINE_MS) || 180000)`.
pub fn login_commit_deadline_ms(raw: Option<&str>) -> u64 {
    let n = raw
        .and_then(|r| r.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n != 0.0)
        .unwrap_or(LOGIN_COMMIT_DEADLINE_MS as f64);
    n.max(1000.0) as u64
}

/// Slot-layer steps of the terminal that live outside this crate.
pub trait ConsoleSlot: Send + Sync {
    /// `getVm(projectRoot, id)`.
    fn get(&self, id: &str) -> Option<Value>;
    /// `slotHost(vm).native`.
    fn native(&self, _vm: &Value) -> bool {
        false
    }
    /// `slotHost(vm).execUser(vm)` (local `10000+n:987`, node `runtime.user`, custom KVM guest ids).
    fn exec_user(&self, vm: &Value) -> String;
    /// `slotHost(vm).bakedKernel` (node slots).
    fn baked_kernel(&self, vm: &Value) -> bool {
        crate::host::node_id(vm).is_some()
    }
    /// `terminalClaudeBin(vm, { projectRoot })` (`resolveActiveCragClaude(...).bin`).
    fn cli_bin(&self, vm: &Value) -> String;
    /// `inspectContainer(container)?.running` for a local (non-baked) slot.
    fn local_running<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, bool>;
    /// `stageBundledAuthClaude(projectRoot, vm)` → `Err((code, message))`.
    fn stage_auth_claude(&self, vm: &Value) -> Result<(), (String, String)>;
    /// Zero-restart push of the verified CRAG v2 tree onto a remote slot's `/opt/kin-live`
    /// bind mount when `assert_auth_login_ready` finds the bundled Claude binary missing.
    /// Returns `Ok(true)` when a sync completed (caller will re-probe), `Ok(false)` when
    /// unsupported or no package is staged.
    fn push_remote_auth_cli<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(false) })
    }
    /// `prepareClaudeClientCredentials(slotExec(projectRoot, vm))` → `{ ok, error? }`;
    /// `Err(())` = it threw.
    fn prepare_client_credentials<'a>(&'a self, vm: &'a Value) -> BoxFut<'a, Result<Value, ()>>;
    /// `importOauth({ vmId, existing, oauth, source, fromNativeLogin: true, loadSource:
    /// 'native_login', actor })` → `{ ok, error?, official_cc_bootstrap? }`; `Err((code, message))`
    /// = it threw.
    fn import_oauth<'a>(
        &'a self,
        vm_id: &'a str,
        existing: &'a Value,
        oauth: Value,
        actor: &'a str,
    ) -> BoxFut<'a, Result<Value, (Option<String>, String)>>;
    /// `Date.now()`.
    fn now_ms(&self) -> i64;
}

struct Session {
    docker: SlotDocker,
    vm: Value,
    container: String,
    cli: String,
    exec_id: Option<String>,
    deadline: Option<Instant>,
}

/// The production slot terminal backend.
pub struct DockerSlotConsole {
    pub slot: Arc<dyn ConsoleSlot>,
    pub docker: Arc<dyn DockerHosts>,
    pub env: SlotEnv,
    /// `loginCommitDeadlineMs()` (read once; `KIN_LOGIN_COMMIT_DEADLINE_MS`).
    pub commit_deadline: Duration,
    sessions: Mutex<HashMap<String, Session>>,
    /// Per-VM single-flight lock for zero-restart remote CRAG auth CLI self-heal pushes.
    auth_push_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn config_dir(token: &str) -> String {
    format!("/tmp/kin-auth-{token}")
}

impl DockerSlotConsole {
    pub fn new(slot: Arc<dyn ConsoleSlot>, docker: Arc<dyn DockerHosts>, env: SlotEnv) -> Self {
        let commit_deadline = Duration::from_millis(login_commit_deadline_ms(
            env.get("KIN_LOGIN_COMMIT_DEADLINE_MS"),
        ));
        Self {
            slot,
            docker,
            env,
            commit_deadline,
            sessions: Mutex::new(HashMap::new()),
            auth_push_locks: Mutex::new(HashMap::new()),
        }
    }

    fn auth_push_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.auth_push_locks.lock();
        if locks.len() > 256 {
            locks.retain(|_, v| Arc::strong_count(v) > 1);
        }
        locks
            .entry(key.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    async fn probe_auth_cli(
        &self,
        docker: &SlotDocker,
        vm: &Value,
        container: &str,
        argv: &[String],
    ) -> bool {
        self.capture(docker, vm, container, argv, Duration::from_secs(30), 65_536)
            .await
            .is_ok_and(|r| r.exit_code == 0)
    }

    fn js(vm: &Value) -> JsValue {
        from_serde(vm)
    }

    fn exit_ready(&self, vm: &Value) -> bool {
        let js = Self::js(vm);
        let proxy = js.get("proxy");
        vm2_slot::naming::has_bound_exit(proxy)
            && vm2_slot::socks::proxy_blocked_reason(proxy, self.ipv6_enabled()).is_none()
    }

    fn ipv6_enabled(&self) -> bool {
        self.env
            .get("VM2API_IPV6_ENABLED")
            .is_some_and(|v| matches!(v.trim(), "1" | "true"))
    }

    /// `capture(args, options)`: `slotExecCmd(vm, args, { user: execUser })` + `execCapture`.
    async fn capture(
        &self,
        sess_docker: &SlotDocker,
        vm: &Value,
        container: &str,
        argv: &[String],
        timeout: Duration,
        max_output: usize,
    ) -> Result<vm2_slot::docker_engine::ExecCaptured, vm2_slot::docker_engine::EngineError> {
        let (cmd, user) = slot_exec_cmd(
            &Self::js(vm),
            argv,
            &SlotExecOpts {
                user: Some(self.slot.exec_user(vm)),
                ..SlotExecOpts::default()
            },
        );
        let spec = ExecSpec {
            cmd,
            user,
            ..ExecSpec::default()
        };
        sess_docker
            .exec_capture(container, &spec, timeout, max_output)
            .await
    }

    /// `assertAuthLoginReady(projectRoot, vm)`.
    async fn assert_auth_login_ready(&self, vm: &Value) -> Result<String, (String, String)> {
        let fail = |c: &str, m: &str| (c.to_owned(), m.to_owned());
        let container = slot_exec_container(&Self::js(vm));
        let running = if self.slot.baked_kernel(vm) {
            match self.docker.docker_for(vm).await {
                Ok(d) => d
                    .inspect_container(&container)
                    .await
                    .ok()
                    .flatten()
                    .and_then(|i| i.get("State").cloned())
                    .is_some_and(|st| {
                        st.get("Running") == Some(&Value::Bool(true))
                            && st.get("Restarting") != Some(&Value::Bool(true))
                    }),
                Err(_) => false,
            }
        } else {
            self.slot.local_running(vm).await
        };
        if !running {
            return Err(fail(
                "container_not_ready",
                "虚拟机尚未运行，请先启动再打开终端",
            ));
        }
        self.slot.stage_auth_claude(vm)?;
        let bin = self.slot.cli_bin(vm);
        let argv: Vec<String> = vec![
            "sh".into(),
            "-c".into(),
            r#"test -f "$1" && test -x "$1""#.into(),
            "auth-cli".into(),
            bin.clone(),
        ];
        let docker = self
            .docker
            .docker_for(vm)
            .await
            .map_err(|m| fail("docker_unavailable", &m))?;
        let mut present = self.probe_auth_cli(&docker, vm, &container, &argv).await;
        let remote_live_crag_prefix =
            format!("{}/crag-v2/", vm2_slot::kernel_config::REMOTE_LIVE_DIR);
        if !present
            && self.slot.baked_kernel(vm)
            && !self.slot.native(vm)
            && bin.starts_with(&remote_live_crag_prefix)
        {
            let lock_key = s(vm, "id");
            let lock_key = if lock_key.is_empty() {
                container.as_str()
            } else {
                lock_key
            };
            let gate = self.auth_push_lock(lock_key);
            let _guard = gate.lock().await;
            present = self.probe_auth_cli(&docker, vm, &container, &argv).await;
            if !present {
                match self.slot.push_remote_auth_cli(vm).await {
                    Ok(true) => {
                        present = self.probe_auth_cli(&docker, vm, &container, &argv).await;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(
                            vm = %lock_key,
                            error = %err,
                            "[slot-shell] remote CRAG auth CLI self-heal push failed"
                        );
                    }
                }
            }
        }
        if !present {
            return Err(fail(
                "claude_cli_missing",
                "CRAG 包内原生 Claude Code 不存在或不可执行，请先同步客户端",
            ));
        }
        Ok(bin)
    }

    fn remaining(deadline: Option<Instant>) -> Duration {
        deadline
            .map(|d| d.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::ZERO)
    }

    /// `Math.max(1, Math.min(LOGIN_STEP_TIMEOUT_MS, remainingMs()))`.
    fn step_timeout(deadline: Option<Instant>) -> Duration {
        LOGIN_STEP_TIMEOUT
            .min(Self::remaining(deadline))
            .max(Duration::from_millis(1))
    }
}

#[async_trait]
impl SlotConsole for DockerSlotConsole {
    fn check_shell(&self, vm_id: &str) -> SlotShellCheck {
        let Some(vm) = self.slot.get(vm_id) else {
            return SlotShellCheck::Missing;
        };
        if vm2_slot::kind::is_codex_vm(&Self::js(&vm)) {
            return SlotShellCheck::NoContainer;
        }
        if self.slot.native(&vm) {
            return SlotShellCheck::NativeNode;
        }
        SlotShellCheck::Ok {
            exit_ready: self.exit_ready(&vm),
            cli_bin: Some(self.slot.cli_bin(&vm)),
        }
    }

    async fn check_claude(&self, vm_id: &str) -> Result<(), (String, String)> {
        let Some(vm) = self.slot.get(vm_id) else {
            return Err(("vm_not_found".into(), "vm not found".into()));
        };
        self.assert_auth_login_ready(&vm).await.map(|_| ())
    }

    async fn sync_credentials(&self, vm_id: &str) -> SyncOutcome {
        let original = self
            .sessions
            .lock()
            .values()
            .find(|x| s(&x.vm, "id") == vm_id)
            .map(|x| (x.container.clone(), x.vm.get("node_id").cloned()));
        let Some(current) = self.slot.get(vm_id) else {
            return SyncOutcome::Skipped;
        };
        if let Some((container, node)) = original {
            if slot_exec_container(&Self::js(&current)) != container
                || current.get("node_id").cloned() != node
            {
                return SyncOutcome::Skipped;
            }
        }
        match self.slot.prepare_client_credentials(&current).await {
            Err(()) => SyncOutcome::Threw,
            Ok(r) if r.get("ok") == Some(&Value::Bool(true)) => SyncOutcome::Ok,
            Ok(r) => SyncOutcome::Error(
                r.get("error")
                    .and_then(|e| e.get("message"))
                    .map(vm2_gemini_admin::jsv::to_js_string)
                    .unwrap_or_default(),
            ),
        }
    }

    async fn open_tty(
        &self,
        vm_id: &str,
        token: &str,
        login: bool,
        cols: u32,
        rows: u32,
    ) -> Result<TtySession, String> {
        let vm = self
            .slot
            .get(vm_id)
            .ok_or_else(|| "vm not found".to_owned())?;
        let js = Self::js(&vm);
        let docker = self.docker.docker_for(&vm).await?;
        let container = slot_exec_container(&js);
        let cli = self.slot.cli_bin(&vm);
        // Register before the exec so a reap after a failed open still finds the session.
        self.sessions.lock().insert(
            token.to_owned(),
            Session {
                docker: docker.clone(),
                vm: vm.clone(),
                container: container.clone(),
                cli: cli.clone(),
                exec_id: None,
                deadline: None,
            },
        );
        if login && !self.exit_ready(&vm) {
            return Err("实例未绑定可用出口".into());
        }
        let mode = ModeOpts::default();
        let user_home = vm2_slot::kind::slot_home(&js, &mode, &self.env);
        let user_name = vm2_slot::kind::slot_user(&js, &mode, &self.env);
        let claude_dir = vm2_slot::kind::slot_claude_dir(&js, &mode, &self.env);
        let (cmd, extra_env) = if login {
            vm2_oauth::native_login::native_login_launch(&cli, &config_dir(token))
        } else {
            let l = crate::shell::panel_shell_launch(&cli, Some(&user_home))?;
            (
                l.cmd,
                vec![
                    format!("CLAUDE_CONFIG_DIR={claude_dir}"),
                    format!("{}={}", crate::shell::RC_ENV, l.rc),
                ],
            )
        };
        let mut env = vec![
            "TERM=xterm-256color".to_owned(),
            format!("HOME={user_home}"),
            format!("USER={user_name}"),
            format!("LOGNAME={user_name}"),
            format!("{}={token}", crate::shell::SESSION_ENV),
        ];
        env.extend(extra_env);
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        let (exec_cmd, user) = slot_exec_cmd(
            &js,
            &cmd,
            &SlotExecOpts {
                env: if kvm { env.clone() } else { Vec::new() },
                workdir: Some(user_home.clone()),
                interactive: true,
                tty: true,
                user: Some(self.slot.exec_user(&vm)),
                ..SlotExecOpts::default()
            },
        );
        let spec = ExecSpec {
            cmd: exec_cmd,
            user,
            env: if kvm { Vec::new() } else { env },
            workdir: if kvm { None } else { Some(user_home) },
            stdin: None,
        };
        let pipe = docker
            .open_tty(&container, &spec, cols, rows)
            .await
            .map_err(|e| e.message)?;
        if let Some(sess) = self.sessions.lock().get_mut(token) {
            sess.exec_id = Some(pipe.exec_id.clone());
        }
        Ok(TtySession {
            exec_id: pipe.exec_id,
            output: pipe.output,
            input: pipe.input,
        })
    }

    async fn resize(&self, vm_id: &str, exec_id: &str, cols: u32, rows: u32) {
        let docker = {
            let m = self.sessions.lock();
            m.values()
                .find(|x| x.exec_id.as_deref() == Some(exec_id))
                .map(|x| x.docker.clone())
        };
        let docker = match docker {
            Some(d) => d,
            None => match self.slot.get(vm_id) {
                Some(vm) => match self.docker.docker_for(&vm).await {
                    Ok(d) => d,
                    Err(_) => return,
                },
                None => return,
            },
        };
        let _ = docker.resize_exec(exec_id, cols, rows).await;
    }

    async fn exit_code(&self, _vm_id: &str, exec_id: &str, login: bool) -> Result<Option<i64>, ()> {
        let (docker, deadline) = {
            let mut m = self.sessions.lock();
            let Some(sess) = m
                .values_mut()
                .find(|x| x.exec_id.as_deref() == Some(exec_id))
            else {
                return Ok(None);
            };
            if login {
                // One deadline budget covers inspect, read-back and import.
                sess.deadline = Some(Instant::now() + self.commit_deadline);
            }
            (sess.docker.clone(), sess.deadline)
        };
        if !login {
            return Ok(docker
                .inspect_exec(exec_id, Duration::from_secs(10))
                .await
                .ok()
                .and_then(|i| i.get("ExitCode").and_then(Value::as_i64)));
        }
        let remaining = Self::remaining(deadline);
        match tokio::time::timeout(
            remaining,
            docker.inspect_exec(exec_id, Self::step_timeout(deadline)),
        )
        .await
        {
            Err(_) => Err(()),
            Ok(Err(e)) if e.code == "docker_timeout" => Err(()),
            Ok(Err(_)) => Ok(None),
            Ok(Ok(i)) => Ok(i.get("ExitCode").and_then(Value::as_i64)),
        }
    }

    async fn commit_login(&self, vm_id: &str, token: &str, actor: &str) -> LoginCommit {
        let Some((docker, vm, container, deadline)) = self.sessions.lock().get(token).map(|x| {
            (
                x.docker.clone(),
                x.vm.clone(),
                x.container.clone(),
                x.deadline,
            )
        }) else {
            return LoginCommit::Threw {
                code: None,
                message: "session gone".into(),
            };
        };
        let deadline = deadline.unwrap_or_else(|| Instant::now() + self.commit_deadline);
        let run = async {
            let argv = vm2_oauth::native_login::native_login_read_argv(&config_dir(token));
            let read = self
                .capture(
                    &docker,
                    &vm,
                    &container,
                    &argv,
                    Self::step_timeout(Some(deadline)),
                    132_000,
                )
                .await;
            let (code, stdout) = match read {
                Ok(r) => (r.exit_code as i32, r.stdout_text()),
                Err(e) if e.code == "docker_timeout" => {
                    return Err((Some("docker_timeout".to_owned()), e.message));
                }
                Err(e) => return Err((Some(e.code.to_owned()), e.message)),
            };
            let oauth = vm2_oauth::native_login::read_native_login_result(
                code,
                &stdout,
                self.slot.now_ms(),
            )
            .map_err(|e| (Some(e.code.to_string()), e.message.to_string()))?;
            let existing = self.slot.get(vm_id);
            let moved = existing.as_ref().is_none_or(|e| {
                e.get("node_id") != vm.get("node_id")
                    || slot_exec_container(&Self::js(e)) != container
            });
            if moved {
                return Err((None, "虚拟机已迁移或删除，请重新生成授权链接".to_owned()));
            }
            self.slot
                .import_oauth(vm_id, existing.as_ref().unwrap(), oauth, actor)
                .await
        };
        match tokio::time::timeout(Self::remaining(Some(deadline)), run).await {
            Err(_) => LoginCommit::TimedOut,
            Ok(Err((Some(c), _))) if c == "docker_timeout" || c == "login_commit_timeout" => {
                LoginCommit::TimedOut
            }
            Ok(Err((code, message))) => LoginCommit::Threw { code, message },
            Ok(Ok(committed)) if committed.get("ok") == Some(&Value::Bool(true)) => {
                LoginCommit::Committed {
                    official_cc_bootstrap: committed
                        .get("official_cc_bootstrap")
                        .cloned()
                        .unwrap_or(Value::Null),
                }
            }
            Ok(Ok(committed)) => LoginCommit::Rejected(
                committed
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            ),
        }
    }

    async fn reap(&self, vm_id: &str, token: &str, login: bool) {
        let sess = self.sessions.lock().remove(token);
        let (docker, vm, container, cli) = match sess {
            Some(x) => (x.docker, x.vm, x.container, x.cli),
            None => {
                let Some(vm) = self.slot.get(vm_id) else {
                    return;
                };
                let Ok(d) = self.docker.docker_for(&vm).await else {
                    return;
                };
                let c = slot_exec_container(&Self::js(&vm));
                let cli = self.slot.cli_bin(&vm);
                (d, vm, c, cli)
            }
        };
        let js = Self::js(&vm);
        let kvm = vm2_slot::kind::is_kvm_runtime(&js);
        let (cmd, user) = slot_exec_cmd(
            &js,
            &crate::shell::reap_argv(token, &cli),
            &SlotExecOpts {
                user: kvm.then(|| "0".to_owned()),
                ..SlotExecOpts::default()
            },
        );
        let spec = ExecSpec {
            cmd,
            user,
            ..ExecSpec::default()
        };
        let res = if login {
            let first = docker
                .exec_capture(&container, &spec, Duration::from_secs(10), 65_536)
                .await
                .map(|_| ());
            let rm: Vec<String> = vec![
                "/bin/rm".into(),
                "-rf".into(),
                "--".into(),
                config_dir(token),
            ];
            match first {
                Ok(()) => self
                    .capture(
                        &docker,
                        &vm,
                        &container,
                        &rm,
                        Duration::from_secs(10),
                        65_536,
                    )
                    .await
                    .map(|_| ()),
                Err(e) => Err(e),
            }
        } else {
            docker.exec_detached(&container, &spec).await
        };
        if res.is_err() {
            tracing::warn!(vm = %vm_id, "[slot-shell] session cleanup failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_docker::start_mock_docker;
    use serde_json::json;

    /// The production `ConsoleSlot` wiring (gateway-bin `VmConsoleSlot`) for the path/user
    /// resolution: `cli_bin` = `active_crag_claude_bin(.., node_id.is_some(), ..)`,
    /// `exec_user` = `slothost::exec_user`; node slots stage nothing.
    struct PathSlot {
        vm: Value,
        env: SlotEnv,
    }

    impl ConsoleSlot for PathSlot {
        fn get(&self, _id: &str) -> Option<Value> {
            Some(self.vm.clone())
        }
        fn exec_user(&self, vm: &Value) -> String {
            crate::slothost::exec_user(vm, &self.env)
        }
        fn cli_bin(&self, vm: &Value) -> String {
            crate::slothost::active_crag_claude_bin(
                "",
                vm,
                crate::host::node_id(vm).is_some(),
                crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
                "x64",
                &self.env,
            )
        }
        fn local_running<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, bool> {
            Box::pin(async { true })
        }
        fn stage_auth_claude(&self, _vm: &Value) -> Result<(), (String, String)> {
            Ok(())
        }
        fn prepare_client_credentials<'a>(
            &'a self,
            _vm: &'a Value,
        ) -> BoxFut<'a, Result<Value, ()>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
        fn import_oauth<'a>(
            &'a self,
            _vm_id: &'a str,
            _existing: &'a Value,
            _oauth: Value,
            _actor: &'a str,
        ) -> BoxFut<'a, Result<Value, (Option<String>, String)>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
        fn now_ms(&self) -> i64 {
            0
        }
    }

    #[tokio::test]
    async fn check_claude_probes_shared_store_claude_on_node_crag_debian13_kvm() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-hostports-console-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        // The guest's read-only EROFS root only has the shared-store claude (no /opt/kin-live).
        let docker = start_mock_docker(&dir.join("docker.sock"), |cmd, _| {
            let ok = cmd.last().map(String::as_str) == Some("/opt/kin/store/claude/current");
            (if ok { 0 } else { 1 }, String::new(), String::new())
        });
        let vm = json!({
            "id": "vm-7",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "kvm",
            "runtime": { "type": "kvm", "user": "10007:987" },
        });
        let console = DockerSlotConsole::new(
            Arc::new(PathSlot {
                vm,
                env: SlotEnv::empty(),
            }),
            docker.docker_hosts(),
            SlotEnv::empty(),
        );
        let res = console.check_claude("vm-7").await;
        let calls = docker.exec_calls.lock().unwrap().clone();
        drop(docker);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(calls.len(), 1, "{calls:?}");
        let cmd = &calls[0].cmd;
        assert_eq!(cmd[0], vm2_slot::slot_exec::KVM_GUEST_EXEC);
        assert_eq!(&cmd[1..3], ["-u", "999:987"]);
        assert_eq!(
            cmd.last().map(String::as_str),
            Some("/opt/kin/store/claude/current")
        );
        assert!(!cmd.iter().any(|a| a.contains("/opt/kin-live")), "{cmd:?}");
        assert_eq!(res, Ok(()));
    }

    #[tokio::test]
    async fn check_claude_probes_baked_live_claude_on_node_crag_debian13_docker() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-hostports-console-nd-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let want = format!(
            "/opt/kin-live/crag-v2/claude-code-{}/claude",
            crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION
        );
        let want_c = want.clone();
        let docker = start_mock_docker(&dir.join("docker.sock"), move |cmd, _| {
            let ok = cmd.last().map(String::as_str) == Some(want_c.as_str());
            (if ok { 0 } else { 1 }, String::new(), String::new())
        });
        let vm = json!({
            "id": "vm-8",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker", "user": "10008:987" },
        });
        let console = DockerSlotConsole::new(
            Arc::new(PathSlot {
                vm,
                env: SlotEnv::empty(),
            }),
            docker.docker_hosts(),
            SlotEnv::empty(),
        );
        let res = console.check_claude("vm-8").await;
        let calls = docker.exec_calls.lock().unwrap().clone();
        drop(docker);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].cmd.last().map(String::as_str), Some(want.as_str()));
        assert_eq!(res, Ok(()));
    }

    #[tokio::test]
    async fn check_claude_probes_shared_store_claude_on_local_crag_debian13_docker() {
        let dir = std::env::temp_dir().join(format!(
            "vm2-hostports-console-ld-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = start_mock_docker(&dir.join("docker.sock"), |cmd, _| {
            let ok = cmd.last().map(String::as_str) == Some("/opt/kin/store/claude/current");
            (if ok { 0 } else { 1 }, String::new(), String::new())
        });
        let vm = json!({
            "id": "vm-9",
            "kernel": "crag-debian13",
            "runtime_type": "docker",
            "runtime": { "type": "docker" },
        });
        let console = DockerSlotConsole::new(
            Arc::new(PathSlot {
                vm,
                env: SlotEnv::empty(),
            }),
            docker.docker_hosts(),
            SlotEnv::empty(),
        );
        let res = console.check_claude("vm-9").await;
        let calls = docker.exec_calls.lock().unwrap().clone();
        drop(docker);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            calls[0].cmd.last().map(String::as_str),
            Some("/opt/kin/store/claude/current")
        );
        assert_eq!(res, Ok(()));
    }

    struct RemotePushSlot {
        vm: Value,
        env: SlotEnv,
        push_calls: Arc<std::sync::atomic::AtomicUsize>,
        present: Arc<std::sync::atomic::AtomicBool>,
        push_result: Result<bool, String>,
        reveal_on_push: bool,
        delay: Duration,
    }

    impl ConsoleSlot for RemotePushSlot {
        fn get(&self, _id: &str) -> Option<Value> {
            Some(self.vm.clone())
        }
        fn exec_user(&self, vm: &Value) -> String {
            crate::slothost::exec_user(vm, &self.env)
        }
        fn cli_bin(&self, vm: &Value) -> String {
            crate::slothost::active_crag_claude_bin(
                "",
                vm,
                crate::host::node_id(vm).is_some(),
                crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION,
                "x64",
                &self.env,
            )
        }
        fn local_running<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, bool> {
            Box::pin(async { true })
        }
        fn stage_auth_claude(&self, _vm: &Value) -> Result<(), (String, String)> {
            Ok(())
        }
        fn push_remote_auth_cli<'a>(&'a self, _vm: &'a Value) -> BoxFut<'a, Result<bool, String>> {
            Box::pin(async move {
                self.push_calls
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                if self.reveal_on_push {
                    self.present
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                self.push_result.clone()
            })
        }
        fn prepare_client_credentials<'a>(
            &'a self,
            _vm: &'a Value,
        ) -> BoxFut<'a, Result<Value, ()>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
        fn import_oauth<'a>(
            &'a self,
            _vm_id: &'a str,
            _existing: &'a Value,
            _oauth: Value,
            _actor: &'a str,
        ) -> BoxFut<'a, Result<Value, (Option<String>, String)>> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }
        fn now_ms(&self) -> i64 {
            0
        }
    }

    #[tokio::test]
    async fn check_claude_self_heals_remote_docker_missing_cli_and_dedupes_concurrent_pushes() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "vm2-hostports-console-rheal-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let present = Arc::new(AtomicBool::new(false));
        let present_docker = present.clone();
        let want = format!(
            "/opt/kin-live/crag-v2/claude-code-{}/claude",
            crate::slothost::DEFAULT_CRAG_CLAUDE_VERSION
        );
        let want_c = want.clone();
        let docker = start_mock_docker(&dir.join("docker.sock"), move |cmd, _| {
            let ok = cmd.last().map(String::as_str) == Some(want_c.as_str())
                && present_docker.load(Ordering::SeqCst);
            (if ok { 0 } else { 1 }, String::new(), String::new())
        });
        let push_calls = Arc::new(AtomicUsize::new(0));
        let vm = json!({
            "id": "vm-remote-heal",
            "node_id": "node-1",
            "kernel": "ubuntu-24.04",
            "runtime_type": "docker",
            "runtime": { "type": "docker", "user": "10010:987" },
        });
        let console = Arc::new(DockerSlotConsole::new(
            Arc::new(RemotePushSlot {
                vm,
                env: SlotEnv::empty(),
                push_calls: push_calls.clone(),
                present: present.clone(),
                push_result: Ok(true),
                reveal_on_push: true,
                delay: Duration::from_millis(60),
            }),
            docker.docker_hosts(),
            SlotEnv::empty(),
        ));

        let (r1, r2) = tokio::join!(
            console.check_claude("vm-remote-heal"),
            console.check_claude("vm-remote-heal")
        );
        drop(docker);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(r1, Ok(()));
        assert_eq!(r2, Ok(()));
        assert_eq!(
            push_calls.load(Ordering::SeqCst),
            1,
            "concurrent check_claude calls on the same remote slot must push only once"
        );
    }

    #[tokio::test]
    async fn check_claude_fails_closed_when_remote_docker_push_fails_or_binary_stays_missing() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        for (tag, push_result) in [
            ("push-err", Err("ssh unreachable".to_owned())),
            ("push-ok-still-missing", Ok(true)),
        ] {
            let dir = std::env::temp_dir().join(format!(
                "vm2-hostports-console-{tag}-{}-{}",
                std::process::id(),
                vm2_slot::slot_agent::new_request_id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let docker = start_mock_docker(&dir.join("docker.sock"), |_, _| {
                (1, String::new(), String::new())
            });
            let push_calls = Arc::new(AtomicUsize::new(0));
            let vm = json!({
                "id": "vm-remote-fail",
                "node_id": "node-1",
                "kernel": "ubuntu-24.04",
                "runtime_type": "docker",
                "runtime": { "type": "docker", "user": "10011:987" },
            });
            let console = DockerSlotConsole::new(
                Arc::new(RemotePushSlot {
                    vm,
                    env: SlotEnv::empty(),
                    push_calls: push_calls.clone(),
                    present: Arc::new(AtomicBool::new(false)),
                    push_result,
                    reveal_on_push: false,
                    delay: Duration::ZERO,
                }),
                docker.docker_hosts(),
                SlotEnv::empty(),
            );
            let err = console
                .check_claude("vm-remote-fail")
                .await
                .expect_err("missing remote binary must fail closed");
            drop(docker);
            let _ = std::fs::remove_dir_all(&dir);
            assert_eq!(err.0, "claude_cli_missing", "case {tag}: {err:?}");
            assert_eq!(push_calls.load(Ordering::SeqCst), 1, "case {tag}");
        }
    }

    #[tokio::test]
    async fn check_claude_does_not_push_for_remote_custom_os_kvm_shared_store() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let dir = std::env::temp_dir().join(format!(
            "vm2-hostports-console-rkvm-{}-{}",
            std::process::id(),
            vm2_slot::slot_agent::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let docker = start_mock_docker(&dir.join("docker.sock"), |_, _| {
            (1, String::new(), String::new())
        });
        let push_calls = Arc::new(AtomicUsize::new(0));
        let vm = json!({
            "id": "vm-remote-kvm",
            "node_id": "node-1",
            "kernel": "crag-debian13",
            "runtime_type": "kvm",
            "runtime": { "type": "kvm", "user": "10012:987" },
        });
        let console = DockerSlotConsole::new(
            Arc::new(RemotePushSlot {
                vm,
                env: SlotEnv::empty(),
                push_calls: push_calls.clone(),
                present: Arc::new(AtomicBool::new(false)),
                push_result: Ok(true),
                reveal_on_push: true,
                delay: Duration::ZERO,
            }),
            docker.docker_hosts(),
            SlotEnv::empty(),
        );
        let err = console
            .check_claude("vm-remote-kvm")
            .await
            .expect_err("missing shared-store binary on remote KVM must fail closed");
        drop(docker);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(err.0, "claude_cli_missing");
        assert_eq!(
            push_calls.load(Ordering::SeqCst),
            0,
            "remote custom-OS KVM shared-store path must not trigger slot-bin push"
        );
    }
}
