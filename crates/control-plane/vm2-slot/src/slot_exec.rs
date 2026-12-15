//! Commands inside a slot (port of `vm/slot-exec.mjs`, 2.0.148.2).
//!
//! * Docker slot: `docker exec [-i] [-t] [-d] [-u U] [-e K=V]… [-w D] kin-<id> argv…`
//!   (`slotExecArgv` keeps the historical flag order); Engine API: `Cmd = argv`,
//!   `User = U`.
//! * KVM runner (legacy 9p, all production slots): the runner container's
//!   `/usr/local/bin/kin-guest-exec` SSHes into the guest as root and
//!   `setpriv`s down — `-u/-e/-w/-i/-t/-d` move onto the shim, in its own
//!   order, then `--` and argv (`slotExecArgv` :46, `slotExecCmd` :61); the
//!   Engine exec runs with an empty `User`. The shim maps an unreachable guest
//!   sshd (ssh exit 255) to exit 1 with `guest ssh unavailable` on stderr,
//!   which is what Node's callers test ([`guest_ssh_unavailable`]).
//!
//! [`run_in_slot`] executes over the Engine API with `execCapture`'s timeout,
//! output limit and exit-code verification ([`Engine::exec_capture`]); stdin
//! (`-i` + input, e.g. `kin-crag-license`) goes through the hijacked start.
//! [`cli_view`] turns the outcome into the `{ ok, code, stdout, error }` shape
//! of Node's docker-CLI runners (`rust-kernel-supervisor.mjs:401 runDocker`),
//! including the CLI's exit code 1 + `Error response from daemon: …` for
//! refusals.

use std::time::Duration;

use crate::docker_engine::{DockerConnector, Engine, EngineError, ExecCaptured, ExecSpec};
use crate::jscompat_local::json::{JsValue, js_trim};
use crate::kind::is_kvm_runtime;

/// `KVM_GUEST_EXEC`.
pub const KVM_GUEST_EXEC: &str = "/usr/local/bin/kin-guest-exec";
/// `runDocker` default and floor (`Math.max(200, Number(timeoutMs) || 5000)`).
pub const RUN_DOCKER_DEFAULT_MS: u64 = 5_000;
pub const RUN_DOCKER_MIN_MS: u64 = 200;

fn truthy_string(v: Option<&JsValue>) -> Option<String> {
    v.filter(|x| x.truthy()).map(JsValue::to_js_string)
}

/// `slotExecContainer(vm)`: `vm.runtime.container` (trimmed) or `kin-<id without vm->`.
pub fn slot_exec_container(vm: &JsValue) -> String {
    let configured = truthy_string(vm.get("runtime").and_then(|r| r.get("container")))
        .map(|s| js_trim(&s).to_string())
        .unwrap_or_default();
    if !configured.is_empty() {
        return configured;
    }
    let id = truthy_string(vm.get("id"))
        .or_else(|| truthy_string(vm.get("vmId")))
        .map(|s| js_trim(&s).to_string())
        .unwrap_or_default();
    if id.is_empty() {
        return String::new();
    }
    format!("kin-{}", id.strip_prefix("vm-").unwrap_or(&id))
}

/// `envPairs(env)`: an array is stringified item by item, an object becomes `K=V` (`null` → empty).
pub fn env_pairs(env: Option<&JsValue>) -> Vec<String> {
    match env {
        Some(JsValue::Array(a)) => a.iter().map(JsValue::to_js_string).collect(),
        Some(JsValue::Object(o)) => o
            .iter()
            .map(|(k, v)| {
                let v = if v.is_null() {
                    String::new()
                } else {
                    v.to_js_string()
                };
                format!("{k}={v}")
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// The `opts` of `slotExecArgv` / `slotExecCmd`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotExecOpts {
    /// `-u` (Node: `user != null && user !== ''`, stringified).
    pub user: Option<String>,
    /// `-e` pairs ([`env_pairs`]).
    pub env: Vec<String>,
    /// `-w` (when truthy).
    pub workdir: Option<String>,
    pub interactive: bool,
    pub tty: bool,
    pub detach: bool,
}

impl SlotExecOpts {
    fn user(&self) -> Option<&str> {
        self.user.as_deref().filter(|u| !u.is_empty())
    }

    fn workdir(&self) -> Option<&str> {
        self.workdir.as_deref().filter(|w| !w.is_empty())
    }
}

fn docker_flags(o: &SlotExecOpts) -> Vec<String> {
    let mut f = Vec::new();
    if o.interactive {
        f.push("-i".into());
    }
    if o.tty {
        f.push("-t".into());
    }
    if o.detach {
        f.push("-d".into());
    }
    if let Some(u) = o.user() {
        f.push("-u".into());
        f.push(u.into());
    }
    for p in &o.env {
        f.push("-e".into());
        f.push(p.clone());
    }
    if let Some(w) = o.workdir() {
        f.push("-w".into());
        f.push(w.into());
    }
    f
}

fn guest_exec_flags(o: &SlotExecOpts) -> Vec<String> {
    let mut f = Vec::new();
    if let Some(u) = o.user() {
        f.push("-u".into());
        f.push(u.into());
    }
    for p in &o.env {
        f.push("-e".into());
        f.push(p.clone());
    }
    if let Some(w) = o.workdir() {
        f.push("-w".into());
        f.push(w.into());
    }
    if o.interactive {
        f.push("-i".into());
    }
    if o.tty {
        f.push("-t".into());
    }
    if o.detach {
        f.push("-d".into());
    }
    f
}

/// `slotExecArgv(vm, argv, opts)`: docker CLI args after `docker` (starts with `exec`).
pub fn slot_exec_argv(vm: &JsValue, argv: &[String], o: &SlotExecOpts) -> Vec<String> {
    let container = slot_exec_container(vm);
    let mut out = vec!["exec".to_string()];
    if is_kvm_runtime(vm) {
        out.extend(docker_flags(&SlotExecOpts {
            interactive: o.interactive,
            tty: o.tty,
            detach: o.detach,
            ..SlotExecOpts::default()
        }));
        out.push(container);
        out.push(KVM_GUEST_EXEC.into());
        out.extend(guest_exec_flags(o));
        out.push("--".into());
    } else {
        out.extend(docker_flags(o));
        out.push(container);
    }
    out.extend(argv.iter().cloned());
    out
}

/// `slotExecCmd(vm, argv, opts)`: Engine API `{ Cmd, User }` (KVM: `User` empty, the shim takes `-u`).
pub fn slot_exec_cmd(vm: &JsValue, argv: &[String], o: &SlotExecOpts) -> (Vec<String>, String) {
    if is_kvm_runtime(vm) {
        let mut cmd = vec![KVM_GUEST_EXEC.to_string()];
        cmd.extend(guest_exec_flags(o));
        cmd.push("--".into());
        cmd.extend(argv.iter().cloned());
        return (cmd, String::new());
    }
    (
        argv.to_vec(),
        o.user().map(str::to_string).unwrap_or_default(),
    )
}

/// What the Engine API executes for `docker exec` of [`slot_exec_argv`]: Docker slots
/// carry `-e`/`-w` as `Env`/`WorkingDir`; KVM keeps them on the shim's command line.
pub fn slot_exec_spec(vm: &JsValue, argv: &[String], o: &SlotExecOpts) -> ExecSpec {
    let (cmd, user) = slot_exec_cmd(vm, argv, o);
    let kvm = is_kvm_runtime(vm);
    ExecSpec {
        cmd,
        user,
        env: if kvm { Vec::new() } else { o.env.clone() },
        workdir: if kvm {
            None
        } else {
            o.workdir().map(str::to_string)
        },
        stdin: None,
    }
}

/// One in-slot command run.
#[derive(Clone, Debug)]
pub struct SlotRun {
    pub argv: Vec<String>,
    pub opts: SlotExecOpts,
    /// Bytes for stdin (`-i` with input). `opts.interactive` without input attaches an empty stdin.
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output: usize,
}

/// Run a command in the slot's container (KVM: in the guest through kin-guest-exec).
/// A detached run (`-d`) returns as soon as the daemon started it (exit code 0, as the CLI).
pub async fn run_in_slot<C: DockerConnector>(
    engine: &Engine<C>,
    vm: &JsValue,
    run: &SlotRun,
) -> Result<ExecCaptured, EngineError> {
    let container = slot_exec_container(vm);
    if container.is_empty() {
        return Err(EngineError {
            status: 400,
            code: "invalid_container",
            message: "容器 ID 不合法".into(),
            http_status: None,
        });
    }
    let mut spec = slot_exec_spec(vm, &run.argv, &run.opts);
    if run.opts.detach {
        engine.exec_detached(&container, &spec).await?;
        return Ok(ExecCaptured::default());
    }
    spec.stdin = match (&run.stdin, run.opts.interactive) {
        (Some(input), _) => Some(input.clone()),
        (None, true) => Some(Vec::new()),
        (None, false) => None,
    };
    engine
        .exec_capture(&container, &spec, run.timeout, run.max_output)
        .await
}

/// `{ ok, code, stdout, error }` of Node's docker-CLI runner (`runDocker`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliExecResult {
    pub ok: bool,
    /// Process exit code (`None`: killed on timeout / never ran).
    pub code: Option<i64>,
    /// stdout, trimmed.
    pub stdout: String,
    /// stderr trimmed and cut to 300 UTF-16 units (or the failure text).
    pub error: String,
}

fn js_slice(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// `Math.max(200, Number(timeoutMs) || 5000)`.
pub fn run_docker_timeout_ms(timeout_ms: Option<u64>) -> u64 {
    timeout_ms
        .filter(|t| *t > 0)
        .unwrap_or(RUN_DOCKER_DEFAULT_MS)
        .max(RUN_DOCKER_MIN_MS)
}

/// The CLI-runner view of an Engine exec outcome. Daemon refusals look like the docker
/// CLI (exit 1, `Error response from daemon: <message>`); an unreachable daemon gives the
/// CLI's connect text; a timeout gives `runDocker`'s `docker exec timeout after <ms>ms`.
pub fn cli_view(result: &Result<ExecCaptured, EngineError>, timeout_ms: u64) -> CliExecResult {
    match result {
        Ok(out) => CliExecResult {
            ok: out.exit_code == 0,
            code: Some(out.exit_code),
            stdout: js_trim(&out.stdout_text()).to_string(),
            error: js_slice(js_trim(&out.stderr_text()), 300),
        },
        Err(e) if e.code == "docker_timeout" => CliExecResult {
            ok: false,
            code: None,
            stdout: String::new(),
            error: format!("docker exec timeout after {timeout_ms}ms"),
        },
        Err(e) if e.http_status.is_some() => CliExecResult {
            ok: false,
            code: Some(1),
            stdout: String::new(),
            error: js_slice(&format!("Error response from daemon: {}", e.message), 300),
        },
        Err(e) if e.code == "docker_unavailable" => CliExecResult {
            ok: false,
            code: Some(1),
            stdout: String::new(),
            error: format!(
                "Cannot connect to the Docker daemon at unix://{}. Is the docker daemon running?",
                crate::docker_engine::DOCKER_SOCKET_PATH
            ),
        },
        Err(e) => CliExecResult {
            ok: false,
            code: None,
            stdout: String::new(),
            error: js_slice(&e.message, 300),
        },
    }
}

/// Node's retry test for KVM guest commands: `${error}\n${stderr}` mentions `guest ssh unavailable`.
pub fn guest_ssh_unavailable(r: &CliExecResult) -> bool {
    r.error.contains("guest ssh unavailable")
}
