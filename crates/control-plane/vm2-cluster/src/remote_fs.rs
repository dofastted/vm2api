//! File operations on a node over its SSH link (`cluster/remote-fs.mjs`).
//!
//! Writes are temp + rename (kin-kernel hot-reloads kernel.json and must never see half a
//! file); the temp is opened `O_EXCL` (never follows a planted symlink) and mode / owner are set
//! on the open handle. Reads refuse symlinks (`iflag=nofollow`, or a regular-file check on BSD
//! dd). Directory scripts never follow a final component.

use std::time::Duration;

use base64::Engine as _;

use crate::error::{ClusterError, ClusterResult};
use crate::ssh::session::{SshSession, exec_collect, shell_quote};
use crate::ssh::sftp::{FX_NO_SUCH_FILE, Sftp, SftpError};
use crate::ssh::text::{js_slice_tail, js_trim};

/// SFTP WRITE payloads stay under the 32 KiB every server accepts.
pub const WRITE_CHUNK: usize = 32 * 1024;
pub const WRITE_WINDOW: usize = 32;

/// Owner of a written file (`{ uid, gid }`, only for a root SSH session).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

/// Source of the random names (`crypto.randomBytes(8)` / `crypto.randomUUID()`); tests pin it.
pub trait NameRng: Send + Sync {
    fn hex8(&self) -> String;
    fn uuid(&self) -> String;
}

/// OS randomness.
pub struct OsRng;

impl NameRng for OsRng {
    fn hex8(&self) -> String {
        vm2_slot::util::random_hex(8).unwrap_or_else(|_| "0".repeat(16))
    }
    fn uuid(&self) -> String {
        vm2_slot::lifecycle::power::uuid_v4()
    }
}

fn sftp_error(err: &SftpError, what: &str) -> ClusterError {
    ClusterError::new(502, "sftp_failed", format!("{what}：{}", err.message))
}

/// `path.posix.dirname`.
pub fn posix_dirname(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/".into();
    }
    match trimmed.rfind('/') {
        None => ".".into(),
        Some(0) => "/".into(),
        Some(i) => {
            let d = trimmed[..i].trim_end_matches('/');
            if d.is_empty() {
                "/".into()
            } else {
                d.to_string()
            }
        }
    }
}

/// `writeRemoteFile(sftp, file, data, { mode, owner, timeoutMs })`.
pub async fn write_remote_file(
    sftp: &dyn Sftp,
    rng: &dyn NameRng,
    file: &str,
    data: &[u8],
    mode: u32,
    owner: Option<Owner>,
    timeout: Option<Duration>,
) -> ClusterResult<()> {
    let work = write_body(sftp, rng, file, data, mode, owner, &|| true);
    match timeout {
        None => work.await,
        Some(t) => match tokio::time::timeout(t, work).await {
            Ok(r) => r,
            Err(_) => Err(ClusterError::new(
                504,
                "sftp_timeout",
                format!("写入超时：{file}"),
            )),
        },
    }
}

pub(crate) async fn write_body(
    sftp: &dyn Sftp,
    rng: &dyn NameRng,
    file: &str,
    data: &[u8],
    mode: u32,
    owner: Option<Owner>,
    can_publish: &(dyn Fn() -> bool + Sync),
) -> ClusterResult<()> {
    let dir = posix_dirname(file);
    let tmp = format!(
        "{}/.kin-{}.tmp",
        if dir == "/" { "" } else { &dir },
        rng.hex8()
    );
    let mut handle = None;
    let result: Result<(), SftpError> = async {
        let h = sftp.open_excl(&tmp, 0o600).await?;
        handle = Some(h.clone());
        let mut start = 0;
        while start < data.len() {
            let end = data.len().min(start + WRITE_CHUNK * WRITE_WINDOW);
            let mut writes = Vec::new();
            let mut off = start;
            while off < end {
                let len = WRITE_CHUNK.min(data.len() - off);
                writes.push(sftp.write(&h, off as u64, &data[off..off + len]));
                off += WRITE_CHUNK;
            }
            let settled = futures_join_all(writes).await;
            if let Some(Err(e)) = settled.into_iter().find(Result::is_err) {
                return Err(e);
            }
            start += WRITE_CHUNK * WRITE_WINDOW;
        }
        sftp.fchmod(&h, mode).await?;
        if let Some(o) = owner {
            sftp.fchown(&h, o.uid, o.gid).await?;
        }
        sftp.close(&h).await?;
        handle = None;
        if !can_publish() {
            return Err(SftpError::new(
                crate::ssh::sftp::FX_FAILURE,
                "主控让权，取消文件发布",
            ));
        }
        sftp.rename(&tmp, file).await?;
        Ok(())
    }
    .await;
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            if let Some(h) = handle {
                let _ = sftp.close(&h).await;
            }
            let _ = sftp.unlink(&tmp).await;
            Err(sftp_error(&e, &format!("写入 {file} 失败")))
        }
    }
}

/// `Promise.allSettled` over futures polled together (keeps request order on the wire).
async fn futures_join_all<F: std::future::Future>(futs: Vec<F>) -> Vec<F::Output> {
    let mut pinned: Vec<_> = futs.into_iter().map(Box::pin).collect();
    // Poll all of them concurrently; the first poll of each sends its request in index order.
    let mut done: Vec<Option<F::Output>> = (0..pinned.len()).map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (i, f) in pinned.iter_mut().enumerate() {
            if done[i].is_none() {
                match f.as_mut().poll(cx) {
                    std::task::Poll::Ready(v) => done[i] = Some(v),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    done.into_iter().flatten().collect()
}

/// `remoteFileSha256(client, file)`: regular-file hash, `None` when missing; a symlink is not hashed.
pub async fn remote_file_sha256(s: &dyn SshSession, file: &str) -> ClusterResult<Option<String>> {
    let script = format!(
        "f={}; if [ -L \"$f\" ] || [ ! -f \"$f\" ]; then exit 3; fi; sha256sum \"$f\"",
        shell_quote(file)
    );
    let r = exec_collect(
        s,
        &format!("sh -c {}", shell_quote(&script)),
        Duration::from_millis(120_000),
        4096,
    )
    .await?;
    if r.code == Some(3) {
        return Ok(None);
    }
    if r.code != Some(0) {
        let detail = if r.stderr.is_empty() {
            exit_text(r.code)
        } else {
            r.stderr.clone()
        };
        let detail = js_slice_tail(js_trim(&detail), 200);
        return Err(ClusterError::new(
            502,
            "remote_hash_failed",
            format!("校验 {file} 失败：{detail}"),
        ));
    }
    let hash = js_trim(&r.stdout)
        .split(crate::ssh::text::is_js_space)
        .next()
        .unwrap_or("")
        .to_string();
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(ClusterError::new(
            502,
            "remote_hash_failed",
            format!("校验 {file} 返回异常"),
        ));
    }
    Ok(Some(hash))
}

/// `` `exit ${code}` `` (`null` prints as `exit null`).
pub fn exit_text(code: Option<i64>) -> String {
    match code {
        Some(c) => format!("exit {c}"),
        None => "exit null".into(),
    }
}

/// The script of `readRemoteFileNoFollow` (exported for the goldens).
pub fn read_no_follow_script(file: &str, cap: usize) -> String {
    let blocks = 1.max(cap.div_ceil(65536));
    [
        format!(
            "set -o pipefail; f={}; [ -e \"$f\" ] || [ -L \"$f\" ] || exit 3;",
            shell_quote(file)
        ),
        "if dd if=/dev/null of=/dev/null iflag=nofollow 2>/dev/null; then".to_string(),
        format!("dd if=\"$f\" iflag=nofollow,nonblock bs=65536 count={blocks} status=none;"),
        "else if [ -L \"$f\" ] || [ ! -f \"$f\" ]; then echo \"not a regular file\" >&2; exit 4; fi;".to_string(),
        format!(
            "dd if=\"$f\" bs=65536 count={blocks} 2>/dev/null; fi | head -c {cap} | base64 | tr -d '\\n'"
        ),
    ]
    .join(" ")
}

/// `readRemoteFileNoFollow(client, file, { maxBytes = 1 MiB })`.
pub async fn read_remote_file_no_follow(
    s: &dyn SshSession,
    file: &str,
    max_bytes: Option<usize>,
) -> ClusterResult<Option<Vec<u8>>> {
    let cap = max_bytes.filter(|n| *n > 0).unwrap_or(1 << 20).max(1);
    let script = read_no_follow_script(file, cap);
    let budget = cap.div_ceil(3) * 4 + 64;
    let r = exec_collect(
        s,
        &format!("bash -c {}", shell_quote(&script)),
        Duration::from_millis(15_000),
        budget.max(cap * 2),
    )
    .await?;
    if r.code == Some(3) {
        return Ok(None);
    }
    if r.code != Some(0) {
        let detail = if r.stderr.is_empty() {
            exit_text(r.code)
        } else {
            r.stderr.clone()
        };
        let detail = js_slice_tail(js_trim(&detail), 200);
        return Err(ClusterError::new(
            502,
            "remote_read_refused",
            format!("读取 {file} 被拒绝：{detail}"),
        ));
    }
    let mut bytes = node_base64_decode(js_trim(&r.stdout));
    bytes.truncate(cap);
    Ok(Some(bytes))
}

/// `Buffer.from(s, 'base64')`: lenient (stops at the first invalid character, padding optional).
pub fn node_base64_decode(s: &str) -> Vec<u8> {
    let clean: String = s
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '-' | '_' | '='))
        .filter(|c| *c != '=')
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    let usable = clean.len() - if clean.len() % 4 == 1 { 1 } else { 0 };
    base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(&clean[..usable])
        .unwrap_or_default()
}

/// `remoteSymlink(sftp, target, linkPath)`: atomic replace, no-op when already right.
pub async fn remote_symlink(
    sftp: &dyn Sftp,
    rng: &dyn NameRng,
    target: &str,
    link_path: &str,
) -> ClusterResult<()> {
    let tmp = format!("{link_path}.{}.tmp", rng.uuid());
    let mut created = false;
    let r: Result<(), SftpError> = async {
        let stat = match sftp.lstat(link_path).await {
            Ok(s) => Some(s),
            Err(e) if e.code == FX_NO_SUCH_FILE => None,
            Err(e) => return Err(e),
        };
        if stat.as_ref().is_some_and(|s| s.is_symlink())
            && sftp.readlink(link_path).await? == target
        {
            return Ok(());
        }
        sftp.symlink(target, &tmp).await?;
        created = true;
        sftp.rename(&tmp, link_path).await?;
        Ok(())
    }
    .await;
    match r {
        Ok(()) => Ok(()),
        Err(e) => {
            if created {
                let _ = sftp.unlink(&tmp).await;
            }
            Err(sftp_error(&e, &format!("创建链接 {link_path} 失败")))
        }
    }
}

/// `privateDirectoriesScript(dirs, owner)`.
pub fn private_directories_script(dirs: &[String], owner: Option<Owner>) -> String {
    let own = match owner {
        None => String::new(),
        Some(o) => format!(
            "find -P \"$d\" -maxdepth 0 -type d -exec chown {}:{} {{}} + || exit 1;",
            o.uid, o.gid
        ),
    };
    dirs.iter()
        .map(|dir| {
            [
                format!("d={};", shell_quote(dir)),
                "if [ -L \"$d\" ]; then rm \"$d\" || exit 1; fi;".into(),
                "if [ -e \"$d\" ] && [ ! -d \"$d\" ]; then rm \"$d\" || exit 1; fi;".into(),
                "if [ ! -d \"$d\" ]; then mkdir \"$d\" || exit 1; fi;".into(),
                "if [ -L \"$d\" ] || [ ! -d \"$d\" ]; then echo \"private directory was replaced\" >&2; exit 1; fi;".into(),
                "hit=$(find -P \"$d\" -maxdepth 0 -type d -exec chmod 700 {} + -print);".into(),
                "[ -n \"$hit\" ] || { echo \"private directory was replaced\" >&2; exit 1; };".into(),
                "if [ -L \"$d\" ] || [ ! -d \"$d\" ]; then echo \"private directory was replaced\" >&2; exit 1; fi;".into(),
                own.clone(),
            ]
            .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `runRemote(client, script, { timeoutMs = 60_000, code })`: non-zero exit is an error with stderr.
pub async fn run_remote(
    s: &dyn SshSession,
    script: &str,
    timeout: Option<Duration>,
    code: Option<&str>,
) -> ClusterResult<String> {
    let r = exec_collect(
        s,
        &format!("sh -c {}", shell_quote(script)),
        timeout.unwrap_or(Duration::from_millis(60_000)),
        1 << 20,
    )
    .await?;
    if r.code != Some(0) {
        let detail = if !r.stderr.is_empty() {
            r.stderr.clone()
        } else if !r.stdout.is_empty() {
            r.stdout.clone()
        } else {
            exit_text(r.code)
        };
        return Err(ClusterError::new(
            502,
            code.unwrap_or("remote_exec_failed"),
            js_slice_tail(js_trim(&detail), 500),
        ));
    }
    Ok(r.stdout)
}
