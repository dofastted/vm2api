//! Official Claude Code in-slot bootstrap execution helpers (H-20).
//!
//! Ported from:
//! - `legacy/node/src/lib/oauth/official-cc-bootstrap.mjs` (L329-1680)
//! - `legacy/node/src/lib/oauth/official-cc-stats.mjs` (`parseOfficialCcStats`)
//! - `legacy/node/src/lib/vm/vm-runtime.mjs` (`isSlotProxyDesynced`)

use crate::BoxFut;
use crate::execution::ExecDeps;
use crate::host::node_id;
use crate::slothost::{DEFAULT_CRAG_CLAUDE_VERSION, exec_user, resolve_active_crag_claude};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;
use vm2_oauth::mode::flatten_oauth_identity;
use vm2_oauth::usage_probe::{
    is_complete_oauth_usage, norm_utilization, oauth_subscription_from_profile, parse_oauth_usage,
};
use vm2_oauth::worker::WorkerOp;
use vm2_slot::env::SlotEnv;
use vm2_slot::jscompat_local::json::{JsValue, js_trim};
use vm2_slot::json_bridge::{from_serde, to_serde};
use vm2_slot::kind::{ModeOpts, is_custom_kvm_mode, is_kvm_runtime, slot_home, slot_user};
use vm2_slot::naming::{container_name, slot_paths};
use vm2_slot::official_cc::{infer_tier, read_official_identity};
use vm2_slot::slot_exec::{SlotExecOpts, slot_exec_argv};

pub const DEFAULT_HELLO_PROMPT: &str = "hello";
pub const OFFICIAL_CC_MARKER: &str = "KIN_OFFICIAL_CC=1";
const NO_CORE_DUMP_SHELL: &str = "ulimit -c 0 2>/dev/null; exec \"$@\"";
const OFFICIAL_CC_FIND_MARKED_PID: &str = r#"for d in /proc/[0-9]*; do tr '\0' '\n' < "$d/environ" 2>/dev/null | grep -qx 'KIN_OFFICIAL_CC=1' || continue; echo "${d#/proc/}"; exit 0; done; exit 0"#;

/// Run an in-slot OAuth operation (`usage`, `profile`, `models`) via the single-writer
/// `RefreshCoordinator`.
pub type OfficialCcOauthFn =
    Arc<dyn Fn(Value, WorkerOp, u64) -> BoxFut<'static, Value> + Send + Sync>;
/// Force-refresh the slot's OAuth grant via the single-writer `RefreshCoordinator`.
pub type OfficialCcRefreshFn =
    Arc<dyn Fn(Value, u64) -> BoxFut<'static, Result<(), String>> + Send + Sync>;
/// Persist usage/profile/tier stats to `AccountQuotaBook` + `vm.json` (`officialCcStatsHandler`).
pub type OfficialCcStatsFn = Arc<dyn Fn(String, Value) -> BoxFut<'static, ()> + Send + Sync>;

/// Process-level hooks injected into `HostOfficialCc`.
#[derive(Clone, Default)]
pub struct OfficialCcHooks {
    pub oauth_op: Option<OfficialCcOauthFn>,
    pub force_refresh: Option<OfficialCcRefreshFn>,
    pub on_stats: Option<OfficialCcStatsFn>,
}

fn process_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    }
}

fn str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => vm2_oauth::js::to_string(Some(other)),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    vm2_oauth::js::truthy(v)
}

fn docker_bin() -> String {
    std::env::var("KIN_DOCKER_BIN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "docker".to_owned())
}

/// Read ELF e_machine header and map to CRAG arch (`"amd64"`, `"arm64"`, or `""`).
pub fn elf_machine_arch(file: &Path) -> &'static str {
    let Ok(mut f) = fs::File::open(file) else {
        return "";
    };
    let mut head = [0u8; 20];
    if f.read_exact(&mut head).is_err() || &head[0..4] != b"\x7fELF" {
        return "";
    }
    let machine = match head[5] {
        1 => u16::from_le_bytes([head[18], head[19]]),
        2 => u16::from_be_bytes([head[18], head[19]]),
        _ => return "",
    };
    match machine {
        62 => "amd64",
        183 => "arm64",
        _ => "",
    }
}

/// `officialCcHome(projectRoot, vmId)`.
pub fn official_cc_home(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root.join("vms").join(vm_id).join("cli-home")
}

/// `officialCcRunDir(projectRoot, vmId)`.
pub fn official_cc_run_dir(project_root: &Path, vm_id: &str) -> PathBuf {
    project_root.join("vms").join(vm_id).join("run")
}

/// `officialCcPidPath(projectRoot, vmId, name)`.
pub fn official_cc_pid_path(project_root: &Path, vm_id: &str, name: &str) -> PathBuf {
    official_cc_run_dir(project_root, vm_id).join(format!("official-cc-{name}.pid"))
}

/// `officialCcNativeCli(homeDir, { projectRoot, vm })`.
pub fn official_cc_native_cli(project_root: &Path, vm: &Value, env: &SlotEnv) -> PathBuf {
    let root = project_root.to_string_lossy();
    let resolved = resolve_active_crag_claude(
        &root,
        vm,
        false,
        DEFAULT_CRAG_CLAUDE_VERSION,
        process_arch(),
        env,
    );
    if !resolved.host_bin.is_empty() {
        return PathBuf::from(resolved.host_bin);
    }
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let mut p = official_cc_home(project_root, id)
        .join(".kin")
        .join("crag-v2");
    for seg in resolved.relative_path.split('/') {
        if !seg.is_empty() {
            p.push(seg);
        }
    }
    p
}

/// `officialCcArchMismatch(projectRoot, vm)` (`official-cc-bootstrap.mjs:329`).
pub fn official_cc_arch_mismatch(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
    package: &vm2_crag::package::FsPackageTrust,
) -> Option<(String, String)> {
    let js_vm = from_serde(vm);
    if is_kvm_runtime(&js_vm) || node_id(vm).is_some() {
        return None;
    }
    let host_arch = vm2_crag::package::normalize_crag_arch(std::env::consts::ARCH);
    if host_arch.is_empty() {
        return None;
    }
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let mut slot_arch = if !project_root.as_os_str().is_empty() && !id.is_empty() {
        elf_machine_arch(&official_cc_native_cli(project_root, vm, env)).to_owned()
    } else {
        String::new()
    };
    if slot_arch.is_empty() {
        slot_arch = package.env().slot_arch(vm);
    }
    if slot_arch.is_empty() || slot_arch == "darwin" || slot_arch == host_arch {
        return None;
    }
    Some((
        "arch_mismatch_emulated".to_owned(),
        format!(
            "official Claude Code bootstrap unsupported under cross-arch emulation (host {host_arch}, slot {slot_arch}); serving path continues via native cli-node"
        ),
    ))
}

/// `isSlotProxyDesynced(vm, projectRoot)` (`vm-runtime.mjs:932`).
pub fn is_slot_proxy_desynced(project_root: &Path, vm: &Value, env: &SlotEnv) -> bool {
    let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    if id.is_empty() {
        return false;
    }
    let js_vm = from_serde(vm);
    let paths = slot_paths(&project_root.to_string_lossy(), id, &js_vm, env);
    let Ok(raw) = fs::read_to_string(&paths.worker_config) else {
        return false;
    };
    let Ok(Value::Object(doc)) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let egress_mode = doc
        .get("egress_mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if egress_mode == "transparent" {
        return false;
    }
    let Some(want) = vm2_slot::socks::socks_proxy_endpoint(js_vm.get("proxy")) else {
        return false;
    };
    let have_url = doc
        .get("proxy_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if have_url.is_empty() {
        return true;
    }
    let have = url::Url::parse(have_url)
        .ok()
        .and_then(|u| Some(format!("{}:{}", u.host_str()?, u.port_or_known_default()?)))
        .unwrap_or_default();
    if have.is_empty() {
        return true;
    }
    want != have
}

/// `wrapOfficialCcNoCoreCmd(argv)` (`official-cc-bootstrap.mjs:319`).
pub fn wrap_official_cc_no_core_cmd(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len() + 4);
    out.push("sh".to_owned());
    out.push("-c".to_owned());
    out.push(NO_CORE_DUMP_SHELL.to_owned());
    out.push("_".to_owned());
    out.extend(argv.iter().cloned());
    out
}

/// `isOfficialCcSlashPrompt(prompt)` (`official-cc-bootstrap.mjs:957`).
pub fn is_official_cc_slash_prompt(prompt: &str) -> bool {
    let s = prompt.trim_start();
    let Some(rest) = s.strip_prefix('/') else {
        return false;
    };
    let mut chars = rest.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric())
}

fn official_cc_uid_gid(vm_id: &str, env: &SlotEnv) -> (u32, u32) {
    let o = vm2_slot::owner::official_cc_uid_gid(vm_id, env);
    let uid = if o.uid.is_finite() && o.uid >= 0.0 {
        o.uid as u32
    } else {
        10001
    };
    let gid = if o.gid.is_finite() && o.gid >= 0.0 {
        o.gid as u32
    } else {
        987
    };
    (uid, gid)
}

fn resolve_official_cc_exec_user(vm: &Value, env: &SlotEnv, uid: u32, gid: u32) -> String {
    let js_vm = from_serde(vm);
    if is_kvm_runtime(&js_vm) && is_custom_kvm_mode(&js_vm, &ModeOpts::default(), env) {
        let guest_user = exec_user(vm, env);
        if !guest_user.is_empty() {
            return guest_user;
        }
    }
    format!("{uid}:{gid}")
}

fn split_uid_gid(spec: &str, fallback_uid: u32, fallback_gid: u32) -> (String, String) {
    let mut parts = spec.split(':');
    let u = parts
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback_uid.to_string());
    let g = parts
        .next()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| fallback_gid.to_string());
    (u, g)
}

fn official_cc_common_env(
    user_home: &str,
    user_name: &str,
    timezone: &str,
    locale: &str,
) -> Vec<String> {
    vec![
        format!("HOME={user_home}"),
        format!("USER={user_name}"),
        format!("LOGNAME={user_name}"),
        format!("TMPDIR={user_home}/.cache/tmp"),
        format!("TZ={timezone}"),
        format!("LANG={locale}"),
        format!("LC_ALL={locale}"),
        format!("PATH={user_home}/.local/bin:/usr/bin:/bin"),
        "CLAUDE_CODE_HOST_REFRESH=1".to_owned(),
        OFFICIAL_CC_MARKER.to_owned(),
        "USER_TYPE=external".to_owned(),
        "CLAUDE_CODE_USE_BEDROCK=0".to_owned(),
        "CLAUDE_CODE_USE_VERTEX=0".to_owned(),
        "DISABLE_TELEMETRY=1".to_owned(),
        "DO_NOT_TRACK=1".to_owned(),
        "ANTHROPIC_BASE_URL=".to_owned(),
        "ANTHROPIC_API_KEY=".to_owned(),
        "ANTHROPIC_AUTH_TOKEN=".to_owned(),
    ]
}

fn vm_timezone(vm: &Value) -> String {
    vm.get("timezone")
        .filter(|v| truthy(Some(v)))
        .or_else(|| {
            vm.pointer("/fingerprint/timezone")
                .filter(|v| truthy(Some(v)))
        })
        .map(|v| str_or_empty(Some(v)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "UTC".to_owned())
}

fn vm_locale(vm: &Value) -> String {
    let locale = vm
        .get("locale")
        .filter(|v| truthy(Some(v)))
        .or_else(|| {
            vm.pointer("/fingerprint/locale")
                .filter(|v| truthy(Some(v)))
        })
        .map(|v| str_or_empty(Some(v)))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "en_US.UTF-8".to_owned());
    // `LANG` / `LC_ALL` of a process inside the slot: a locale its guest image can load.
    vm2_slot::kind::guest_safe_locale(
        vm.get("kernel").and_then(Value::as_str).unwrap_or(""),
        &locale,
    )
}

/// `buildOfficialCcDockerArgs(...)` (`official-cc-bootstrap.mjs:961`).
pub fn build_official_cc_docker_args(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
    prompt: &str,
) -> Vec<String> {
    let text = {
        let t = prompt.trim();
        if t.is_empty() {
            DEFAULT_HELLO_PROMPT
        } else {
            t
        }
    };
    let slash = is_official_cc_slash_prompt(text);
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let (uid, gid) = official_cc_uid_gid(vm_id, env);
    let js_vm = from_serde(vm);
    let user_home = slot_home(&js_vm, &ModeOpts::default(), env);
    let user_name = slot_user(&js_vm, &ModeOpts::default(), env);
    let exec_u = resolve_official_cc_exec_user(vm, env, uid, gid);
    let baked = node_id(vm).is_some();
    let bin = resolve_active_crag_claude(
        &project_root.to_string_lossy(),
        vm,
        baked,
        DEFAULT_CRAG_CLAUDE_VERSION,
        process_arch(),
        env,
    )
    .bin;
    let mut cli_args = vec![bin];
    if slash {
        cli_args.extend([
            text.to_owned(),
            "--print".to_owned(),
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--verbose".to_owned(),
        ]);
    } else {
        cli_args.extend([
            "-p".to_owned(),
            text.to_owned(),
            "--permission-mode".to_owned(),
            "bypassPermissions".to_owned(),
            "--output-format".to_owned(),
            "json".to_owned(),
        ]);
    }
    let tz = vm_timezone(vm);
    let locale = vm_locale(vm);
    let opts = SlotExecOpts {
        user: Some(exec_u),
        env: official_cc_common_env(&user_home, &user_name, &tz, &locale),
        workdir: Some(user_home),
        interactive: false,
        tty: false,
        detach: false,
    };
    slot_exec_argv(&js_vm, &wrap_official_cc_no_core_cmd(&cli_args), &opts)
}

/// `officialCcTurnSucceeded({ code, timedOut, raw, slash })` (`official-cc-bootstrap.mjs:1020`).
pub fn official_cc_turn_succeeded(
    code: Option<i32>,
    timed_out: bool,
    raw: &str,
    slash: bool,
) -> bool {
    let text = raw.trim();
    if code != Some(0) || timed_out || text.is_empty() {
        return false;
    }
    if slash {
        return text.lines().any(|line| {
            let row = line.trim();
            !row.is_empty() && serde_json::from_str::<Value>(row).is_ok()
        });
    }
    let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    !truthy(parsed.get("is_error")) && !truthy(parsed.get("error"))
}

fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            i += 2;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || matches!(bytes[i], b';' | b'?'))
            {
                i += 1;
            }
            while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_separator_line(line: &str) -> bool {
    line.len() >= 3
        && line
            .bytes()
            .all(|b| matches!(b, b'=' | b'-' | b'*' | b'_' | b'~'))
}

fn is_stderr_signal_line(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    if low.starts_with("assertion failed:")
        || low.starts_with("qemu:")
        || low.starts_with("fatal:")
        || low.starts_with("error:")
        || low.starts_with("oh no:")
        || low.starts_with("segfault")
        || low.starts_with("illegal instruction")
    {
        return true;
    }
    if let Some(rest) = low.strip_prefix("panic(") {
        if let Some(idx) = rest.find("):") {
            return !rest[..idx].contains(')');
        }
    }
    false
}

/// `summarizeOfficialCcStderr(stderrText, exitCode)` (`official-cc-bootstrap.mjs:358`).
pub fn summarize_official_cc_stderr(stderr_text: &str, exit_code: Option<i32>) -> Option<String> {
    let cleaned = strip_ansi(stderr_text).replace('\r', "\n");
    let lines: Vec<&str> = cleaned
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_separator_line(l))
        .collect();
    if lines.is_empty() {
        return None;
    }
    let mut picked: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for line in &lines {
        if !is_stderr_signal_line(line) || !seen.insert(*line) {
            continue;
        }
        picked.push(*line);
        if picked.len() >= 2 {
            break;
        }
    }
    let joined = if picked.is_empty() {
        lines[0].to_owned()
    } else {
        picked.join(" | ")
    };
    let detail: String = joined.chars().take(240).collect();
    Some(match exit_code {
        Some(code) => format!("official claude exit {code}: {detail}"),
        None => detail,
    })
}

fn read_stderr_snippet(err_file: &Path, max_bytes: usize) -> String {
    let Ok(mut f) = fs::File::open(err_file) else {
        return String::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let n = f.read(&mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Wait for a spawned child with a hard timeout, sending `SIGTERM` on timeout.
async fn wait_child_with_timeout(
    mut child: tokio::process::Child,
    timeout_ms: u64,
) -> (bool, Option<i32>, Option<String>) {
    let wait_ms = timeout_ms.max(200);
    match tokio::time::timeout(Duration::from_millis(wait_ms), child.wait()).await {
        Ok(Ok(status)) => (false, status.code(), None),
        Ok(Err(e)) => (false, None, Some(e.to_string().chars().take(200).collect())),
        Err(_) => {
            if let Some(pid) = child.id() {
                // SAFETY: sending SIGTERM to our own timed-out child process.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            let _ = child.kill().await;
            (true, None, None)
        }
    }
}

/// Run `docker exec` with `KIN_OFFICIAL_CC=1` to read `claude --version`.
pub async fn run_official_cc_version(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
) -> Option<String> {
    let js_vm = from_serde(vm);
    let baked = node_id(vm).is_some();
    let bin = resolve_active_crag_claude(
        &project_root.to_string_lossy(),
        vm,
        baked,
        DEFAULT_CRAG_CLAUDE_VERSION,
        process_arch(),
        env,
    )
    .bin;
    let args = slot_exec_argv(
        &js_vm,
        &wrap_official_cc_no_core_cmd(&[bin, "--version".to_owned()]),
        &SlotExecOpts {
            user: Some(exec_user(vm, env)),
            env: vec![OFFICIAL_CC_MARKER.to_owned()],
            ..Default::default()
        },
    );
    let mut cmd = Command::new(docker_bin());
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().ok()?;
    let output = tokio::time::timeout(Duration::from_secs(15), child.wait_with_output())
        .await
        .ok()?
        .ok()?;
    let trimmed = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// `runOfficialCcTurn(...)` (`official-cc-bootstrap.mjs:1044`).
pub async fn run_official_cc_turn(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
    prompt: &str,
    timeout_ms: u64,
) -> Value {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let home_dir = official_cc_home(project_root, vm_id);
    let claude_dir = home_dir.join(".claude");
    let _ = fs::create_dir_all(&claude_dir);
    let out_file = claude_dir.join("kin-official-hello.json");
    let err_file = claude_dir.join("kin-official-hello.err");
    let (uid, gid) = official_cc_uid_gid(vm_id, env);

    let open_600 = |p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(p)
    };
    let (Ok(out_f), Ok(err_f)) = (open_600(&out_file), open_600(&err_file)) else {
        return json!({
            "ok": false,
            "timed_out": false,
            "code": null,
            "error": "failed to open official claude output files",
            "parsed": null,
            "raw_len": 0,
        });
    };

    let docker_args = build_official_cc_docker_args(project_root, vm, env, prompt);
    let mut cmd = Command::new(docker_bin());
    cmd.args(&docker_args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_f))
        .stderr(Stdio::from(err_f));
    let (timed_out, code, spawn_err) = match cmd.spawn() {
        Ok(child) => wait_child_with_timeout(child, timeout_ms).await,
        Err(e) => (false, None, Some(e.to_string().chars().take(200).collect())),
    };
    let _ = std::os::unix::fs::chown(&out_file, Some(uid), Some(gid));
    let _ = std::os::unix::fs::chown(&err_file, Some(uid), Some(gid));

    let slash = prompt.trim().starts_with('/');
    let raw = fs::read_to_string(&out_file)
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let parsed = if !raw.is_empty() && !slash {
        serde_json::from_str::<Value>(&raw).ok()
    } else {
        None
    };
    let ok = official_cc_turn_succeeded(code, timed_out, &raw, slash);
    let stderr_summary = if !ok && !timed_out && spawn_err.is_none() {
        summarize_official_cc_stderr(&read_stderr_snippet(&err_file, 16_384), code)
    } else {
        None
    };
    let error = spawn_err.or(stderr_summary);
    json!({
        "ok": ok,
        "timed_out": timed_out,
        "code": code,
        "error": error,
        "parsed": parsed,
        "raw_len": raw.len(),
    })
}

// ------------------------------------------------------------------ parseOfficialCcStats

fn official_stats_text(raw: &Value) -> String {
    match raw {
        Value::Null => String::new(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return String::new();
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return official_stats_text(&parsed);
            }
            trimmed.to_owned()
        }
        Value::Object(m) => {
            if let Some(Value::String(r)) = m.get("result") {
                return r.clone();
            }
            if let Some(Value::String(t)) = m.get("text") {
                return t.clone();
            }
            serde_json::to_string(raw).unwrap_or_default()
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn cli_utilization_from_text(text: &str) -> Option<Value> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let Value::Object(doc) = serde_json::from_str::<Value>(trimmed).ok()? else {
        return None;
    };
    if truthy(doc.get("five_hour"))
        || truthy(doc.get("seven_day"))
        || truthy(doc.get("seven_day_sonnet"))
        || truthy(doc.get("seven_day_opus"))
        || truthy(doc.get("seven_day_oauth_apps"))
        || truthy(doc.get("extra_usage"))
        || matches!(doc.get("error"), Some(Value::String(_)))
    {
        Some(Value::Object(doc))
    } else {
        None
    }
}

fn usage_from_limits(rate_limits: Option<&Value>) -> Option<Value> {
    let rl = rate_limits?.as_object()?;
    let limits = rl.get("limits")?.as_array()?;
    let win = |row: Option<&Value>| -> Value {
        match row {
            Some(r) => json!({
                "utilization": r.get("percent").cloned().unwrap_or(Value::Null),
                "resets_at": r.get("resets_at").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
            }),
            None => Value::Null,
        }
    };
    let by_kind = |kind: &str| {
        limits.iter().find(|row| {
            row.get("kind")
                .and_then(Value::as_str)
                .is_some_and(|k| k.eq_ignore_ascii_case(kind))
        })
    };
    let scoped_sonnet = limits.iter().find(|row| {
        row.get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("weekly_scoped"))
            && row
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_ascii_lowercase().contains("sonnet"))
    });
    Some(json!({
        "five_hour": win(by_kind("session")),
        "seven_day": win(by_kind("weekly_all")),
        "seven_day_sonnet": win(scoped_sonnet),
        "limits": limits,
        "extra_usage": rl.get("extra_usage").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
    }))
}

fn official_usage_events(raw: &Value) -> Option<(Option<Value>, Option<Value>)> {
    let text = raw.as_str()?;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    let mut events = Vec::new();
    for line in lines {
        if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(line) {
            events.push(v);
        }
    }
    if events.is_empty() {
        return None;
    }
    let report = events
        .iter()
        .find_map(|e| e.get("usage_report").filter(|r| r.is_object()).cloned());
    let result = events
        .iter()
        .rev()
        .find(|e| e.get("type").and_then(Value::as_str) == Some("result"))
        .cloned();
    Some((report, result))
}

fn usage_from_text_rows(text: &str) -> Option<Value> {
    let mut five_hour = None;
    let mut seven_day = None;
    let mut seven_day_sonnet = None;
    let mut limits: Vec<Value> = Vec::new();
    let mut matched = false;
    for line in text.lines() {
        let trimmed = line.trim();
        let low = trimmed.to_ascii_lowercase();
        if !low.starts_with("current ") {
            continue;
        }
        let Some(colon) = trimmed.find(':') else {
            continue;
        };
        let label = &trimmed["current ".len()..colon];
        let after = trimmed[colon + 1..].trim_start();
        let num_str: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let rest_after_num = after[num_str.len()..].trim_start();
        if num_str.is_empty() || !rest_after_num.to_ascii_lowercase().starts_with("% used") {
            continue;
        }
        let Ok(pct) = num_str.parse::<f64>() else {
            continue;
        };
        matched = true;
        if label.eq_ignore_ascii_case("session") {
            five_hour = Some(json!({ "utilization": pct }));
            continue;
        }
        let label_low = label.to_ascii_lowercase();
        if label_low.starts_with("week (") && label.ends_with(')') {
            let scope = &label[6..label.len() - 1];
            if scope.eq_ignore_ascii_case("all models") {
                seven_day = Some(json!({ "utilization": pct }));
            } else if scope.eq_ignore_ascii_case("sonnet only") {
                seven_day_sonnet = Some(json!({ "utilization": pct }));
            } else {
                limits.push(json!({
                    "kind": "weekly_scoped",
                    "percent": pct,
                    "scope": { "model": { "display_name": scope } },
                }));
            }
        }
    }
    if !matched {
        return None;
    }
    let limits_present = five_hour.is_some() && seven_day.is_some();
    let mut m = Map::new();
    m.insert("limits".into(), Value::Array(limits));
    if let Some(v) = five_hour {
        m.insert("five_hour".into(), v);
    }
    if let Some(v) = seven_day {
        m.insert("seven_day".into(), v);
    }
    if let Some(v) = seven_day_sonnet {
        m.insert("seven_day_sonnet".into(), v);
    }
    m.insert("limits_present".into(), Value::Bool(limits_present));
    Some(Value::Object(m))
}

fn extract_pct_near(text: &str, keyword: &str) -> Option<f64> {
    let low = text.to_ascii_lowercase();
    let idx = low.find(keyword)?;
    let tail = &text[idx + keyword.len()..];
    let window: String = tail.chars().take(48).collect();
    let mut chars = window.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() {
            let mut digits = String::from(c);
            while let Some(&n) = chars.peek() {
                if n.is_ascii_digit() || n == '.' {
                    digits.push(n);
                    chars.next();
                } else {
                    break;
                }
            }
            while matches!(chars.peek(), Some(ch) if ch.is_whitespace()) {
                chars.next();
            }
            if chars.peek() == Some(&'%') {
                return norm_utilization(Some(&Value::String(digits)));
            }
        }
    }
    None
}

fn text_window(util: Option<f64>) -> Value {
    let Some(u) = util else {
        return Value::Null;
    };
    let pct = (u * 1000.0).round() / 10.0;
    let status = if u >= 1.0 {
        "rejected"
    } else if u >= 0.85 {
        "allowed_warning"
    } else {
        "allowed"
    };
    json!({
        "utilization": u,
        "utilization_pct": pct,
        "resets_at": null,
        "status": status,
    })
}

/// `parseOfficialCcStats(raw)` (`official-cc-stats.mjs:157`).
pub fn parse_official_cc_stats(raw: &Value) -> Value {
    if let Some((report, result)) = official_usage_events(raw) {
        let from_report = report
            .as_ref()
            .and_then(|r| usage_from_limits(r.get("rate_limits")));
        let from_result = result
            .as_ref()
            .and_then(|r| r.get("result"))
            .and_then(Value::as_str)
            .and_then(cli_utilization_from_text);
        let input = from_report
            .or(from_result)
            .or(result)
            .unwrap_or_else(|| json!(""));
        let mut base = parse_official_cc_stats(&input);
        let lp = base.get("limits_present") == Some(&Value::Bool(true));
        if let Some(m) = base.as_object_mut() {
            m.insert("limits_present".into(), Value::Bool(lp));
        }
        return base;
    }

    let structured: Option<Value> = match raw {
        Value::Object(_) => Some(raw.clone()),
        Value::String(s) => serde_json::from_str::<Value>(s.trim())
            .ok()
            .filter(Value::is_object),
        _ => None,
    };

    if let Some(embedded) = structured
        .as_ref()
        .and_then(|s| s.get("result"))
        .and_then(Value::as_str)
        .and_then(cli_utilization_from_text)
    {
        return parse_official_cc_stats(&embedded);
    }

    let has_direct_usage = structured.as_ref().is_some_and(|s| {
        truthy(s.get("five_hour")) || truthy(s.get("seven_day")) || truthy(s.get("limits"))
    });
    if !has_direct_usage {
        if let Some(mut from_text) = usage_from_text_rows(&official_stats_text(raw)) {
            let limits_present = from_text.get("limits_present") == Some(&Value::Bool(true));
            if let Some(fable) = structured.as_ref().and_then(|s| s.get("fable")).cloned() {
                if let Some(m) = from_text.as_object_mut() {
                    m.insert("fable".into(), fable);
                }
            }
            let mut base = parse_official_cc_stats(&from_text);
            if let Some(m) = base.as_object_mut() {
                if !limits_present {
                    m.insert("account_tier".into(), Value::Null);
                }
                m.insert("limits_present".into(), Value::Bool(limits_present));
            }
            return base;
        }
    }

    let from_official_api = structured
        .as_ref()
        .filter(|s| {
            truthy(s.get("five_hour"))
                || truthy(s.get("seven_day"))
                || truthy(s.get("limits"))
                || truthy(s.get("model_scoped"))
        })
        .map(parse_oauth_usage);

    let nested = structured.as_ref().and_then(|s| {
        s.get("usage")
            .or_else(|| s.get("stats"))
            .or_else(|| s.get("data"))
            .filter(|v| v.is_object())
    });
    let from_nested = nested
        .filter(|n| truthy(n.get("five_hour")) || truthy(n.get("seven_day")))
        .map(parse_oauth_usage);

    let text = official_stats_text(raw);
    let pick_w = |k: &str| {
        from_official_api
            .as_ref()
            .and_then(|u| u.get(k))
            .filter(|v| truthy(Some(v)))
            .or_else(|| {
                from_nested
                    .as_ref()
                    .and_then(|u| u.get(k))
                    .filter(|v| truthy(Some(v)))
            })
            .cloned()
    };

    let five_hour = pick_w("five_hour").unwrap_or_else(|| {
        text_window(extract_pct_near(&text, "5-hour").or_else(|| extract_pct_near(&text, "5 hour")))
    });
    let seven_day = pick_w("seven_day").unwrap_or_else(|| {
        text_window(
            extract_pct_near(&text, "7-day")
                .or_else(|| extract_pct_near(&text, "7 day"))
                .or_else(|| extract_pct_near(&text, "weekly")),
        )
    });
    let seven_day_oi = pick_w("seven_day_oi").unwrap_or(Value::Null);
    let extra = pick_w("extra_usage").unwrap_or(Value::Null);
    let usage_has_fable = from_official_api
        .as_ref()
        .and_then(|u| u.get("usage_has_fable"))
        .filter(|v| !v.is_null())
        .or_else(|| {
            from_nested
                .as_ref()
                .and_then(|u| u.get("usage_has_fable"))
                .filter(|v| !v.is_null())
        })
        .cloned()
        .unwrap_or(Value::Null);

    let mut probe_obj = Map::new();
    probe_obj.insert("five_hour".into(), five_hour.clone());
    probe_obj.insert("seven_day".into(), seven_day.clone());
    probe_obj.insert(
        "seven_day_sonnet".into(),
        pick_w("seven_day_sonnet").unwrap_or(Value::Null),
    );
    probe_obj.insert(
        "seven_day_opus".into(),
        pick_w("seven_day_opus").unwrap_or(Value::Null),
    );
    probe_obj.insert(
        "seven_day_oauth_apps".into(),
        pick_w("seven_day_oauth_apps").unwrap_or(Value::Null),
    );
    probe_obj.insert("seven_day_oi".into(), seven_day_oi.clone());
    probe_obj.insert("extra_usage".into(), extra.clone());
    probe_obj.insert("usage_has_fable".into(), usage_has_fable.clone());
    if let Some(fable) = structured.as_ref().and_then(|s| s.get("fable")).cloned() {
        probe_obj.insert("fable".into(), fable);
    }
    let tier_js = from_serde(&Value::Object(probe_obj.clone()));
    let account_tier = tier_js.as_object().and_then(infer_tier).map(str::to_owned);
    let limits_present = structured
        .as_ref()
        .is_some_and(|s| is_complete_oauth_usage(s, from_official_api.as_ref()));

    let ok = truthy(Some(&five_hour))
        || truthy(Some(&seven_day))
        || truthy(Some(&seven_day_oi))
        || truthy(Some(&extra))
        || account_tier.is_some();
    let error = structured
        .as_ref()
        .and_then(|s| s.get("error"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    json!({
        "ok": ok,
        "account_tier": if limits_present { account_tier } else { None },
        "limits_present": limits_present,
        "error": error,
        "source": "official-cc-usage-cli",
        "text_len": text.len(),
        "five_hour": five_hour,
        "seven_day": seven_day,
        "seven_day_sonnet": probe_obj["seven_day_sonnet"],
        "seven_day_opus": probe_obj["seven_day_opus"],
        "seven_day_oauth_apps": probe_obj["seven_day_oauth_apps"],
        "seven_day_oi": seven_day_oi,
        "extra_usage": extra,
        "usage_has_fable": usage_has_fable,
    })
}

/// `runOfficialCcUsage` over in-slot OAuth (`official-cc-bootstrap.mjs:1189`).
pub async fn run_official_cc_usage(
    vm: &Value,
    oauth_op: &OfficialCcOauthFn,
    timeout_ms: u64,
) -> Value {
    let res = oauth_op(vm.clone(), WorkerOp::Usage, timeout_ms).await;
    let ok = res.get("ok") == Some(&Value::Bool(true));
    let err = if ok {
        Value::Null
    } else {
        res.pointer("/body/error/code")
            .or_else(|| res.pointer("/error/code"))
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let stats = if ok {
        parse_official_cc_stats(res.get("body").unwrap_or(&Value::Null))
    } else {
        Value::Null
    };
    json!({
        "ok": ok,
        "code": if ok { 0 } else { 1 },
        "timed_out": false,
        "error": err,
        "stats": stats,
        "attempts": 1,
    })
}

/// `collectOfficialCcAccount(exec)` (`official-cc-bootstrap.mjs:1214`).
pub async fn collect_official_cc_account(
    vm: &Value,
    oauth_op: &OfficialCcOauthFn,
    now_ms: i64,
) -> Value {
    let (profile, models) = tokio::join!(
        oauth_op(vm.clone(), WorkerOp::Profile, 30_000),
        oauth_op(vm.clone(), WorkerOp::Models, 30_000),
    );
    let profile_ok = profile.get("ok") == Some(&Value::Bool(true));
    let models_ok = models.get("ok") == Some(&Value::Bool(true));

    let identity =
        profile_ok.then(|| flatten_oauth_identity(profile.get("body").unwrap_or(&Value::Null)));
    let subscription = if profile_ok {
        let sub =
            oauth_subscription_from_profile(profile.get("body").unwrap_or(&Value::Null), now_ms);
        (!sub.is_null()).then_some(sub)
    } else {
        None
    };
    let tier = subscription
        .as_ref()
        .and_then(|s| s.get("subscription_type"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let rate_limit_tier = subscription
        .as_ref()
        .and_then(|s| s.get("rate_limit_tier"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let available_models = if models_ok {
        let list: Vec<Value> = models
            .pointer("/body/data")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str))
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        Value::Array(list)
    } else {
        Value::Null
    };

    let err_of = |res: &Value| -> Value {
        res.pointer("/body/error/code")
            .or_else(|| res.pointer("/error/code"))
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| {
                let st = res.get("status").and_then(Value::as_u64).unwrap_or(0);
                Value::String(format!("http_{st}"))
            })
    };

    json!({
        "account_tier": tier.clone().unwrap_or(Value::Null),
        "subscription_type": tier.unwrap_or(Value::Null),
        "rate_limit_tier": rate_limit_tier.unwrap_or(Value::Null),
        "subscription_profile": subscription.unwrap_or(Value::Null),
        "email": identity.as_ref().and_then(|i| i.email.clone()),
        "account_uuid": identity.as_ref().and_then(|i| i.account_uuid.clone()),
        "org_uuid": identity.as_ref().and_then(|i| i.org_uuid.clone()),
        "profile_ok": profile_ok,
        "profile_error": if profile_ok { Value::Null } else { err_of(&profile) },
        "available_models": available_models,
        "models_error": if models_ok { Value::Null } else { err_of(&models) },
    })
}

// ------------------------------------------------------------------ resident CLI

pub struct ResidentLaunch {
    pub exec_user: String,
    pub exec_uid: String,
    pub exec_gid: String,
    pub user_home: String,
    pub user_name: String,
    pub bin: String,
    pub exec_argv: Vec<String>,
}

/// `buildOfficialCcResidentLaunch(...)` (`official-cc-bootstrap.mjs:399`).
pub fn build_official_cc_resident_launch(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
) -> ResidentLaunch {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let (uid, gid) = official_cc_uid_gid(vm_id, env);
    let js_vm = from_serde(vm);
    let user_home = slot_home(&js_vm, &ModeOpts::default(), env);
    let user_name = slot_user(&js_vm, &ModeOpts::default(), env);
    let exec_u = resolve_official_cc_exec_user(vm, env, uid, gid);
    let (exec_uid, exec_gid) = split_uid_gid(&exec_u, uid, gid);
    let baked = node_id(vm).is_some();
    let bin = resolve_active_crag_claude(
        &project_root.to_string_lossy(),
        vm,
        baked,
        DEFAULT_CRAG_CLAUDE_VERSION,
        process_arch(),
        env,
    )
    .bin;
    let tz = vm_timezone(vm);
    let locale = vm_locale(vm);
    let exec_argv = slot_exec_argv(
        &js_vm,
        &wrap_official_cc_no_core_cmd(std::slice::from_ref(&bin)),
        &SlotExecOpts {
            user: Some(exec_u.clone()),
            env: official_cc_common_env(&user_home, &user_name, &tz, &locale),
            workdir: Some(user_home.clone()),
            interactive: true,
            tty: true,
            detach: false,
        },
    );
    ResidentLaunch {
        exec_user: exec_u,
        exec_uid,
        exec_gid,
        user_home,
        user_name,
        bin,
        exec_argv,
    }
}

/// `startOfficialCcResidentProcess(...)` (`official-cc-bootstrap.mjs:457`).
pub fn start_official_cc_resident_process(
    project_root: &Path,
    vm: &Value,
    env: &SlotEnv,
) -> Result<u32, String> {
    let vm_id = vm.get("id").and_then(Value::as_str).unwrap_or("");
    let script = project_root.join("scripts").join("official-cc-resident.py");
    let run_dir = official_cc_run_dir(project_root, vm_id);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&run_dir)
        .map_err(|e| e.to_string())?;
    let pid_file = official_cc_pid_path(project_root, vm_id, "resident");
    let launch = build_official_cc_resident_launch(project_root, vm, env);
    let argv_json = serde_json::to_string(&launch.exec_argv).map_err(|e| e.to_string())?;
    let tz = vm_timezone(vm);
    let locale = vm_locale(vm);

    let mut cmd = std::process::Command::new("python3");
    cmd.arg(&script)
        .env("KIN_CONTAINER", container_name(vm_id))
        .env("KIN_UID", &launch.exec_uid)
        .env("KIN_GID", &launch.exec_gid)
        .env("KIN_SLOT_HOME", &launch.user_home)
        .env("KIN_SLOT_USER", &launch.user_name)
        .env("KIN_CLI_BIN", &launch.bin)
        .env("TZ", &tz)
        .env("LANG", &locale)
        .env("LC_ALL", &locale)
        .env("KIN_DOCKER_ARGV", &argv_json)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setsid` is async-signal-safe and detaches the resident helper into its own session.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let child = cmd.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&pid_file)
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, format!("{pid}\n").as_bytes()).map_err(|e| e.to_string())?;
    Ok(pid)
}

/// `inspectOfficialCcResident(vmId, vm)` (`official-cc-bootstrap.mjs:262`).
pub async fn inspect_official_cc_resident(vm: &Value) -> (bool, Option<u32>) {
    let js_vm = from_serde(vm);
    let args = slot_exec_argv(
        &js_vm,
        &[
            "sh".to_owned(),
            "-c".to_owned(),
            OFFICIAL_CC_FIND_MARKED_PID.to_owned(),
        ],
        &SlotExecOpts::default(),
    );
    let mut cmd = Command::new(docker_bin());
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(child) = cmd.spawn() else {
        return (false, None);
    };
    let Ok(Ok(out)) = tokio::time::timeout(Duration::from_secs(8), child.wait_with_output()).await
    else {
        return (false, None);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let pid = js_trim(&text).parse::<u32>().ok().filter(|p| *p > 1);
    (pid.is_some(), pid)
}

/// `finalizeOfficialCcTelemetry(projectRoot, vmId, { publish: true, routing })`
/// (`official-cc-bootstrap.mjs:1121`).
pub async fn finalize_official_cc_telemetry(deps: &ExecDeps, vm_id: &str) -> Value {
    let mut failed = json!({
        "ok": false,
        "wrote": false,
        "enabled": false,
        "official": false,
        "seed_aligned": false,
        "published": false,
        "applied": false,
    });
    if deps.project_root.as_os_str().is_empty() || vm_id.is_empty() {
        failed["error"] = json!("invalid_vm");
        return failed;
    }
    let Some(vm_obj) = deps.lifecycle.read_record(vm_id) else {
        failed["error"] = json!("vm_not_found");
        return failed;
    };
    let vm = to_serde(&JsValue::Object(vm_obj));
    let home_dir = official_cc_home(&deps.project_root, vm_id);
    let identity = read_official_identity(&home_dir);
    let enabled = vm.pointer("/seed_policy/telemetry_disabled") == Some(&Value::Bool(false));
    let official = identity.get("user_id").is_some_and(JsValue::truthy)
        || identity.get("machine_id").is_some_and(JsValue::truthy);
    let routing = (deps.routing)();
    let res =
        crate::telemetry::apply_native_telemetry(deps, &vm, &routing, false, 6000, false).await;
    let ok = res.get("ok") == Some(&Value::Bool(true));
    let err = if ok {
        Value::Null
    } else {
        res.get("code")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!("telemetry_publish_failed"))
    };
    json!({
        "ok": ok,
        "wrote": res.get("wrote") == Some(&Value::Bool(true)),
        "enabled": enabled,
        "official": official,
        "seed_aligned": res.pointer("/seed/wrote") == Some(&Value::Bool(true)),
        "published": res.get("published") == Some(&Value::Bool(true)),
        "applied": res.get("applied") == Some(&Value::Bool(true)),
        "state": res.get("state").filter(|v| truthy(Some(v))).cloned().unwrap_or(Value::Null),
        "error": err,
    })
}
