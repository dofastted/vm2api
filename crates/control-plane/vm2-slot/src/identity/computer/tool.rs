use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::env::SlotEnv;
use crate::jscompat_local::json::js_trim;
use crate::jscompat_local::path as jspath;

pub trait ComputerTool: Send + Sync {
    fn bin(&self) -> String;
    fn exists(&self) -> bool {
        Path::new(&self.bin()).exists()
    }
    fn create_flags(&self) -> Option<BTreeSet<String>>;
    fn capabilities(&self) -> Option<serde_json::Value> {
        None
    }
    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String>;
}

pub fn parse_help_flags(text: &str) -> BTreeSet<String> {
    let b = text.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i] == b'-' && b[i + 1] == b'-' && b[i + 2].is_ascii_lowercase() {
            let mut j = i + 3;
            while j < b.len()
                && (b[j].is_ascii_lowercase() || b[j].is_ascii_digit() || b[j] == b'-')
            {
                j += 1;
            }
            out.insert(text[i..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

pub struct KinComputer {
    bin: String,
    backup_override: Option<String>,
    cache: Mutex<HashMap<String, BTreeSet<String>>>,
    caps_cache: Mutex<HashMap<String, serde_json::Value>>,
}

impl KinComputer {
    pub fn new(bin: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            backup_override: None,
            cache: Mutex::new(HashMap::new()),
            caps_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_env(env: &SlotEnv, repo_root: &str) -> Self {
        let from_env = env.trimmed("KIN_COMPUTER_BIN");
        let mut tool = Self::new(if from_env.is_empty() {
            jspath::join(&[repo_root, "bin", "kin-computer"])
        } else {
            from_env
        });
        let backup = env.trimmed("KIN_COMPUTER_BUNDLE_BACKUP");
        if !backup.is_empty() {
            tool.backup_override = Some(backup);
        }
        tool
    }

    fn effective_backup_env(&self) -> String {
        self.backup_override
            .clone()
            .or_else(|| std::env::var("KIN_COMPUTER_BUNDLE_BACKUP").ok())
            .unwrap_or_default()
    }
}

/// Cached probe of `kin-computer capabilities` keyed by `(binary_path, size, mtime, backup_env)`.
pub fn probe_kin_computer_capabilities(
    env: &SlotEnv,
    repo_root: &str,
) -> Option<serde_json::Value> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, serde_json::Value>>> =
        std::sync::OnceLock::new();
    let tool = KinComputer::from_env(env, repo_root);
    let md = fs::metadata(&tool.bin).ok()?;
    let backup_env = tool.effective_backup_env();
    let key = format!(
        "{}\0{}\0{}.{}\0{backup_env}",
        tool.bin,
        md.len(),
        md.mtime(),
        md.mtime_nsec()
    );
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().ok()?.get(&key) {
        return Some(hit.clone());
    }
    let caps = tool.capabilities()?;
    if let Ok(mut c) = cache.lock() {
        c.insert(key, caps.clone());
    }
    Some(caps)
}

fn run_with_timeout(
    argv: &[String],
    timeout_ms: u64,
    backup_override: Option<&str>,
) -> Result<(bool, String, String), String> {
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(val) = backup_override {
        cmd.env("KIN_COMPUTER_BUNDLE_BACKUP", val);
    }
    let mut child = cmd.spawn().map_err(|e| {
        let code = match e.kind() {
            std::io::ErrorKind::NotFound => "ENOENT",
            std::io::ErrorKind::PermissionDenied => "EACCES",
            _ => "EIO",
        };
        format!("spawnSync {} {code}", argv[0])
    })?;
    let mut so = child.stdout.take().expect("piped stdout");
    let mut se = child.stderr.take().expect("piped stderr");
    let t_out = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() >= deadline => {
                timed_out = true;
                // SAFETY: plain kill(2) on our own child's pid.
                unsafe {
                    libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
                }
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break None,
        }
    };
    let stdout = String::from_utf8_lossy(&t_out.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t_err.join().unwrap_or_default()).into_owned();
    if timed_out {
        return Err(first_text(
            &stderr,
            &stdout,
            &format!("spawnSync {} ETIMEDOUT", argv[0]),
        ));
    }
    Ok((status.is_some_and(|s| s.success()), stdout, stderr))
}

fn first_text(stderr: &str, stdout: &str, message: &str) -> String {
    let pick = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        message
    };
    js_trim(pick).to_string()
}

impl ComputerTool for KinComputer {
    fn bin(&self) -> String {
        self.bin.clone()
    }

    fn create_flags(&self) -> Option<BTreeSet<String>> {
        let md = fs::metadata(&self.bin).ok()?;
        let key = format!(
            "{}\0{}\0{}.{}",
            self.bin,
            md.len(),
            md.mtime(),
            md.mtime_nsec()
        );
        if let Some(hit) = self.cache.lock().ok()?.get(&key) {
            return Some(hit.clone());
        }
        let argv = [self.bin.clone(), "create".into(), "--help".into()];
        let (ok, stdout, _) =
            run_with_timeout(&argv, 15_000, self.backup_override.as_deref()).ok()?;
        if !ok {
            return None;
        }
        let found = parse_help_flags(&stdout);
        if !(found.contains("--runtime") && found.contains("--vm-id") && found.contains("--out")) {
            return None;
        }
        if let Ok(mut c) = self.cache.lock() {
            c.insert(key, found.clone());
        }
        Some(found)
    }

    fn capabilities(&self) -> Option<serde_json::Value> {
        let md = fs::metadata(&self.bin).ok()?;
        let backup_env = self.effective_backup_env();
        let key = format!(
            "{}\0{}\0{}.{}\0{}",
            self.bin,
            md.len(),
            md.mtime(),
            md.mtime_nsec(),
            backup_env
        );
        if let Some(hit) = self.caps_cache.lock().ok()?.get(&key) {
            return Some(hit.clone());
        }
        let argv = [self.bin.clone(), "capabilities".into()];
        let (ok, stdout, _) =
            run_with_timeout(&argv, 15_000, self.backup_override.as_deref()).ok()?;
        if !ok {
            return None;
        }
        let parsed: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
        if !parsed.is_object() {
            return None;
        }
        if let Ok(mut c) = self.caps_cache.lock() {
            c.insert(key, parsed.clone());
        }
        Some(parsed)
    }

    fn run(&self, argv: &[String], timeout_ms: u64) -> Result<(), String> {
        let (ok, stdout, stderr) =
            run_with_timeout(argv, timeout_ms, self.backup_override.as_deref())?;
        if ok {
            return Ok(());
        }
        let detail = first_text(
            &stderr,
            &stdout,
            &format!("Command failed: {}", argv.join(" ")),
        );
        Err(if detail.is_empty() {
            "vm-os computer identity failed".into()
        } else {
            detail
        })
    }
}

pub fn filter_computer_create_argv(
    argv: &[String],
    supported: Option<&BTreeSet<String>>,
) -> (Vec<String>, Vec<String>) {
    let Some(sup) = supported else {
        return (argv.to_vec(), Vec::new());
    };
    let mut out: Vec<String> = argv.iter().take(2).cloned().collect();
    let mut dropped = Vec::new();
    let mut i = 2;
    while i < argv.len() {
        let token = &argv[i];
        let eq = if token.starts_with("--") {
            token.find('=')
        } else {
            None
        };
        if let Some(eq) = eq.filter(|e| *e > 2) {
            if sup.contains(&token[..eq]) {
                out.push(token.clone());
            } else {
                dropped.push(token[..eq].to_string());
            }
            i += 1;
            continue;
        }
        if sup.contains(token) {
            out.push(token.clone());
            if let Some(v) = argv.get(i + 1) {
                out.push(v.clone());
            }
        } else {
            dropped.push(token.clone());
        }
        i += 2;
    }
    (out, dropped)
}
