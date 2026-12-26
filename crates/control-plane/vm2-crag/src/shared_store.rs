//! SSOT read-only shared store synchronization for Custom Debian 13 OS (`crag-debian13`)
//! Docker and KVM slots (`legacy/node/src/lib/vm/wrap-cli-runtime.mjs` `syncSharedStoreCrag`,
//! `vm-runtime.mjs` `syncSharedStoreGuestBins`, `claude-auth-login.mjs` `verifySharedStoreAuthClaude`).
//!
//! Layout under `<storeHost>` (default `<projectRoot>/store`, mounted read-only at
//! `/opt/kin/store` inside custom-OS Docker containers and KVM guests):
//! - `claude/versions/<claudeVersion>/claude` (immutable, mode `0555`)
//! - `claude/current` -> `versions/<claudeVersion>/claude` (atomic relative symlink)
//! - `claude/previous` -> `versions/<prevVersion>/claude`
//! - `crag/versions/<cragVersion>/...` (immutable, mode `0555`/`0444`)
//! - `crag/current` -> `versions/<cragVersion>` (atomic relative symlink)
//! - `crag/previous` -> `versions/<prevVersion>`
//! - `bin/kin-oauth-auth` (optional read-only `0555` guest helper; an older control plane also put
//!   `kin-worker` here, which is left in place)

use crate::fsx::{open_read_nofollow, resolve};
use crate::package::{DigestCache, VerifiedTree, VerifyOpts, verify_crag_v2_tree};
use crate::store_updater::is_claude_semver;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_STORE_CRAG_RETAIN: usize = 3;
const CRAG_V2_ENTRY: &str = "crag-v2";

/// Options for [`sync_shared_store_crag`].
#[derive(Clone, Debug)]
pub struct StoreSyncOptions {
    /// Create `<storeHost>` (mode `0755`) if missing, ONLY after `src_dir` passes verification.
    pub create_if_missing: bool,
    /// Allow `previous` Claude symlink during source verification.
    pub allow_previous_claude: bool,
    /// Number of version directories to keep when pruning (clamped to `>= 2`).
    pub retain_count: usize,
}

impl Default for StoreSyncOptions {
    fn default() -> Self {
        Self {
            create_if_missing: false,
            allow_previous_claude: false,
            retain_count: DEFAULT_STORE_CRAG_RETAIN,
        }
    }
}

/// Result of [`sync_shared_store_crag`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreSyncOutcome {
    pub changed: bool,
    pub crag_changed: bool,
    pub claude_changed: bool,
    pub claude_version: Option<String>,
    pub skipped: bool,
}

impl StoreSyncOutcome {
    pub fn skipped() -> Self {
        Self {
            changed: false,
            crag_changed: false,
            claude_changed: false,
            claude_version: None,
            skipped: true,
        }
    }
}

/// Structured error from shared-store sync or verification (Node `{ code, error }` shape).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreSyncError {
    pub code: String,
    pub error: String,
}

impl StoreSyncError {
    pub fn new(code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            error: error.into(),
        }
    }
}

impl std::fmt::Display for StoreSyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.error)
    }
}

impl std::error::Error for StoreSyncError {}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_file_hex(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(hex::encode(Sha256::digest(&bytes)))
}

fn cached_sha256_hex(path: &Path, digests: &DigestCache) -> Option<String> {
    digests.get(path).ok().map(|d| d.digest)
}

/// True when `path` (following a symlink only for the store root itself) is a directory
/// traversable and readable by non-root container slot users (`0o555` bits set).
fn store_root_world_traversable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_dir() && (m.permissions().mode() & 0o555) == 0o555)
}

/// True when `path` is a real (non-symlink) directory traversable by non-root slot users (`0o555`).
fn real_dir_world_traversable(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        !m.file_type().is_symlink() && m.is_dir() && (m.permissions().mode() & 0o555) == 0o555
    })
}

/// True when `path` is a real (non-symlink) non-writable file readable by non-root
/// slot users (`(mode & 0o444) == 0o444` and `(mode & 0o222) == 0`).
fn file_world_read_ro(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        let mode = m.permissions().mode();
        !m.file_type().is_symlink() && m.is_file() && (mode & 0o444) == 0o444 && (mode & 0o222) == 0
    })
}

/// True when `path` is a real (non-symlink) non-writable file readable & executable by non-root
/// slot users (`(mode & 0o555) == 0o555` and `(mode & 0o222) == 0`).
fn file_world_read_exec_ro(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| {
        let mode = m.permissions().mode();
        !m.file_type().is_symlink() && m.is_file() && (mode & 0o555) == 0o555 && (mode & 0o222) == 0
    })
}

fn listed_crag_tree_files(verified: &VerifiedTree) -> Vec<(&str, bool)> {
    let mut files = vec![("manifest.json", false)];
    if let Some(sha_map) = verified.manifest.get("sha256").and_then(Value::as_object) {
        for rel in sha_map.keys() {
            if rel == "manifest.json" {
                continue;
            }
            let is_exec =
                rel == CRAG_V2_ENTRY || (verified.bundled_claude && rel == &verified.claude_path);
            files.push((rel.as_str(), is_exec));
        }
    }
    files
}

fn listed_parent_dirs_top_down(crag_version_dir: &Path, files: &[(&str, bool)]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for &(rel, _) in files {
        let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
        if parts.len() <= 1 {
            continue;
        }
        let mut cur = crag_version_dir.to_path_buf();
        for seg in &parts[..parts.len() - 1] {
            if *seg == "." || *seg == ".." {
                break;
            }
            cur.push(seg);
            if seen.insert(cur.clone()) {
                dirs.push(cur.clone());
            }
        }
    }
    dirs
}

fn crag_tree_world_accessible(
    store_root: &Path,
    crag_version_dir: &Path,
    verified: &VerifiedTree,
) -> bool {
    let crag_dir = store_root.join("crag");
    let versions_dir = crag_dir.join("versions");
    if !store_root_world_traversable(store_root)
        || !real_dir_world_traversable(&crag_dir)
        || !real_dir_world_traversable(&versions_dir)
        || !real_dir_world_traversable(crag_version_dir)
    {
        return false;
    }
    let files = listed_crag_tree_files(verified);
    for dir in listed_parent_dirs_top_down(crag_version_dir, &files) {
        if !real_dir_world_traversable(&dir) {
            return false;
        }
    }
    for (rel, is_exec) in files {
        let path = crag_version_dir.join(rel);
        let ok = if is_exec {
            file_world_read_exec_ro(&path)
        } else {
            file_world_read_ro(&path)
        };
        if !ok {
            return false;
        }
    }
    true
}

// Inspect the entire existing prefix before mkdir, chmod or publication. Only
// current/previous are links, and those are replaced by rename, never followed.
pub(crate) fn check_store_path(root: &Path, relative: &Path, file: bool) -> std::io::Result<()> {
    let mut path = root.to_path_buf();
    let mut parts = relative.components().peekable();
    loop {
        let expect_file = file && parts.peek().is_none();
        match fs::symlink_metadata(&path) {
            Ok(st) if expect_file && st.is_file() => {}
            Ok(st) if !expect_file && st.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::other(
                    "invalid shared store path or symlink",
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
        }
        match parts.next() {
            Some(std::path::Component::Normal(name)) => path.push(name),
            None => return Ok(()),
            _ => return Err(std::io::Error::other("invalid shared store component")),
        }
    }
}

fn ensure_real_dir_0755(dir: &Path, err_code: &str) -> Result<(), StoreSyncError> {
    let check_existing = |st: fs::Metadata| -> Result<(), StoreSyncError> {
        if st.file_type().is_symlink() {
            return Err(StoreSyncError::new(
                err_code,
                format!(
                    "symlink rejected at shared store directory: {}",
                    dir.display()
                ),
            ));
        }
        if !st.is_dir() {
            return Err(StoreSyncError::new(
                err_code,
                format!("expected directory at shared store path: {}", dir.display()),
            ));
        }
        Ok(())
    };
    match fs::symlink_metadata(dir) {
        Ok(st) => check_existing(st)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::create_dir(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let st = fs::symlink_metadata(dir)
                    .map_err(|e| StoreSyncError::new(err_code, e.to_string()))?;
                check_existing(st)?;
            }
            Err(e) => return Err(StoreSyncError::new(err_code, e.to_string())),
        },
        Err(e) => return Err(StoreSyncError::new(err_code, e.to_string())),
    }
    fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
        .map_err(|e| StoreSyncError::new(err_code, e.to_string()))
}

fn heal_crag_tree_permissions(
    store_root: &Path,
    crag_version_dir: &Path,
    verified: &VerifiedTree,
) -> Result<(), StoreSyncError> {
    let err_code = "crag_v2_store_sync_failed";
    let fail = |e: std::io::Error| StoreSyncError::new(err_code, e.to_string());
    let crag_dir = store_root.join("crag");
    let versions_dir = crag_dir.join("versions");
    ensure_real_dir_0755(&crag_dir, err_code)?;
    ensure_real_dir_0755(&versions_dir, err_code)?;
    ensure_real_dir_0755(crag_version_dir, err_code)?;
    let files = listed_crag_tree_files(verified);
    for dir in listed_parent_dirs_top_down(crag_version_dir, &files) {
        if !real_dir_world_traversable(&dir) {
            ensure_real_dir_0755(&dir, err_code)?;
        }
    }
    for (rel, is_exec) in files {
        let path = crag_version_dir.join(rel);
        let st = fs::symlink_metadata(&path).map_err(fail)?;
        if st.file_type().is_symlink() || !st.is_file() {
            return Err(StoreSyncError::new(
                err_code,
                format!("invalid shared store file: {}", path.display()),
            ));
        }
        if is_exec {
            if !file_world_read_exec_ro(&path) {
                fs::set_permissions(&path, fs::Permissions::from_mode(0o555)).map_err(fail)?;
            }
        } else if !file_world_read_ro(&path) {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).map_err(fail)?;
        }
    }
    Ok(())
}

fn files_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ba), Ok(bb)) = (fs::read(a), fs::read(b)) else {
        return false;
    };
    ba == bb
}

fn rand_hex(len: usize) -> String {
    let byte_len = len.div_ceil(2);
    let mut buf = vec![0u8; byte_len];
    if getrandom::getrandom(&mut buf).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = u128::from(std::process::id());
        let seed = nanos ^ (pid << 64);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((seed >> ((i % 16) * 8)) & 0xff) as u8;
        }
    }
    let mut out = hex::encode(buf);
    out.truncate(len);
    out
}

fn is_safe_store_crag_version(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn mkdtemp(prefix: &Path) -> std::io::Result<PathBuf> {
    let template = format!("{}XXXXXX", prefix.to_string_lossy());
    let mut buf = std::ffi::CString::new(template)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?
        .into_bytes_with_nul();
    // SAFETY: `buf` is a writable NUL-terminated buffer ending in `XXXXXX`.
    let ptr = unsafe { libc::mkdtemp(buf.as_mut_ptr().cast()) };
    if ptr.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    buf.pop();
    Ok(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

fn remove_staged(dir: &Path) {
    if !dir.exists() && fs::symlink_metadata(dir).is_err() {
        return;
    }
    fn chmod_writable_dirs(path: &Path) {
        if let Ok(st) = fs::symlink_metadata(path) {
            if st.is_dir() {
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                if let Ok(entries) = fs::read_dir(path) {
                    for entry in entries.flatten() {
                        chmod_writable_dirs(&entry.path());
                    }
                }
            }
        }
    }
    chmod_writable_dirs(dir);
    let _ = fs::remove_dir_all(dir);
}

/// Read `<store>/crag/{current,previous}` relative symlink target (`versions/<ver>`).
pub fn read_shared_store_crag_symlink(link_path: &Path) -> Option<String> {
    let st = fs::symlink_metadata(link_path).ok()?;
    if !st.file_type().is_symlink() {
        return None;
    }
    let raw = fs::read_link(link_path)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let ver = raw.strip_prefix("versions/")?;
    if ver.contains('/') || !is_safe_store_crag_version(ver) {
        return None;
    }
    Some(format!("versions/{ver}"))
}

/// Read `<store>/claude/{current,previous}` relative symlink target (`versions/<semver>/claude`).
pub fn read_shared_store_claude_symlink(link_path: &Path) -> Option<String> {
    let st = fs::symlink_metadata(link_path).ok()?;
    if !st.file_type().is_symlink() {
        return None;
    }
    let raw = fs::read_link(link_path)
        .ok()?
        .to_string_lossy()
        .replace('\\', "/");
    let mid = raw.strip_prefix("versions/")?.strip_suffix("/claude")?;
    if !is_claude_semver(mid) {
        return None;
    }
    Some(format!("versions/{mid}/claude"))
}

/// Resolve `<storeRoot>/crag/current` to its real directory when valid.
pub fn resolve_shared_store_crag_current_dir(store_root: &Path) -> Option<PathBuf> {
    let crag_dir = store_root.join("crag");
    let current_path = crag_dir.join("current");
    let st = fs::symlink_metadata(&current_path).ok()?;
    if st.file_type().is_symlink() {
        let rel = read_shared_store_crag_symlink(&current_path)?;
        let versions_dir = crag_dir.join("versions");
        let vst = fs::symlink_metadata(&versions_dir).ok()?;
        if vst.file_type().is_symlink() || !vst.is_dir() {
            return None;
        }
        let target = versions_dir.join(rel.strip_prefix("versions/")?);
        let tst = fs::symlink_metadata(&target).ok()?;
        return (!tst.file_type().is_symlink() && tst.is_dir()).then_some(target);
    }
    st.is_dir().then_some(current_path)
}

/// Strictly validate that `target` lies inside `allowed_prefix` with zero symlink traversal
/// (`O_NOFOLLOW` on every component under `allowed_prefix`), is a regular file, and meets
/// executable / non-writable mode invariants.
pub fn validate_read_only_no_follow(
    target: &Path,
    allowed_prefix: &Path,
    require_executable: bool,
    require_not_writable: bool,
) -> Result<PathBuf, StoreSyncError> {
    let pst = fs::symlink_metadata(allowed_prefix).map_err(|_| {
        StoreSyncError::new(
            "shared_store_prefix_missing",
            "store prefix directory is missing",
        )
    })?;
    if pst.file_type().is_symlink() || !pst.is_dir() {
        return Err(StoreSyncError::new(
            "shared_store_prefix_invalid",
            "store prefix must be a real directory",
        ));
    }
    let real_prefix = fs::canonicalize(allowed_prefix).map_err(|_| {
        StoreSyncError::new(
            "shared_store_prefix_missing",
            "store prefix directory is missing",
        )
    })?;
    let resolved_target = resolve(target);
    let lexical_prefix = resolve(allowed_prefix);
    let rel = resolved_target
        .strip_prefix(&real_prefix)
        .or_else(|_| resolved_target.strip_prefix(&lexical_prefix))
        .map_err(|_| {
            StoreSyncError::new(
                "shared_store_path_escape",
                format!(
                    "target path escapes read-only store whitelist: {}",
                    target.display()
                ),
            )
        })?;
    let parts: Vec<_> = rel.components().collect();
    if parts.is_empty() || parts.iter().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(StoreSyncError::new(
            "shared_store_path_escape",
            format!(
                "target path escapes read-only store whitelist: {}",
                target.display()
            ),
        ));
    }
    let mut current = real_prefix;
    for (i, part) in parts.iter().enumerate() {
        current.push(part.as_os_str());
        let st = fs::symlink_metadata(&current).map_err(|_| {
            StoreSyncError::new(
                "shared_store_target_missing",
                format!("missing store path: {}", current.display()),
            )
        })?;
        if st.file_type().is_symlink() {
            return Err(StoreSyncError::new(
                "shared_store_symlink_rejected",
                format!(
                    "symlink rejected inside read-only store path: {}",
                    current.display()
                ),
            ));
        }
        let is_last = i + 1 == parts.len();
        if !is_last && !st.is_dir() {
            return Err(StoreSyncError::new(
                "shared_store_path_invalid",
                format!("expected directory component: {}", current.display()),
            ));
        }
        if is_last {
            if !st.is_file() {
                return Err(StoreSyncError::new(
                    "shared_store_path_invalid",
                    format!("target must be a regular file: {}", current.display()),
                ));
            }
            let mode = st.permissions().mode();
            if require_executable && (mode & 0o111 == 0) {
                return Err(StoreSyncError::new(
                    "shared_store_not_executable",
                    format!(
                        "shared store binary is missing executable permission: {}",
                        current.display()
                    ),
                ));
            }
            if require_not_writable && (mode & 0o222 != 0) {
                return Err(StoreSyncError::new(
                    "shared_store_writable_rejected",
                    format!(
                        "shared store binary must be read-only (non-writable): {}",
                        current.display()
                    ),
                ));
            }
        }
    }
    match open_read_nofollow(&current) {
        Ok(f) => match f.metadata() {
            Ok(m) if m.is_file() => Ok(current),
            _ => Err(StoreSyncError::new(
                "shared_store_path_invalid",
                "opened target is not a regular file",
            )),
        },
        Err(e) => Err(StoreSyncError::new(
            if e.raw_os_error() == Some(libc::ELOOP) {
                "shared_store_symlink_rejected"
            } else {
                "shared_store_open_failed"
            },
            format!("O_NOFOLLOW open failed: {e}"),
        )),
    }
}

/// Safely resolve `<storeRoot>/claude/current` to a verified read-only executable path.
pub fn resolve_shared_store_claude_current_bin(store_root: &Path) -> Option<PathBuf> {
    let claude_dir = store_root.join("claude");
    let versions_dir = claude_dir.join("versions");
    let current_link = claude_dir.join("current");
    let rel = read_shared_store_claude_symlink(&current_link)?;
    let ver = rel.strip_prefix("versions/")?.strip_suffix("/claude")?;
    let target = versions_dir.join(ver).join("claude");
    validate_read_only_no_follow(&target, &versions_dir, true, true).ok()
}

fn verify_elf64_arch_fast(file_path: &Path, expected_arch: &str) -> Result<(), StoreSyncError> {
    let mut f = open_read_nofollow(file_path).map_err(|e| {
        StoreSyncError::new(
            if e.raw_os_error() == Some(libc::ELOOP) {
                "shared_store_symlink_rejected"
            } else {
                "shared_store_open_failed"
            },
            format!("无法打开只读共享 store Claude: {e}"),
        )
    })?;
    let mut head = [0u8; 64];
    let mut read = 0usize;
    while read < 64 {
        match f.read(&mut head[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(e) => {
                return Err(StoreSyncError::new(
                    "shared_store_open_failed",
                    format!("无法打开只读共享 store Claude: {e}"),
                ));
            }
        }
    }
    let magic_ok = read >= 64
        && head[0..4] == [0x7f, b'E', b'L', b'F']
        && head[4] == 2
        && head[5] == 1
        && head[6] == 1
        && matches!(u16::from_le_bytes([head[16], head[17]]), 2 | 3);
    if !magic_ok {
        return Err(StoreSyncError::new(
            "shared_store_elf_invalid",
            format!(
                "只读共享 store Claude 不是有效的 Linux ELF64 可执行文件: {}",
                file_path.display()
            ),
        ));
    }
    if expected_arch == "amd64" || expected_arch == "arm64" {
        let expected_machine: u16 = if expected_arch == "arm64" { 183 } else { 62 };
        let machine = u16::from_le_bytes([head[18], head[19]]);
        if machine != expected_machine {
            return Err(StoreSyncError::new(
                "shared_store_arch_mismatch",
                format!(
                    "只读共享 store Claude 架构与槽位 {expected_arch} 不匹配: {}",
                    file_path.display()
                ),
            ));
        }
    }
    Ok(())
}

/// `verifySharedStoreAuthClaude(projectRoot, vm)` (`claude-auth-login.mjs:99`):
/// verifies `<storeRoot>/claude/current` symlink, read-only no-follow executable, ELF64 arch,
/// and optional CRAG tree integrity.
pub fn verify_shared_store_auth_claude(
    store_root: &Path,
    expected_arch: &str,
    crag_tree: Option<&Path>,
    digests: &DigestCache,
) -> Result<(String, PathBuf), StoreSyncError> {
    if store_root.as_os_str().is_empty() {
        return Err(StoreSyncError::new(
            "shared_store_missing",
            "custom-os 模式缺少只读共享 store 根目录配置",
        ));
    }
    let claude_dir = store_root.join("claude");
    let versions_dir = claude_dir.join("versions");
    let current_link = claude_dir.join("current");

    let link_stat = fs::symlink_metadata(&current_link).map_err(|_| {
        StoreSyncError::new(
            "shared_store_claude_missing",
            format!("只读共享 store 缺少 {}", current_link.display()),
        )
    })?;
    if !link_stat.file_type().is_symlink() {
        return Err(StoreSyncError::new(
            "shared_store_current_invalid",
            "只读共享 store claude/current 必须是相对符号链接",
        ));
    }
    let raw_target = fs::read_link(&current_link)
        .map_err(|_| {
            StoreSyncError::new(
                "shared_store_current_invalid",
                "只读共享 store claude/current 无法读取",
            )
        })?
        .to_string_lossy()
        .replace('\\', "/");
    let version = raw_target
        .strip_prefix("versions/")
        .and_then(|s| s.strip_suffix("/claude"))
        .filter(|v| is_claude_semver(v))
        .ok_or_else(|| {
            StoreSyncError::new(
                "shared_store_current_invalid",
                format!("只读共享 store claude/current 目标非法: {raw_target}"),
            )
        })?
        .to_string();

    let resolved_bin = versions_dir.join(&version).join("claude");
    let checked = validate_read_only_no_follow(&resolved_bin, &versions_dir, true, true)?;
    let version_dir = versions_dir.join(&version);
    if !store_root_world_traversable(store_root)
        || !real_dir_world_traversable(&claude_dir)
        || !real_dir_world_traversable(&versions_dir)
        || !real_dir_world_traversable(&version_dir)
        || !file_world_read_exec_ro(&checked)
    {
        return Err(StoreSyncError::new(
            "shared_store_not_executable",
            format!(
                "只读共享 store 权限不允许非 root 槽位执行 Claude: {}",
                checked.display()
            ),
        ));
    }
    verify_elf64_arch_fast(&checked, expected_arch)?;

    if let Some(tree) = crag_tree {
        if tree.join("manifest.json").is_file() {
            let mut opts = VerifyOpts::new(expected_arch);
            opts.allow_previous_claude = true;
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = store_root.to_string_lossy().into_owned();
            verify_crag_v2_tree(tree, &opts, digests)
                .map_err(|e| StoreSyncError::new(e.code, e.error))?;
        }
    }

    Ok((version, checked))
}

fn expected_official_claude_sha256(
    verified: &VerifiedTree,
    src_dir: &Path,
    digests: &DigestCache,
) -> Option<String> {
    if let Some(s) = verified
        .manifest
        .get("officialClaude")
        .and_then(|o| o.get("sha256"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_hex64(s))
    {
        return Some(s.to_string());
    }
    if let Some(s) = verified
        .manifest
        .get("sha256")
        .and_then(|m| m.get(&verified.claude_path))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_hex64(s))
    {
        return Some(s.to_string());
    }
    if verified.bundled_claude && !verified.claude_path.is_empty() {
        return cached_sha256_hex(&src_dir.join(&verified.claude_path), digests);
    }
    None
}

fn shared_store_claude_matches(
    store_root: &Path,
    verified: &VerifiedTree,
    src_dir: &Path,
    digests: &DigestCache,
) -> bool {
    let claude_version = verified.claude_version.trim();
    if !is_claude_semver(claude_version) {
        return false;
    }
    let claude_dir = store_root.join("claude");
    let versions_dir = claude_dir.join("versions");
    let version_dir = versions_dir.join(claude_version);
    let current_link = claude_dir.join("current");
    let target_rel = format!("versions/{claude_version}/claude");
    if read_shared_store_claude_symlink(&current_link).as_deref() != Some(target_rel.as_str()) {
        return false;
    }
    if !store_root_world_traversable(store_root)
        || !real_dir_world_traversable(&claude_dir)
        || !real_dir_world_traversable(&versions_dir)
        || !real_dir_world_traversable(&version_dir)
    {
        return false;
    }
    let target_bin = version_dir.join("claude");
    let Ok(checked) = validate_read_only_no_follow(&target_bin, &versions_dir, true, true) else {
        return false;
    };
    if !file_world_read_exec_ro(&checked) {
        return false;
    }
    if let Some(expected_sha) = expected_official_claude_sha256(verified, src_dir, digests) {
        return cached_sha256_hex(&checked, digests).as_deref() == Some(expected_sha.as_str());
    }
    if verified.bundled_claude && !verified.claude_path.is_empty() {
        return files_equal(&src_dir.join(&verified.claude_path), &checked);
    }
    true
}

fn atomic_replace_relative_symlink(link_path: &Path, relative_target: &str) -> std::io::Result<()> {
    let dir = link_path.parent().unwrap_or(Path::new("/"));
    let base = link_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "link".into());
    let tmp_link = dir.join(format!(".{base}.next.{}", rand_hex(12)));
    std::os::unix::fs::symlink(relative_target, &tmp_link)?;
    if let Err(err) = fs::rename(&tmp_link, link_path) {
        let _ = fs::remove_file(&tmp_link);
        return Err(err);
    }
    Ok(())
}

fn list_active_shared_store_claude_locks(locks_dir: &Path) -> HashSet<String> {
    let mut active = HashSet::new();
    let Ok(entries) = fs::read_dir(locks_dir) else {
        return active;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".lock") {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(pid) = parsed.get("pid").and_then(Value::as_i64).filter(|&p| p > 0) else {
            continue;
        };
        let Some(version) = parsed
            .get("version")
            .and_then(Value::as_str)
            .filter(|v| is_claude_semver(v))
        else {
            continue;
        };
        let Ok(pid_t) = libc::pid_t::try_from(pid) else {
            continue;
        };
        // SAFETY: `kill(pid, 0)` only probes process existence without sending a signal.
        let rc = unsafe { libc::kill(pid_t, 0) };
        if rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
            active.insert(version.to_string());
        }
    }
    active
}

fn mtime_ns(st: &fs::Metadata) -> i128 {
    st.mtime() as i128 * 1_000_000_000 + st.mtime_nsec() as i128
}

fn prune_shared_store_claude_versions(
    claude_dir: &Path,
    protected_versions: &HashSet<String>,
    retain_count: usize,
) {
    let versions_dir = claude_dir.join("versions");
    let keep_total = retain_count.max(2);
    let Ok(entries) = fs::read_dir(&versions_dir) else {
        return;
    };
    let locked = list_active_shared_store_claude_locks(&claude_dir.join("locks"));
    let mut rows: Vec<(String, PathBuf, i128)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_claude_semver(&name) {
            continue;
        }
        let full = entry.path();
        if let Ok(st) = fs::symlink_metadata(&full) {
            if !st.file_type().is_symlink() && st.is_dir() {
                rows.push((name, full, mtime_ns(&st)));
            }
        }
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    let is_protected = |name: &str| protected_versions.contains(name) || locked.contains(name);
    let kept = rows.iter().filter(|(n, _, _)| is_protected(n)).count();
    let extra_limit = keep_total.saturating_sub(kept);
    let mut extra_kept = 0usize;
    for (name, dir, _) in rows {
        if is_protected(&name) {
            continue;
        }
        if extra_kept < extra_limit {
            extra_kept += 1;
            continue;
        }
        let bin_path = dir.join("claude");
        if fs::symlink_metadata(&bin_path).is_ok_and(|st| st.is_file()) {
            let _ = fs::set_permissions(&bin_path, fs::Permissions::from_mode(0o600));
        }
        remove_staged(&dir);
    }
}

fn prune_shared_store_crag_versions(
    versions_dir: &Path,
    protected_names: &HashSet<String>,
    retain_count: usize,
) {
    let keep_total = retain_count.max(2);
    let Ok(entries) = fs::read_dir(versions_dir) else {
        return;
    };
    let mut rows: Vec<(String, PathBuf, i128)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_store_crag_version(&name) {
            continue;
        }
        let full = entry.path();
        if let Ok(st) = fs::symlink_metadata(&full) {
            if !st.file_type().is_symlink() && st.is_dir() {
                rows.push((name, full, mtime_ns(&st)));
            }
        }
    }
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    let kept = rows
        .iter()
        .filter(|(n, _, _)| protected_names.contains(n))
        .count();
    let extra_limit = keep_total.saturating_sub(kept);
    let mut extra_kept = 0usize;
    for (name, dir, _) in rows {
        if protected_names.contains(&name) {
            continue;
        }
        if extra_kept < extra_limit {
            extra_kept += 1;
            continue;
        }
        remove_staged(&dir);
    }
}

fn sync_shared_store_claude(
    store_host: &Path,
    src_dir: &Path,
    verified: &VerifiedTree,
    digests: &DigestCache,
    retain_count: usize,
) -> Result<(bool, String), StoreSyncError> {
    let fail = |msg: &str| StoreSyncError::new("crag_v2_store_claude_sync_failed", msg);
    let claude_version = verified.claude_version.trim().to_string();
    if !is_claude_semver(&claude_version) {
        return Err(fail("invalid official Claude semver"));
    }
    let claude_dir = store_host.join("claude");
    let versions_dir = claude_dir.join("versions");
    let current_link = claude_dir.join("current");
    let previous_link = claude_dir.join("previous");
    let target_rel = format!("versions/{claude_version}/claude");
    let target_dir = versions_dir.join(&claude_version);
    let target_bin = target_dir.join("claude");
    let expected_sha = expected_official_claude_sha256(verified, src_dir, digests);

    if shared_store_claude_matches(store_host, verified, src_dir, digests) {
        return Ok((false, claude_version));
    }

    let mut tmp_bin: Option<PathBuf> = None;
    let res = (|| -> Result<(), StoreSyncError> {
        ensure_real_dir_0755(&claude_dir, "crag_v2_store_claude_sync_failed")?;
        ensure_real_dir_0755(&versions_dir, "crag_v2_store_claude_sync_failed")?;

        let existing_checked = validate_read_only_no_follow(&target_bin, &versions_dir, true, true)
            .ok()
            .filter(|checked| {
                if let Some(ref sha) = expected_sha {
                    cached_sha256_hex(checked, digests).as_deref() == Some(sha.as_str())
                } else {
                    verified.bundled_claude
                        && files_equal(&src_dir.join(&verified.claude_path), checked)
                }
            });

        if let Some(checked) = existing_checked {
            ensure_real_dir_0755(&target_dir, "crag_v2_store_claude_sync_failed")?;
            if !file_world_read_exec_ro(&checked) {
                fs::set_permissions(&checked, fs::Permissions::from_mode(0o555))
                    .map_err(|e| fail(&e.to_string()))?;
            }
        } else {
            if !verified.bundled_claude {
                return Err(fail(
                    "unbundled CRAG requires pre-seeded shared store Claude binary",
                ));
            }
            let src_claude = src_dir.join(&verified.claude_path);
            ensure_real_dir_0755(&target_dir, "crag_v2_store_claude_sync_failed")?;
            let tmp = target_dir.join(format!(".claude.tmp-{}", rand_hex(12)));
            tmp_bin = Some(tmp.clone());
            fs::copy(&src_claude, &tmp).map_err(|e| fail(&e.to_string()))?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o555))
                .map_err(|e| fail(&e.to_string()))?;
            fs::rename(&tmp, &target_bin).map_err(|e| fail(&e.to_string()))?;
            tmp_bin = None;
            fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o555))
                .map_err(|e| fail(&e.to_string()))?;

            let post_checked = validate_read_only_no_follow(&target_bin, &versions_dir, true, true)
                .map_err(|e| fail(&e.error))?;
            if let Some(ref sha) = expected_sha {
                if cached_sha256_hex(&post_checked, digests).as_deref() != Some(sha.as_str()) {
                    return Err(fail("shared store Claude sha256 mismatch after sync"));
                }
            }
        }

        let prev_rel = read_shared_store_claude_symlink(&current_link);
        if let Ok(st) = fs::symlink_metadata(&current_link) {
            if !st.file_type().is_symlink() {
                if st.is_dir() {
                    let legacy = versions_dir.join(format!("legacy-{}", rand_hex(8)));
                    fs::rename(&current_link, &legacy).map_err(|e| fail(&e.to_string()))?;
                } else {
                    let _ = fs::remove_file(&current_link);
                }
            }
        }
        if let Some(prev) = prev_rel.as_deref().filter(|p| *p != target_rel) {
            atomic_replace_relative_symlink(&previous_link, prev)
                .map_err(|e| fail(&e.to_string()))?;
        }
        atomic_replace_relative_symlink(&current_link, &target_rel)
            .map_err(|e| fail(&e.to_string()))?;
        Ok(())
    })();

    if let Err(err) = res {
        if let Some(tmp) = tmp_bin {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_file(&tmp);
        }
        return Err(err);
    }

    let mut protected = HashSet::new();
    protected.insert(claude_version.clone());
    if let Some(prev) = read_shared_store_claude_symlink(&previous_link) {
        if let Some(v) = prev
            .strip_prefix("versions/")
            .and_then(|s| s.strip_suffix("/claude"))
        {
            protected.insert(v.to_string());
        }
    }
    prune_shared_store_claude_versions(&claude_dir, &protected, retain_count);
    Ok((true, claude_version))
}

/// Whether `<storeRoot>` (`crag/current` or `claude/current`) differs from `src`.
pub fn shared_store_crag_would_change(
    src: &Path,
    store_root: &Path,
    verify_opts: &VerifyOpts,
    digests: &DigestCache,
) -> bool {
    let current_link = store_root.join("crag/current");
    if read_shared_store_crag_symlink(&current_link).is_none() {
        return true;
    }
    let Some(current_dir) = resolve_shared_store_crag_current_dir(store_root) else {
        return true;
    };
    if !files_equal(
        &src.join("manifest.json"),
        &current_dir.join("manifest.json"),
    ) {
        return true;
    }
    let mut check_opts = verify_opts.clone();
    check_opts.allow_previous_claude = true;
    let Ok(verified) = verify_crag_v2_tree(&current_dir, &check_opts, digests) else {
        return true;
    };
    if !crag_tree_world_accessible(store_root, &current_dir, &verified) {
        return true;
    }
    !shared_store_claude_matches(store_root, &verified, src, digests)
}

/// Atomically sync a verified CRAG v2 package into `<storeHost>/crag/versions/<ver>`
/// and its paired official Claude Code binary into `<storeHost>/claude/versions/<claudeVer>/claude`,
/// updating relative symlinks `current` / `previous`.
pub fn sync_shared_store_crag(
    store_host: &Path,
    arch: &str,
    src_dir: &Path,
    digests: &DigestCache,
    opts: &StoreSyncOptions,
) -> Result<StoreSyncOutcome, StoreSyncError> {
    if store_host.as_os_str().is_empty() {
        return Ok(StoreSyncOutcome::skipped());
    }
    // Never follow an ARM store alias into the legacy amd64 tree.
    if arch == "arm64"
        && (store_host.file_name().is_none_or(|name| name != "arm64") || store_host.is_symlink())
    {
        return Err(StoreSyncError::new(
            "shared_store_arch_mismatch",
            "invalid ARM64 store root",
        ));
    }
    let store_exists = fs::symlink_metadata(store_host).is_ok();
    if !store_exists && !opts.create_if_missing {
        return Ok(StoreSyncOutcome::skipped());
    }

    let mut verify_opts = VerifyOpts::new(arch);
    verify_opts.allow_unbundled_store = true;
    verify_opts.shared_claude_store_root = store_host.to_string_lossy().into_owned();

    let mut src_verify_opts = verify_opts.clone();
    src_verify_opts.allow_previous_claude = opts.allow_previous_claude;
    let verified = verify_crag_v2_tree(src_dir, &src_verify_opts, digests)
        .map_err(|e| StoreSyncError::new(e.code, e.error))?;

    let fail_crag = |msg: &str| StoreSyncError::new("crag_v2_store_sync_failed", msg);
    let src_manifest = src_dir.join("manifest.json");
    let manifest_sha = cached_sha256_hex(&src_manifest, digests)
        .ok_or_else(|| fail_crag("manifest.json unreadable"))?;
    let base_version = verified
        .manifest
        .get("software_version")
        .or_else(|| verified.manifest.get("version"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| is_safe_store_crag_version(v))
        .unwrap_or("v2");
    let sha8 = &manifest_sha[..8];
    let candidates = [base_version.to_string(), format!("{base_version}-{sha8}")];
    if arch == "arm64"
        && let Some(base) = store_host.parent()
    {
        check_store_path(base, Path::new("arm64"), false).map_err(|e| fail_crag(&e.to_string()))?;
    }
    let claude = Path::new("claude/versions")
        .join(&verified.claude_version)
        .join("claude");
    check_store_path(store_host, &claude, true)
        .map_err(|e| StoreSyncError::new("crag_v2_store_claude_sync_failed", e.to_string()))?;
    for candidate in &candidates {
        check_store_path(
            store_host,
            &Path::new("crag/versions").join(candidate),
            false,
        )
        .map_err(|e| fail_crag(&e.to_string()))?;
    }
    let mut store_root_healed = false;
    if !store_exists && opts.create_if_missing {
        fs::create_dir_all(store_host)
            .map_err(|e| StoreSyncError::new("crag_v2_store_sync_failed", e.to_string()))?;
        fs::set_permissions(store_host, fs::Permissions::from_mode(0o755))
            .map_err(|e| StoreSyncError::new("crag_v2_store_sync_failed", e.to_string()))?;
        store_root_healed = true;
    } else if fs::metadata(store_host)
        .is_ok_and(|m| m.is_dir() && (m.permissions().mode() & 0o555) != 0o555)
    {
        fs::set_permissions(store_host, fs::Permissions::from_mode(0o755))
            .map_err(|e| StoreSyncError::new("crag_v2_store_sync_failed", e.to_string()))?;
        store_root_healed = true;
    }

    let (claude_changed, claude_version) =
        sync_shared_store_claude(store_host, src_dir, &verified, digests, opts.retain_count)?;

    let crag_dir = store_host.join("crag");
    let versions_dir = crag_dir.join("versions");
    let current_link = crag_dir.join("current");
    let previous_link = crag_dir.join("previous");

    let prev_rel = read_shared_store_crag_symlink(&current_link);
    let cur_dir = resolve_shared_store_crag_current_dir(store_host);
    if prev_rel.is_some()
        && cur_dir.as_ref().is_some_and(|d| {
            let mut check = verify_opts.clone();
            check.allow_previous_claude = true;
            crag_tree_world_accessible(store_host, d, &verified)
                && files_equal(&src_manifest, &d.join("manifest.json"))
                && verify_crag_v2_tree(d, &check, digests).is_ok()
        })
    {
        let changed = store_root_healed || claude_changed;
        return Ok(StoreSyncOutcome {
            changed,
            crag_changed: false,
            claude_changed,
            claude_version: Some(claude_version),
            skipped: false,
        });
    }

    ensure_real_dir_0755(&crag_dir, "crag_v2_store_sync_failed")?;
    ensure_real_dir_0755(&versions_dir, "crag_v2_store_sync_failed")?;

    let matches_verified_dir = |dir: &Path| -> bool {
        let Ok(st) = fs::symlink_metadata(dir) else {
            return false;
        };
        if st.file_type().is_symlink() || !st.is_dir() {
            return false;
        }
        files_equal(&src_manifest, &dir.join("manifest.json"))
            && verify_crag_v2_tree(dir, &verify_opts, digests).is_ok()
    };

    let mut target_name = String::new();
    let mut reuse_existing = false;
    for candidate in &candidates {
        if matches_verified_dir(&versions_dir.join(candidate)) {
            target_name = candidate.clone();
            reuse_existing = true;
            break;
        }
    }
    if target_name.is_empty() {
        for candidate in &candidates {
            if fs::symlink_metadata(versions_dir.join(candidate)).is_err() {
                target_name = candidate.clone();
                break;
            }
        }
    }
    if target_name.is_empty() {
        target_name = format!("{base_version}-{sha8}-{}", rand_hex(6));
    }

    let target_dir = versions_dir.join(&target_name);
    if reuse_existing {
        heal_crag_tree_permissions(store_host, &target_dir, &verified)?;
    } else {
        let listed = listed_crag_tree_files(&verified);

        let staging = mkdtemp(&versions_dir.join(format!(".{target_name}.tmp-")))
            .map_err(|e| fail_crag(&e.to_string()))?;
        let stage_res = (|| -> Result<(), StoreSyncError> {
            fs::set_permissions(&staging, fs::Permissions::from_mode(0o755))
                .map_err(|e| fail_crag(&e.to_string()))?;
            let mut created_dirs = HashSet::new();
            created_dirs.insert(staging.clone());
            for &(rel, is_exec) in &listed {
                let src_file = src_dir.join(rel);
                let dst_file = staging.join(rel);
                if let Some(parent) = dst_file.parent() {
                    if !created_dirs.contains(parent) {
                        fs::create_dir_all(parent).map_err(|e| fail_crag(&e.to_string()))?;
                        let mut cur = parent.to_path_buf();
                        while cur.starts_with(&staging) && !created_dirs.contains(&cur) {
                            fs::set_permissions(&cur, fs::Permissions::from_mode(0o755))
                                .map_err(|e| fail_crag(&e.to_string()))?;
                            created_dirs.insert(cur.clone());
                            let Some(p) = cur.parent() else { break };
                            cur = p.to_path_buf();
                        }
                    }
                }
                fs::copy(&src_file, &dst_file).map_err(|e| fail_crag(&e.to_string()))?;
                let mode = if is_exec { 0o555 } else { 0o444 };
                fs::set_permissions(&dst_file, fs::Permissions::from_mode(mode))
                    .map_err(|e| fail_crag(&e.to_string()))?;
            }
            verify_crag_v2_tree(&staging, &verify_opts, digests)
                .map_err(|e| StoreSyncError::new(e.code, e.error))?;
            match fs::rename(&staging, &target_dir) {
                Ok(()) => Ok(()),
                Err(e)
                    if matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY))
                        && matches_verified_dir(&target_dir) =>
                {
                    remove_staged(&staging);
                    if !crag_tree_world_accessible(store_host, &target_dir, &verified) {
                        heal_crag_tree_permissions(store_host, &target_dir, &verified)?;
                    }
                    Ok(())
                }
                Err(e) => Err(fail_crag(&e.to_string())),
            }
        })();
        if let Err(err) = stage_res {
            remove_staged(&staging);
            return Err(err);
        }
    }

    let target_rel = format!("versions/{target_name}");
    if let Ok(st) = fs::symlink_metadata(&current_link) {
        if !st.file_type().is_symlink() && st.is_dir() {
            let legacy_dest = versions_dir.join(format!("legacy-{}", rand_hex(8)));
            fs::rename(&current_link, &legacy_dest).map_err(|e| fail_crag(&e.to_string()))?;
        }
    }
    if let Some(prev) = prev_rel.as_deref().filter(|p| *p != target_rel) {
        atomic_replace_relative_symlink(&previous_link, prev)
            .map_err(|e| fail_crag(&e.to_string()))?;
    }
    atomic_replace_relative_symlink(&current_link, &target_rel)
        .map_err(|e| fail_crag(&e.to_string()))?;

    let mut protected = HashSet::new();
    protected.insert(target_name);
    if let Some(prev) = read_shared_store_crag_symlink(&previous_link) {
        if let Some(name) = prev.strip_prefix("versions/") {
            protected.insert(name.to_string());
        }
    }
    prune_shared_store_crag_versions(&versions_dir, &protected, opts.retain_count);

    Ok(StoreSyncOutcome {
        changed: true,
        crag_changed: true,
        claude_changed,
        claude_version: Some(claude_version),
        skipped: false,
    })
}

/// `syncSharedStoreGuestBins(projectRoot, { sharedStoreHostDir })` (`vm-runtime.mjs:1355`):
/// copy present host helper binaries (the gateway passes `kin-oauth-auth`) into `<storeHost>/bin/`
/// with mode `0555` so read-only `/opt/kin/store:ro` mounts expose them cleanly.
pub fn sync_shared_store_guest_bins(
    store_host: &Path,
    candidates: &[(&str, &Path)],
) -> std::io::Result<Vec<String>> {
    if !store_host.is_dir() {
        return Ok(Vec::new());
    }
    let bin_dir = store_host.join("bin");
    for &(name, _) in candidates {
        if !name.is_empty() {
            check_store_path(store_host, &Path::new("bin").join(name), true)?;
        }
    }
    let mut synced = Vec::new();
    for &(name, src_path) in candidates {
        if name.is_empty() || src_path.as_os_str().is_empty() {
            continue;
        }
        let Ok(src_stat) = fs::metadata(src_path) else {
            continue;
        };
        if !src_stat.is_file() {
            continue;
        }
        let target = fs::canonicalize(src_path).unwrap_or_else(|_| src_path.to_path_buf());
        fs::create_dir_all(&bin_dir)?;
        let _ = fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o755));
        let dest = bin_dir.join(name);
        let up_to_date = fs::symlink_metadata(&dest).ok().is_some_and(|cur| {
            cur.is_file()
                && cur.len() == src_stat.len()
                && (cur.permissions().mode() & 0o777) == 0o555
                && sha256_file_hex(&dest) == sha256_file_hex(&target)
        });
        if up_to_date {
            continue;
        }
        let tmp = bin_dir.join(format!(".{name}.tmp.{}", rand_hex(8)));
        let res = (|| -> std::io::Result<()> {
            fs::copy(&target, &tmp)?;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o555))?;
            fs::rename(&tmp, &dest)?;
            fs::set_permissions(&dest, fs::Permissions::from_mode(0o555))?;
            Ok(())
        })();
        if let Err(err) = res {
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
        synced.push(name.to_string());
    }
    Ok(synced)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use ed25519_dalek::{Signer, SigningKey};
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vm2-crag-shared-store-{tag}-{}-{}",
            std::process::id(),
            rand_hex(8)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_elf64(machine: u16, tag: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 128];
        buf[0..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        buf[4] = 2; // ELF64
        buf[5] = 1; // little-endian
        buf[6] = 1; // version
        buf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[64..64 + tag.len().min(64)].copy_from_slice(&tag[..tag.len().min(64)]);
        buf
    }

    fn spki_pem(vk_bytes: &[u8; 32]) -> String {
        let mut der = vec![
            0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
        ];
        der.extend_from_slice(vk_bytes);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&der);
        format!("-----BEGIN PUBLIC KEY-----\n{b64}\n-----END PUBLIC KEY-----\n")
    }

    fn sign_domain(sk: &SigningKey, domain: &[u8], msg: &str) -> String {
        let mut m = domain.to_vec();
        m.extend_from_slice(msg.as_bytes());
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sk.sign(&m).to_bytes())
    }

    fn seed_crag_package(dir: &Path, sw_version: &str, claude_version: &str) {
        seed_crag_package_with_extras(dir, sw_version, claude_version, &[]);
    }

    fn seed_crag_package_with_extras(
        dir: &Path,
        sw_version: &str,
        claude_version: &str,
        extras: &[(&str, &[u8])],
    ) {
        if dir.exists() {
            remove_staged(dir);
        }
        fs::create_dir_all(dir).unwrap();
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        let pub_b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(vk.as_bytes());
        let pub_key_id = hex::encode(Sha256::digest(vk.as_bytes()));
        let pem = spki_pem(vk.as_bytes());
        let crag_bin = fake_elf64(62, format!("crag-{sw_version}").as_bytes());
        let claude_bin = fake_elf64(62, format!("claude-{claude_version}").as_bytes());
        let mut payload_enc = b"CRAGV2E1".to_vec();
        payload_enc.extend_from_slice(&[0x42u8; 64]);
        let claude_rel = format!("claude-code-{claude_version}/claude");
        let claude_sha = hex::encode(Sha256::digest(&claude_bin));
        let crag_sha = hex::encode(Sha256::digest(&crag_bin));
        let pem_sha = hex::encode(Sha256::digest(pem.as_bytes()));
        let payload_sha = hex::encode(Sha256::digest(&payload_enc));
        let key_id = hex::encode(Sha256::digest(b"test-payload-key"));
        let plaintext_sha = hex::encode(Sha256::digest(format!("plain-{sw_version}").as_bytes()));

        let payload_signed = format!(
            "{{\"product\":\"crag-v2\",\"format\":\"CRAGV2E1\",\"algorithm\":\"aes-256-gcm\",\"key_id\":\"{key_id}\",\"plaintext_sha256\":\"{plaintext_sha}\",\"ciphertext_sha256\":\"{payload_sha}\"}}"
        );
        let payload_sig = sign_domain(&sk, b"CRAG-PAYLOAD-V1\0", &payload_signed);

        let claude_signed = format!(
            "{{\"product\":\"crag-v2\",\"arch\":\"amd64\",\"version\":\"{claude_version}\",\"path\":\"{claude_rel}\",\"sha256\":\"{claude_sha}\"}}"
        );
        let claude_sig = sign_domain(&sk, b"CRAG-OFFICIAL-CLAUDE-V1\0", &claude_signed);

        fs::write(dir.join("crag-v2"), &crag_bin).unwrap();
        fs::set_permissions(dir.join("crag-v2"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join("crag-v2.payload.enc"), &payload_enc).unwrap();
        fs::write(dir.join("crag-license-public.pem"), &pem).unwrap();
        let claude_path = dir.join(&claude_rel);
        fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
        fs::write(&claude_path, &claude_bin).unwrap();
        fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o755)).unwrap();

        let mut sha_map = serde_json::Map::new();
        sha_map.insert("crag-v2".into(), json!(crag_sha));
        sha_map.insert("crag-v2.payload.enc".into(), json!(payload_sha));
        sha_map.insert("crag-license-public.pem".into(), json!(pem_sha));
        sha_map.insert(claude_rel.clone(), json!(claude_sha));
        for &(rel, bytes) in extras {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, bytes).unwrap();
            sha_map.insert(rel.into(), json!(hex::encode(Sha256::digest(bytes))));
        }

        let manifest = json!({
            "family": "crag",
            "version": "v2",
            "software_version": sw_version,
            "arch": "amd64",
            "runtime": "native",
            "entrypoint": "crag-v2",
            "encrypted": true,
            "authorization": {
                "scheme": "ed25519-x25519-v1",
                "product": "crag-v2",
                "public_key": pub_b64url,
                "public_key_id": pub_key_id,
            },
            "payload": {
                "path": "crag-v2.payload.enc",
                "format": "CRAGV2E1",
                "algorithm": "aes-256-gcm",
                "key_id": key_id,
                "plaintext_sha256": plaintext_sha,
                "ciphertext_sha256": payload_sha,
                "signature": payload_sig,
            },
            "officialClaude": {
                "version": claude_version,
                "bundled": true,
                "path": claude_rel,
                "sha256": claude_sha,
                "signature": claude_sig,
                "elf": { "format": "ELF64", "endian": "little", "machine": 62 },
            },
            "capabilities": [
                "official_full",
                "zero",
                "cancel",
                "telemetry",
                "unix_socket_envelope",
                "headless_claude_bridge_v1",
            ],
            "sha256": Value::Object(sha_map)
        });
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn create_if_missing_does_not_create_empty_store_when_src_missing() {
        let root = temp_dir("missing-src");
        let store = root.join("store");
        let missing_src = root.join("nope");
        let digests = DigestCache::default();
        let err = sync_shared_store_crag(
            &store,
            "amd64",
            &missing_src,
            &digests,
            &StoreSyncOptions {
                create_if_missing: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(!err.code.is_empty());
        assert!(!store.exists(), "must not leave empty store dir behind");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_upgrade_drift_heal_and_verify_auth_claude() {
        let root = temp_dir("lifecycle");
        let store = root.join("store");
        let pkg = root.join("pkg");
        let digests = DigestCache::default();

        // 1. Fresh auto-create sync 5.0.3 + 2.1.321
        seed_crag_package(&pkg, "5.0.3", "2.1.321");
        let out1 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions {
                create_if_missing: true,
                ..Default::default()
            },
        )
        .expect("fresh sync must succeed");
        assert!(out1.changed);
        assert!(out1.crag_changed);
        assert!(out1.claude_changed);
        assert_eq!(out1.claude_version.as_deref(), Some("2.1.321"));
        assert_eq!(
            read_shared_store_crag_symlink(&store.join("crag/current")).as_deref(),
            Some("versions/5.0.3")
        );
        assert_eq!(
            read_shared_store_claude_symlink(&store.join("claude/current")).as_deref(),
            Some("versions/2.1.321/claude")
        );
        let bin321 = resolve_shared_store_claude_current_bin(&store).expect("current bin resolves");
        assert_eq!(
            fs::metadata(&bin321).unwrap().permissions().mode() & 0o777,
            0o555
        );
        let ino321 = fs::metadata(&bin321).unwrap().ino();

        // Auth verification passes cleanly
        let (ver, _) =
            verify_shared_store_auth_claude(&store, "amd64", Some(&pkg), &digests).unwrap();
        assert_eq!(ver, "2.1.321");

        // Idempotent second sync reports no change
        let mut vopts = VerifyOpts::new("amd64");
        vopts.allow_unbundled_store = true;
        vopts.shared_claude_store_root = store.to_string_lossy().into_owned();
        assert!(!shared_store_crag_would_change(
            &pkg, &store, &vopts, &digests
        ));

        // 2. Upgrade to 5.0.4 + 2.1.322 keeps 2.1.321 inode intact
        seed_crag_package(&pkg, "5.0.4", "2.1.322");
        assert!(shared_store_crag_would_change(
            &pkg, &store, &vopts, &digests
        ));
        let out2 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .expect("upgrade sync must succeed");
        assert!(out2.changed);
        assert!(out2.crag_changed);
        assert!(out2.claude_changed);
        assert_eq!(out2.claude_version.as_deref(), Some("2.1.322"));
        assert_eq!(
            read_shared_store_claude_symlink(&store.join("claude/current")).as_deref(),
            Some("versions/2.1.322/claude")
        );
        assert_eq!(
            read_shared_store_claude_symlink(&store.join("claude/previous")).as_deref(),
            Some("versions/2.1.321/claude")
        );
        assert_eq!(fs::metadata(&bin321).unwrap().ino(), ino321);

        // 3. Drift in claude/current is detected and healed without rewriting crag/current
        fs::remove_file(store.join("claude/current")).unwrap();
        std::os::unix::fs::symlink("versions/2.1.321/claude", store.join("claude/current"))
            .unwrap();
        assert!(shared_store_crag_would_change(
            &pkg, &store, &vopts, &digests
        ));
        let out3 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .expect("drift heal must succeed");
        assert!(out3.changed);
        assert!(!out3.crag_changed);
        assert!(out3.claude_changed);
        assert_eq!(
            read_shared_store_claude_symlink(&store.join("claude/current")).as_deref(),
            Some("versions/2.1.322/claude")
        );

        // 4. verify_shared_store_auth_claude rejects wrong arch and writable binary
        let wrong_arch =
            verify_shared_store_auth_claude(&store, "arm64", None, &digests).unwrap_err();
        assert_eq!(wrong_arch.code, "shared_store_arch_mismatch");

        let bin322 = store.join("claude/versions/2.1.322/claude");
        fs::set_permissions(&bin322, fs::Permissions::from_mode(0o755)).unwrap();
        let writable =
            verify_shared_store_auth_claude(&store, "amd64", None, &digests).unwrap_err();
        assert_eq!(writable.code, "shared_store_writable_rejected");
        fs::set_permissions(&bin322, fs::Permissions::from_mode(0o555)).unwrap();

        // 5. Guest bins sync atomically with mode 0555 and are idempotent
        let helper = root.join("kin-oauth-auth");
        fs::write(&helper, b"helper-bytes").unwrap();
        let synced1 = sync_shared_store_guest_bins(&store, &[("kin-oauth-auth", &helper)]).unwrap();
        assert_eq!(synced1, vec!["kin-oauth-auth"]);
        assert_eq!(
            fs::metadata(store.join("bin/kin-oauth-auth"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o555
        );
        let synced2 = sync_shared_store_guest_bins(&store, &[("kin-oauth-auth", &helper)]).unwrap();
        assert!(synced2.is_empty());

        // 6. store_updater::rollback_claude_store works through a symlinked ancestor directory
        let alias_parent = temp_dir("rollback-alias");
        let alias_root = alias_parent.join("link");
        std::os::unix::fs::symlink(&root, &alias_root).unwrap();
        let rb = crate::store_updater::rollback_claude_store(&alias_root.join("store"), true);
        assert_eq!(
            rb["ok"],
            json!(true),
            "rollback_claude_store must work through symlinked ancestor: {rb}"
        );
        assert_eq!(rb["activeVersion"], json!("2.1.321"));
        assert_eq!(
            read_shared_store_claude_symlink(&store.join("claude/current")).as_deref(),
            Some("versions/2.1.321/claude")
        );
        remove_staged(&alias_parent);

        remove_staged(&root);
    }

    #[test]
    fn blocked_store_paths_surface_distinct_error_codes() {
        let root = temp_dir("blocked");
        let pkg = root.join("pkg");
        let digests = DigestCache::default();
        seed_crag_package(&pkg, "5.0.6", "2.1.324");

        // Regular file at store root -> fails inside sync_shared_store_claude
        let store = root.join("store");
        fs::write(&store, b"not-a-dir").unwrap();
        let err1 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions {
                create_if_missing: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err1.code, "crag_v2_store_claude_sync_failed");

        // Regular file at store/crag -> fails inside crag tree sync
        fs::remove_file(&store).unwrap();
        fs::create_dir_all(&store).unwrap();
        fs::write(store.join("crag"), b"not-a-dir").unwrap();
        let err2 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions {
                create_if_missing: true,
                ..Default::default()
            },
        )
        .unwrap_err();
        assert_eq!(err2.code, "crag_v2_store_sync_failed");

        // Symlink at store/crag or store/claude must be rejected without following or chmodding target.
        let decoy = root.join("decoy-dir");
        fs::create_dir_all(&decoy).unwrap();
        fs::set_permissions(&decoy, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(store.join("crag")).unwrap();
        std::os::unix::fs::symlink(&decoy, store.join("crag")).unwrap();
        let err3 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err3.code, "crag_v2_store_sync_failed");
        assert_eq!(
            fs::metadata(&decoy).unwrap().permissions().mode() & 0o777,
            0o700,
            "symlink target directory permissions must never be modified"
        );
        fs::remove_file(store.join("crag")).unwrap();
        remove_staged(&store.join("claude"));
        std::os::unix::fs::symlink(&decoy, store.join("claude")).unwrap();
        let err4 = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err4.code, "crag_v2_store_claude_sync_failed");
        assert_eq!(
            fs::metadata(&decoy).unwrap().permissions().mode() & 0o777,
            0o700,
            "claude symlink target directory permissions must never be modified"
        );

        remove_staged(&root);
    }

    #[test]
    fn restrictive_store_permissions_are_detected_and_healed_for_non_root_slots() {
        let root = temp_dir("perms");
        let pkg = root.join("pkg");
        let store = root.join("store");
        let digests = DigestCache::default();
        seed_crag_package_with_extras(&pkg, "5.0.7", "2.1.325", &[("assets/sub/meta.txt", b"ok")]);

        // Pre-existing store dir with restrictive 0700 (e.g. root umask 077) must be healed to 0755.
        fs::create_dir_all(&store).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();

        let out = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .expect("sync should heal 0700 store root");
        assert!(out.changed);
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o755
        );

        let verify_opts = {
            let mut o = VerifyOpts::new("amd64");
            o.allow_unbundled_store = true;
            o.shared_claude_store_root = store.to_string_lossy().into_owned();
            o
        };
        assert!(!shared_store_crag_would_change(
            &pkg,
            &store,
            &verify_opts,
            &digests
        ));

        // Simulate owner-only binary (0500) and private dirs (0700) that break non-root fthomas10.
        let bin325 = store.join("claude/versions/2.1.325/claude");
        let claude_ver_dir = store.join("claude/versions/2.1.325");
        let crag_ver_dir = store.join("crag/versions/5.0.7");
        let crag_entry = crag_ver_dir.join("crag-v2");
        fs::set_permissions(&bin325, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&claude_ver_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&crag_entry, fs::Permissions::from_mode(0o500)).unwrap();
        fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();

        let auth_err =
            verify_shared_store_auth_claude(&store, "amd64", None, &digests).unwrap_err();
        assert_eq!(auth_err.code, "shared_store_not_executable");
        assert!(shared_store_crag_would_change(
            &pkg,
            &store,
            &verify_opts,
            &digests
        ));

        let healed = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .expect("sync must heal 0700/0500 permissions");
        assert!(healed.changed);
        assert!(healed.claude_changed);
        assert!(healed.crag_changed);
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&claude_ver_dir).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(&bin325).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(&crag_entry).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert!(verify_shared_store_auth_claude(&store, "amd64", None, &digests).is_ok());
        assert!(!shared_store_crag_would_change(
            &pkg,
            &store,
            &verify_opts,
            &digests
        ));

        // Single-violation checks inside a reused crag/versions/<ver>/ tree: each restrictive
        // file or subdirectory must individually trigger drift detection and be healed in place.
        let cases: &[(&str, u32, u32)] = &[
            ("manifest.json", 0o600, 0o444),
            ("crag-v2.payload.enc", 0o400, 0o444),
            ("crag-license-public.pem", 0o640, 0o444),
            ("claude-code-2.1.325", 0o700, 0o755),
            ("claude-code-2.1.325/claude", 0o500, 0o555),
            ("assets", 0o700, 0o755),
            ("assets/sub", 0o700, 0o755),
            ("assets/sub/meta.txt", 0o600, 0o444),
        ];
        for &(rel, bad_mode, expected_mode) in cases {
            let target = crag_ver_dir.join(rel);
            fs::set_permissions(&target, fs::Permissions::from_mode(bad_mode)).unwrap();
            assert!(
                shared_store_crag_would_change(&pkg, &store, &verify_opts, &digests),
                "restrictive mode {bad_mode:o} on {rel} must trigger drift detection"
            );
            let out = sync_shared_store_crag(
                &store,
                "amd64",
                &pkg,
                &digests,
                &StoreSyncOptions::default(),
            )
            .unwrap_or_else(|e| panic!("sync must heal {rel} ({bad_mode:o}): {e}"));
            assert!(out.changed, "healing {rel} must report changed=true");
            assert!(
                out.crag_changed,
                "healing {rel} must report crag_changed=true"
            );
            assert!(
                !out.claude_changed,
                "healing {rel} must not rewrite store/claude"
            );
            assert_eq!(
                fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                expected_mode,
                "{rel} must be healed to {expected_mode:o}"
            );
            assert!(
                !shared_store_crag_would_change(&pkg, &store, &verify_opts, &digests),
                "store must be clean after healing {rel}"
            );
        }

        // Combined nested restrictive + writable drift across the reused tree heals in one pass.
        fs::set_permissions(
            crag_ver_dir.join("manifest.json"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        fs::set_permissions(&crag_entry, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(
            crag_ver_dir.join("assets/sub/meta.txt"),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        fs::set_permissions(
            crag_ver_dir.join("assets/sub"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        fs::set_permissions(
            crag_ver_dir.join("assets"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let combined = sync_shared_store_crag(
            &store,
            "amd64",
            &pkg,
            &digests,
            &StoreSyncOptions::default(),
        )
        .expect("combined restrictive/writable drift must heal in one pass");
        assert!(combined.changed && combined.crag_changed);
        assert_eq!(
            fs::metadata(crag_ver_dir.join("manifest.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert_eq!(
            fs::metadata(&crag_entry).unwrap().permissions().mode() & 0o777,
            0o555
        );
        assert_eq!(
            fs::metadata(crag_ver_dir.join("assets"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(crag_ver_dir.join("assets/sub"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::metadata(crag_ver_dir.join("assets/sub/meta.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        assert!(!shared_store_crag_would_change(
            &pkg,
            &store,
            &verify_opts,
            &digests
        ));

        remove_staged(&root);
    }
}
