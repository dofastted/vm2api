//! KVM runners route exec through `kin-guest-exec` with empty Engine `User` (shim handles `-u`/`-e`/`-w`)
//! and map unreachable sshd (255) to exit 1 + `guest ssh unavailable`.

use std::time::Duration;

use crate::docker_engine::{DockerConnector, Engine, EngineError, ExecCaptured, ExecSpec};
use crate::jscompat_local::json::{JsValue, js_trim};
use crate::kind::is_kvm_runtime;

pub const KVM_GUEST_EXEC: &str = "/usr/local/bin/kin-guest-exec";
fn truthy_string(v: Option<&JsValue>) -> Option<String> {
    v.filter(|x| x.truthy()).map(JsValue::to_js_string)
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlotExecOpts {
    pub user: Option<String>,
    pub env: Vec<String>,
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

#[derive(Clone, Debug)]
pub struct SlotRun {
    pub argv: Vec<String>,
    pub opts: SlotExecOpts,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Duration,
    pub max_output: usize,
}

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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CliExecResult {
    pub ok: bool,
    pub code: Option<i64>,
    pub stdout: String,
    pub error: String,
}

fn js_slice(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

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

pub fn guest_ssh_unavailable(r: &CliExecResult) -> bool {
    r.error.contains("guest ssh unavailable")
}
