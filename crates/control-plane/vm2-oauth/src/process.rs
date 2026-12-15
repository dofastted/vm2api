//! One-shot child process with captured output: `spawnCapturedProcess` (transport/slot-oauth.mjs:68).
//!
//! stdin is written then closed; stdout is capped at 1 MiB (over the cap: SIGKILL + `output_limit`), stderr at
//! 64 KiB; on timeout the child gets SIGKILL and the call returns at once with `timed_out`. Each complete stdout
//! line is handed to `on_line` as it arrives (the Node `readline` hook).

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::mpsc;

pub const STDOUT_LIMIT: usize = 1024 * 1024;
pub const STDERR_LIMIT: usize = 65536;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Captured {
    /// Exit code; `None` when killed, timed out or not started.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub output_limit: bool,
    /// Spawn failure (`child.once('error')`), already cut to 300 chars.
    pub spawn_error: Option<String>,
}

/// Spawn `bin argv...`, feed `stdin`, capture output. `env: None` inherits the environment (Node default).
pub async fn run_captured(
    bin: &Path,
    argv: &[String],
    stdin: &[u8],
    timeout: Duration,
    env: Option<&[(OsString, OsString)]>,
    mut on_line: impl FnMut(&str) + Send,
) -> Captured {
    let mut cmd = Command::new(bin);
    cmd.args(argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(vars) = env {
        cmd.env_clear();
        for (k, v) in vars {
            cmd.env(k, v);
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return Captured {
                spawn_error: Some(crate::js::slice_utf16(&e.to_string(), 300)),
                ..Default::default()
            };
        }
    };
    if let Some(mut pipe) = child.stdin.take() {
        let input = stdin.to_vec();
        // A child that never reads its stdin only costs this task, never the reads below.
        tokio::spawn(async move {
            let _ = pipe.write_all(&input).await;
            let _ = pipe.shutdown().await;
        });
    }
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(16);
    if let Some(mut out) = child.stdout.take() {
        tokio::spawn(async move {
            let mut buf = vec![0u8; 16384];
            while let Ok(n) = out.read(&mut buf).await {
                if n == 0 || tx.send(buf[..n].to_vec()).await.is_err() {
                    break;
                }
            }
        });
    } else {
        drop(tx);
    }
    let stderr_task = child.stderr.take().map(|mut err| {
        tokio::spawn(async move {
            let mut kept = Vec::new();
            let mut buf = vec![0u8; 8192];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if kept.len() + n <= STDERR_LIMIT {
                    kept.extend_from_slice(&buf[..n]);
                }
            }
            kept
        })
    });
    let work = async {
        let mut out = Vec::new();
        let mut line_buf: Vec<u8> = Vec::new();
        let mut output_limit = false;
        while let Some(chunk) = rx.recv().await {
            if output_limit {
                continue;
            }
            if out.len() + chunk.len() > STDOUT_LIMIT {
                output_limit = true;
                let _ = child.start_kill();
                continue;
            }
            out.extend_from_slice(&chunk);
            line_buf.extend_from_slice(&chunk);
            while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = line_buf.drain(..=pos).collect();
                let mut text = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
                if text.ends_with('\r') {
                    text.pop();
                }
                on_line(&text);
            }
        }
        if !line_buf.is_empty() && !output_limit {
            on_line(&String::from_utf8_lossy(&line_buf));
        }
        let code = child.wait().await.ok().and_then(|s| s.code());
        (code, out, output_limit)
    };
    match tokio::time::timeout(timeout.max(Duration::from_millis(1)), work).await {
        Ok((code, out, output_limit)) => {
            let err = match stderr_task {
                Some(t) => t.await.unwrap_or_default(),
                None => Vec::new(),
            };
            Captured {
                code,
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
                timed_out: false,
                output_limit,
                spawn_error: None,
            }
        }
        // The child lived in the timed-out future and was dropped with it: kill_on_drop sends SIGKILL and
        // tokio reaps it in the background.
        Err(_) => Captured {
            timed_out: true,
            ..Default::default()
        },
    }
}

/// The last non-empty trimmed stdout line parsed as JSON (`lastJsonLine`).
pub fn last_json_line(stdout: &str) -> Option<serde_json::Value> {
    let last = stdout
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim())
        .rfind(|l| !l.is_empty())?;
    serde_json::from_str(last).ok()
}
