//! CRAG v2 package trust (P8): `verifyCragV2Tree` (vm/wrap-cli-runtime.mjs:461-806) with its
//! helpers (`listCragV2Files` :285, `memberDigest` :435, `retainedClaudePath` :808,
//! `resolveManifestClaudePath` slot-engine.mjs:159, `validateReadOnlyNoFollowPath`
//! custom-os-runtime.mjs:340), the package locations (`cragV2PackageRoot` :220,
//! `cachedPackageRoot` :203, `installedCragV2Root` :1750), the architecture rules
//! (`normalizeCragArch` :86, `dockerPlatformArch` :95, `cragSlotArch` :156, `cragTargetArch` :172),
//! `matchesCragIssuer` :236, and `trust()` / `slotAuthority()` of vm/crag-license.mjs:409-485 —
//! the [`PackageTrust`] the license layer and the host subscription use.
//!
//! The verifier answers exactly Node's `{ ok, code, error }`; [`FsPackageTrust`] maps any refusal
//! to `license_unconfigured` like `trust()` does. Deliberate differences (DIFFERENCES.md C-12):
//! member digests are not persisted to `crag-member-digests.json` (an in-process cache keyed on
//! the same stat signature is kept); the per-root authority cache is keyed on the same
//! fingerprint (dev/ino/mode/uid/gid/size/mtime/ctime of every member).

use crate::license::{LicenseError, PackageAuthority, PackageTrust};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const CRAG_V2_DIR: &str = "crag-v2";
const CRAG_V2_ENTRY: &str = "crag-v2";
const CRAG_V2_CAPS: [&str; 5] = [
    "official_full",
    "zero",
    "cancel",
    "telemetry",
    "unix_socket_envelope",
];
const MEMBER_HEAD_BYTES: usize = 64;
const MAX_TRUST_ROOTS: usize = 8192;

/// A refusal of `verifyCragV2Tree`: `{ ok: false, code, error }`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeError {
    pub code: String,
    pub error: String,
}

fn te(code: &str, error: impl Into<String>) -> TreeError {
    TreeError {
        code: code.into(),
        error: error.into(),
    }
}

/// `{ ok: true, manifest, claudePath, claudeVersion, bundledClaude, externalClaudeBin? }`.
#[derive(Clone, Debug, PartialEq)]
pub struct VerifiedTree {
    pub manifest: Value,
    pub claude_path: String,
    pub claude_version: String,
    pub bundled_claude: bool,
    pub external_claude_bin: Option<PathBuf>,
}

/// Options of `verifyCragV2Tree(dir, opts)`.
#[derive(Clone, Debug, Default)]
pub struct VerifyOpts {
    /// `arch` (default `cragV2Arch()`), overridden by `expected_arch`.
    pub arch: String,
    pub expected_arch: Option<String>,
    pub expected_issuer_public_key_id: Option<String>,
    pub expected_payload_key_id: Option<String>,
    pub allow_previous_claude: bool,
    /// Default `isCustomOsRuntimeMode()`.
    pub allow_unbundled_store: bool,
    /// `sharedClaudeStoreRoot` (resolved by `resolveHostSharedStoreDir('', { … })`).
    pub shared_claude_store_root: String,
    pub external_claude_bin: String,
    /// Default `process.platform !== 'win32'` (always true here).
    pub require_read_only_external: bool,
}

impl VerifyOpts {
    pub fn new(arch: &str) -> Self {
        Self {
            arch: arch.into(),
            require_read_only_external: true,
            ..Self::default()
        }
    }
}

// ------------------------------------------------------------------------- member digests

#[derive(Clone)]
pub(crate) struct MemberDigest {
    key: String,
    size: u64,
    head: Vec<u8>,
    pub(crate) digest: String,
}

/// `memberDigestCache`: stat signature → digest (rehash on any change of inode/size/mtime/ctime).
#[derive(Default)]
pub struct DigestCache(Mutex<HashMap<PathBuf, MemberDigest>>);

fn stat_key(m: &fs::Metadata) -> String {
    let ms = |s: i64, ns: i64| s as f64 * 1000.0 + ns as f64 / 1e6;
    format!(
        "{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.size(),
        crate::js::f64_to_js(ms(m.mtime(), m.mtime_nsec())),
        crate::js::f64_to_js(ms(m.ctime(), m.ctime_nsec()))
    )
}

impl DigestCache {
    pub(crate) fn get(&self, file: &Path) -> std::io::Result<MemberDigest> {
        let st = fs::symlink_metadata(file)?;
        let key = stat_key(&st);
        if let Some(hit) = self.0.lock().unwrap_or_else(|e| e.into_inner()).get(file) {
            if hit.key == key {
                return Ok(hit.clone());
            }
        }
        let mut f = fs::File::open(file)?;
        let mut hash = Sha256::new();
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        let mut head: Option<Vec<u8>> = None;
        let mut size = 0u64;
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if head.is_none() {
                head = Some(buf[..n.min(MEMBER_HEAD_BYTES)].to_vec());
            }
            hash.update(&buf[..n]);
            size += n as u64;
        }
        let entry = MemberDigest {
            key,
            size,
            head: head.unwrap_or_default(),
            digest: hex::encode(hash.finalize()),
        };
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(file.to_path_buf(), entry.clone());
        Ok(entry)
    }
}

// ------------------------------------------------------------------------- helpers

/// `listCragV2Files(dir, prefix)` (readdir order).
fn list_files(dir: &Path, prefix: &str) -> Result<Vec<String>, TreeError> {
    let names = read_dir_names(dir).map_err(|_| {
        te(
            "crag_v2_package_missing",
            "CRAG v2 package directory is missing",
        )
    })?;
    let mut rows = Vec::new();
    for name in names {
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if rel.split('/').any(|p| p == ".." || p.is_empty()) {
            return Err(te(
                "crag_v2_manifest_invalid",
                format!("CRAG v2 path is unsafe: {rel}"),
            ));
        }
        let abs = dir.join(&name);
        let st = fs::symlink_metadata(&abs).map_err(|_| {
            te(
                "crag_v2_package_missing",
                format!("CRAG v2 package missing {rel}"),
            )
        })?;
        if st.file_type().is_symlink() {
            return Err(te(
                "crag_v2_symlink",
                format!("CRAG v2 package symlink is not allowed: {rel}"),
            ));
        }
        if st.is_dir() {
            rows.extend(list_files(&abs, &rel)?);
        } else if st.is_file() {
            rows.push(rel);
        } else {
            return Err(te(
                "crag_v2_manifest_invalid",
                format!("CRAG v2 package member is not a regular file: {rel}"),
            ));
        }
    }
    Ok(rows)
}

/// `fs.readdirSync(dir)`: libuv's scandir sorts names with `strcmp` (byte order), so the first
/// refusal reported is the same one.
fn read_dir_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let mut v: Vec<String> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    Ok(v)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `/^claude-code-(\d+\.\d+\.\d+(?:-[A-Za-z0-9.]+)?)$/` → version.
fn claude_dir_version(s: &str) -> Option<&str> {
    let v = s.strip_prefix("claude-code-")?;
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if let Some(p) = pre {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
            return None;
        }
    }
    Some(v)
}

/// `CRAG_CLAUDE_PATH_RE` → version.
fn claude_path_version(s: &str) -> Option<&str> {
    let dir = s.strip_suffix("/claude")?;
    claude_dir_version(dir)
}

/// `resolveManifestClaudePath(manifest)` → (path, dir, version).
pub fn resolve_manifest_claude_path(manifest: &Value) -> Option<(String, String, String)> {
    let m = manifest.as_object()?;
    if let Some(official) = m.get("officialClaude").filter(|v| !v.is_null()) {
        let o = official.as_object()?;
        let raw = o.get("path")?.as_str()?;
        let version = claude_path_version(raw)?.to_string();
        if let Some(v) = o.get("version").filter(|v| !v.is_null()) {
            if v.as_str() != Some(version.as_str()) {
                return None;
            }
        }
        return Some((raw.to_string(), format!("claude-code-{version}"), version));
    }
    let sha = m.get("sha256")?.as_object()?;
    let matches: Vec<(String, String, String)> = sha
        .keys()
        .filter_map(|rel| {
            claude_path_version(rel)
                .map(|v| (rel.clone(), format!("claude-code-{v}"), v.to_string()))
        })
        .collect();
    if matches.len() == 1 {
        matches.into_iter().next()
    } else {
        None
    }
}

/// `retainedClaudePath(rel, currentPath)`.
pub fn retained_claude_path(rel: &str, current_path: &str) -> bool {
    let Some(slash) = rel.find('/') else {
        return false;
    };
    if slash == 0 {
        return false;
    }
    let top = &rel[..slash];
    if claude_dir_version(top).is_none() {
        return false;
    }
    let current = current_path.split('/').next().unwrap_or("");
    current.is_empty() || top != current
}

/// `/(?:^|\/)(?:src|node_modules)(?:\/|$)/`, `/\.(?:[cm]?js|rs|pem\.key)$/`,
/// `/(?:private|payload-key|crag-license(?:\.exe)?$)/i`.
fn prohibited(rel: &str) -> bool {
    if rel == "crag-v2-core" {
        return true;
    }
    if rel.split('/').any(|p| p == "src" || p == "node_modules") {
        return true;
    }
    if [".js", ".cjs", ".mjs", ".rs", ".pem.key"]
        .iter()
        .any(|s| rel.ends_with(s))
    {
        return true;
    }
    let l = rel.to_ascii_lowercase();
    l.contains("private")
        || l.contains("payload-key")
        || l.ends_with("crag-license")
        || l.ends_with("crag-license.exe")
}

fn elf64_le_exec(head: &[u8], size: u64) -> bool {
    size >= 64
        && head.len() >= 64
        && head[..4] == [0x7f, 0x45, 0x4c, 0x46]
        && head[4] == 2
        && head[5] == 1
        && head[6] == 1
        && matches!(u16::from_le_bytes([head[16], head[17]]), 2 | 3)
}

fn elf_machine(head: &[u8]) -> u16 {
    u16::from_le_bytes([head[18], head[19]])
}

fn arch_machine(arch: &str) -> u16 {
    if arch == "amd64" { 62 } else { 183 }
}

/// `/^-----BEGIN PUBLIC KEY-----\s+[A-Za-z0-9+/=\r\n]+-----END PUBLIC KEY-----\s*$/`.
fn pem_shape(pem: &str) -> bool {
    let Some(rest) = pem.strip_prefix("-----BEGIN PUBLIC KEY-----") else {
        return false;
    };
    let ws = |c: char| crate::js::is_js_space(c);
    let body_start = rest.trim_start_matches(ws);
    if body_start.len() == rest.len() {
        return false;
    }
    let Some(end) = body_start.find("-----END PUBLIC KEY-----") else {
        return false;
    };
    let body = &body_start[..end];
    if body.is_empty()
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'\r' | b'\n'))
    {
        return false;
    }
    body_start[end + "-----END PUBLIC KEY-----".len()..]
        .chars()
        .all(ws)
}

fn verify_domain(key: &VerifyingKey, domain: &[u8], msg: &str, sig: &Value) -> bool {
    let Some(sig) = sig.as_str() else {
        return false;
    };
    let Ok(raw) = crate::license::token::decode_license_bytes(sig, Some(64)) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&raw) else {
        return false;
    };
    let mut m = domain.to_vec();
    m.extend_from_slice(msg.as_bytes());
    key.verify(&m, &sig).is_ok()
}

/// `validateReadOnlyNoFollowPath(target, prefix, { requireExecutable: true, requireNotWritable })`.
fn validate_read_only_no_follow(
    target: &Path,
    prefix: &Path,
    require_not_writable: bool,
) -> Result<PathBuf, TreeError> {
    let pst = match fs::symlink_metadata(prefix) {
        Ok(s) => s,
        Err(_) => {
            return Err(te(
                "shared_store_prefix_missing",
                "store prefix directory is missing",
            ));
        }
    };
    if pst.file_type().is_symlink() || !pst.is_dir() {
        return Err(te(
            "shared_store_prefix_invalid",
            "store prefix must be a real directory",
        ));
    }
    let real_prefix = fs::canonicalize(prefix).map_err(|_| {
        te(
            "shared_store_prefix_missing",
            "store prefix directory is missing",
        )
    })?;
    let resolved = crate::fsx::resolve(target);
    let lexical_prefix = crate::fsx::resolve(prefix);
    let rel = resolved
        .strip_prefix(&real_prefix)
        .or_else(|_| resolved.strip_prefix(&lexical_prefix))
        .map_err(|_| {
            te(
                "shared_store_path_escape",
                format!(
                    "target path escapes read-only store whitelist: {}",
                    target.display()
                ),
            )
        })?;
    let parts: Vec<_> = rel.components().collect();
    if parts.is_empty()
        || parts
            .iter()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return Err(te(
            "shared_store_path_escape",
            format!(
                "target path escapes read-only store whitelist: {}",
                target.display()
            ),
        ));
    }
    let mut current = real_prefix.clone();
    for (i, part) in parts.iter().enumerate() {
        current.push(part.as_os_str());
        let st = fs::symlink_metadata(&current).map_err(|_| {
            te(
                "shared_store_target_missing",
                format!("missing store path: {}", current.display()),
            )
        })?;
        if st.file_type().is_symlink() {
            return Err(te(
                "shared_store_symlink_rejected",
                format!(
                    "symlink rejected inside read-only store path: {}",
                    current.display()
                ),
            ));
        }
        let last = i == parts.len() - 1;
        if !last && !st.is_dir() {
            return Err(te(
                "shared_store_path_invalid",
                format!("expected directory component: {}", current.display()),
            ));
        }
        if last {
            if !st.is_file() {
                return Err(te(
                    "shared_store_path_invalid",
                    format!("target must be a regular file: {}", current.display()),
                ));
            }
            let mode = st.permissions().mode();
            if mode & 0o111 == 0 {
                return Err(te(
                    "shared_store_not_executable",
                    format!(
                        "shared store binary is missing executable permission: {}",
                        current.display()
                    ),
                ));
            }
            if require_not_writable && mode & 0o222 != 0 {
                return Err(te(
                    "shared_store_writable_rejected",
                    format!(
                        "shared store binary must be read-only (non-writable): {}",
                        current.display()
                    ),
                ));
            }
        }
    }
    match crate::fsx::open_read_nofollow(&current) {
        Ok(f) => match f.metadata() {
            Ok(m) if m.is_file() => Ok(current),
            _ => Err(te(
                "shared_store_path_invalid",
                "opened target is not a regular file",
            )),
        },
        Err(e) => Err(te(
            if e.raw_os_error() == Some(libc::ELOOP) {
                "shared_store_symlink_rejected"
            } else {
                "shared_store_open_failed"
            },
            format!("O_NOFOLLOW open failed: {e}"),
        )),
    }
}

// ------------------------------------------------------------------------- the verifier

/// `verifyCragV2Tree(dir, opts)`.
pub fn verify_crag_v2_tree(
    dir: &Path,
    opts: &VerifyOpts,
    digests: &DigestCache,
) -> Result<VerifiedTree, TreeError> {
    let target_arch = opts
        .expected_arch
        .clone()
        .unwrap_or_else(|| opts.arch.clone());
    match fs::symlink_metadata(dir) {
        Ok(st) if st.file_type().is_symlink() => {
            return Err(te(
                "crag_v2_symlink",
                "CRAG v2 package root must not be a symlink",
            ));
        }
        Ok(st) if !st.is_dir() => {
            return Err(te(
                "crag_v2_package_missing",
                "CRAG v2 package root must be a directory",
            ));
        }
        Ok(_) => {}
        Err(_) => {
            return Err(te(
                "crag_v2_package_missing",
                "CRAG v2 package directory is missing",
            ));
        }
    }
    let listed = list_files(dir, "")?;
    let manifest = fs::read(dir.join("manifest.json"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| crate::js::parse(t.strip_prefix('\u{feff}').unwrap_or(&t)))
        .ok_or_else(|| {
            te(
                "crag_v2_manifest_invalid",
                "CRAG v2 manifest.json is missing or invalid",
            )
        })?;
    let Some(m) = manifest.as_object() else {
        return Err(te(
            "crag_v2_manifest_invalid",
            "CRAG v2 manifest must be an object",
        ));
    };
    let s = |k: &str| m.get(k).and_then(Value::as_str);
    if s("family") != Some("crag") || s("version") != Some("v2") {
        return Err(te(
            "crag_v2_manifest_invalid",
            "CRAG v2 manifest family/version mismatch",
        ));
    }
    let arch = s("arch");
    if !matches!(arch, Some("amd64" | "arm64")) || arch != Some(target_arch.as_str()) {
        let shown = match m.get("arch") {
            None => "undefined".to_string(),
            Some(Value::String(x)) => x.clone(),
            Some(Value::Null) => "null".to_string(),
            Some(Value::Array(a)) => a
                .iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    o => crate::js::stringify(o),
                })
                .collect::<Vec<_>>()
                .join(","),
            Some(Value::Object(_)) => "[object Object]".to_string(),
            Some(o) => crate::js::stringify(o),
        };
        return Err(te(
            "crag_v2_arch_mismatch",
            format!("CRAG v2 arch {shown} does not match {target_arch}"),
        ));
    }
    let manifest_arch = arch.unwrap_or("").to_string();
    let v6 = manifest["kernel_generation"] == 6
        || s("software_version").is_some_and(|v| v.starts_with("6."));
    if manifest_arch == "arm64"
        && v6
        && (s("target") != Some("aarch64-unknown-linux-gnu")
            || manifest["elf"]["machine"] != 183
            || manifest["officialClaude"]["elf"]["machine"] != 183)
    {
        return Err(te(
            "crag_v2_arch_mismatch",
            "CRAG 6 requires Linux ARM64 binaries",
        ));
    }
    if m.get("encrypted") != Some(&Value::Bool(true))
        || s("runtime") != Some("native")
        || s("entrypoint") != Some(CRAG_V2_ENTRY)
    {
        return Err(te(
            "crag_v2_manifest_invalid",
            "CRAG v2 requires runtime=native and entrypoint=crag-v2",
        ));
    }
    let caps_ok = m
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|caps| {
            CRAG_V2_CAPS
                .iter()
                .all(|c| caps.iter().any(|x| x.as_str() == Some(*c)))
        });
    if !caps_ok {
        return Err(te(
            "crag_v2_capabilities",
            "CRAG v2 manifest is missing required capabilities",
        ));
    }
    let Some(sha) = m.get("sha256").and_then(Value::as_object) else {
        return Err(te(
            "crag_v2_manifest_invalid",
            "CRAG v2 manifest sha256 map is missing",
        ));
    };
    let Some((claude_path, claude_dir, claude_version)) = resolve_manifest_claude_path(&manifest)
    else {
        return Err(te(
            "crag_v2_manifest_invalid",
            "CRAG v2 manifest officialClaude path is missing or invalid",
        ));
    };
    let official_obj = m.get("officialClaude").and_then(Value::as_object);
    if (v6 || manifest_arch == "arm64") && !manifest["officialClaude"]["signature"].is_string() {
        return Err(invalid_auth());
    }
    let unbundled = official_obj.is_some_and(|o| o.get("bundled") == Some(&Value::Bool(false)));
    if unbundled && !opts.allow_unbundled_store {
        return Err(invalid_auth());
    }
    let expected: Vec<&String> = sha.keys().collect();
    let expected_set: BTreeSet<&str> = expected.iter().map(|s| s.as_str()).collect();
    let required: Vec<&str> = if unbundled {
        vec![
            CRAG_V2_ENTRY,
            "crag-license-public.pem",
            "crag-v2.payload.enc",
        ]
    } else {
        vec![
            CRAG_V2_ENTRY,
            claude_path.as_str(),
            "crag-license-public.pem",
            "crag-v2.payload.enc",
        ]
    };
    for r in required {
        if !expected_set.contains(r) {
            return Err(te(
                "crag_v2_manifest_invalid",
                format!("CRAG v2 manifest does not hash {r}"),
            ));
        }
    }
    for rel in &expected {
        if rel.starts_with("claude-code-") && !rel.starts_with(&format!("{claude_dir}/")) {
            return Err(te(
                "crag_v2_manifest_invalid",
                format!("CRAG v2 manifest mixes multiple official Claude versions: {rel}"),
            ));
        }
    }
    let present: Vec<&String> = listed.iter().filter(|r| *r != "manifest.json").collect();
    let present_set: BTreeSet<&str> = present.iter().map(|s| s.as_str()).collect();
    for rel in &expected {
        if rel.contains('\\')
            || rel.contains('\0')
            || rel.contains(':')
            || rel
                .split('/')
                .any(|p| p.is_empty() || p == "." || p == "..")
        {
            return Err(te(
                "crag_v2_manifest_invalid",
                format!("CRAG v2 manifest path is unsafe: {rel}"),
            ));
        }
        if !sha
            .get(rel.as_str())
            .and_then(Value::as_str)
            .is_some_and(is_hex64)
        {
            return Err(te(
                "crag_v2_manifest_invalid",
                "CRAG v2 hashes must be lowercase SHA-256",
            ));
        }
        if prohibited(rel) {
            return Err(te(
                "crag_v2_manifest_invalid",
                "CRAG v2 package contains prohibited plaintext or supplier material",
            ));
        }
        if !present_set.contains(rel.as_str()) {
            return Err(te(
                "crag_v2_hash_mismatch",
                format!("CRAG v2 package missing {rel}"),
            ));
        }
    }
    for rel in &present {
        if !expected_set.contains(rel.as_str()) {
            if opts.allow_previous_claude && retained_claude_path(rel, &claude_path) {
                continue;
            }
            return Err(te(
                "crag_v2_hash_mismatch",
                format!("CRAG v2 package has unlisted file {rel}"),
            ));
        }
        let file = dir.join(rel.as_str());
        let d = digests.get(&file).map_err(|_| invalid_auth())?;
        if Some(d.digest.as_str()) != sha.get(rel.as_str()).and_then(Value::as_str) {
            return Err(te(
                "crag_v2_hash_mismatch",
                format!("CRAG v2 hash mismatch: {rel}"),
            ));
        }
        let required_elf =
            rel.as_str() == CRAG_V2_ENTRY || (!unbundled && rel.as_str() == claude_path);
        if required_elf || d.head.starts_with(&[0x7f, 0x45, 0x4c, 0x46]) {
            if !required_elf {
                return Err(te(
                    "crag_v2_manifest_invalid",
                    "CRAG v2 may only ship the native bootstrap and separate official Claude executables",
                ));
            }
            if !elf64_le_exec(&d.head, d.size) {
                return Err(te(
                    "crag_v2_elf_invalid",
                    format!("CRAG v2 requires a Linux ELF64 executable: {rel}"),
                ));
            }
            if elf_machine(&d.head) != arch_machine(&manifest_arch) {
                return Err(te(
                    "crag_v2_arch_mismatch",
                    format!("CRAG v2 ELF machine does not match {manifest_arch}: {rel}"),
                ));
            }
            let mode = fs::metadata(&file)
                .map(|m| m.permissions().mode())
                .unwrap_or(0);
            if mode & 0o111 == 0 {
                return Err(te(
                    "crag_v2_elf_invalid",
                    format!("CRAG v2 executable permission is missing: {rel}"),
                ));
            }
        }
    }
    let external = authorize(
        dir,
        m,
        sha,
        &manifest_arch,
        (&claude_path, &claude_version),
        unbundled,
        opts,
        digests,
    )?;
    Ok(VerifiedTree {
        manifest: manifest.clone(),
        claude_path,
        claude_version,
        bundled_claude: !unbundled,
        external_claude_bin: external,
    })
}

fn invalid_auth() -> TreeError {
    te(
        "crag_v2_manifest_invalid",
        "CRAG v2 encrypted package authorization is invalid",
    )
}

/// The `try { … } catch { invalid }` block of `verifyCragV2Tree` (:575-791): signatures and the
/// official Claude binding. Explicit refusals inside it keep their own codes.
#[allow(clippy::too_many_arguments)]
fn authorize(
    dir: &Path,
    m: &Map<String, Value>,
    sha: &Map<String, Value>,
    manifest_arch: &str,
    claude: (&str, &str),
    unbundled: bool,
    opts: &VerifyOpts,
    digests: &DigestCache,
) -> Result<Option<PathBuf>, TreeError> {
    let (claude_path, claude_version) = claude;
    let auth = m.get("authorization");
    let payload = m.get("payload");
    let pem = fs::read(dir.join("crag-license-public.pem"))
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(invalid_auth)?;
    if !pem_shape(&pem) {
        return Err(invalid_auth());
    }
    let key = crate::license::token::ed25519_from_pem(&pem).ok_or_else(invalid_auth)?;
    let raw = key.as_bytes();
    let a = |k: &str| auth.and_then(|x| x.get(k));
    let p = |k: &str| payload.and_then(|x| x.get(k));
    let astr = |k: &str| a(k).and_then(Value::as_str);
    let pstr = |k: &str| p(k).and_then(Value::as_str);
    let pub_ok = astr("public_key")
        .and_then(|v| crate::license::token::decode_license_bytes(v, Some(32)).ok())
        .is_some_and(|b| b.as_slice() == raw);
    let key_id = hex::encode(Sha256::digest(raw));
    let hexes = ["key_id", "plaintext_sha256", "ciphertext_sha256"]
        .iter()
        .all(|k| pstr(k).is_some_and(is_hex64));
    if astr("scheme") != Some("ed25519-x25519-v1")
        || astr("product") != Some("crag-v2")
        || !pub_ok
        || astr("public_key_id") != Some(key_id.as_str())
        || pstr("path") != Some("crag-v2.payload.enc")
        || pstr("format") != Some("CRAGV2E1")
        || pstr("algorithm") != Some("aes-256-gcm")
        || !hexes
        || pstr("ciphertext_sha256") != sha.get("crag-v2.payload.enc").and_then(Value::as_str)
    {
        return Err(invalid_auth());
    }
    if let Some(want) = opts
        .expected_issuer_public_key_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        if astr("public_key_id") != Some(want) {
            return Err(te(
                "crag_v2_identity_mismatch",
                "CRAG v2 issuer public key id does not match expected identity",
            ));
        }
    }
    if let Some(want) = opts
        .expected_payload_key_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        if pstr("key_id") != Some(want) {
            return Err(te(
                "crag_v2_identity_mismatch",
                "CRAG v2 payload key id does not match expected identity",
            ));
        }
    }
    let d = digests
        .get(&dir.join("crag-v2.payload.enc"))
        .map_err(|_| invalid_auth())?;
    if d.size <= 36 || !d.head.starts_with(b"CRAGV2E1") {
        return Err(invalid_auth());
    }
    let signed = format!(
        "{{\"product\":\"crag-v2\",\"format\":{},\"algorithm\":{},\"key_id\":{},\"plaintext_sha256\":{},\"ciphertext_sha256\":{}}}",
        crate::js::quote(pstr("format").unwrap_or("")),
        crate::js::quote(pstr("algorithm").unwrap_or("")),
        crate::js::quote(pstr("key_id").unwrap_or("")),
        crate::js::quote(pstr("plaintext_sha256").unwrap_or("")),
        crate::js::quote(pstr("ciphertext_sha256").unwrap_or("")),
    );
    if !verify_domain(
        &key,
        b"CRAG-PAYLOAD-V1\0",
        &signed,
        p("signature").unwrap_or(&Value::Null),
    ) {
        return Err(invalid_auth());
    }
    let Some(official) = m.get("officialClaude").and_then(Value::as_object) else {
        return Ok(None);
    };
    let bundled = official.get("bundled");
    if bundled.is_some() && bundled != Some(&Value::Bool(true)) && !unbundled {
        return Err(invalid_auth());
    }
    let signed_official = |sha256: &str| {
        format!(
            "{{\"product\":\"crag-v2\",\"arch\":{},\"version\":{},\"path\":{},\"sha256\":{}}}",
            crate::js::quote(manifest_arch),
            crate::js::quote(claude_version),
            crate::js::quote(claude_path),
            crate::js::quote(sha256),
        )
    };
    if unbundled {
        let osha = official
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| is_hex64(s))
            .ok_or_else(invalid_auth)?;
        if !official
            .get("signature")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            return Err(invalid_auth());
        }
        if !verify_domain(
            &key,
            b"CRAG-OFFICIAL-CLAUDE-V1\0",
            &signed_official(osha),
            official.get("signature").unwrap_or(&Value::Null),
        ) {
            return Err(invalid_auth());
        }
        let store_root = js_trim_owned(&opts.shared_claude_store_root);
        if store_root.is_empty() {
            return Err(te(
                "crag_v2_shared_store_missing",
                "CRAG v2 unbundled officialClaude requires a configured read-only shared store root",
            ));
        }
        let store_root = crate::fsx::resolve(Path::new(&store_root));
        let versions = store_root.join("claude").join("versions");
        let candidate = if opts.external_claude_bin.is_empty() {
            versions.join(claude_version).join("claude")
        } else {
            PathBuf::from(&opts.external_claude_bin)
        };
        let checked =
            validate_read_only_no_follow(&candidate, &versions, opts.require_read_only_external)?;
        let d = digests.get(&checked).map_err(|_| invalid_auth())?;
        if !elf64_le_exec(&d.head, d.size) {
            return Err(te(
                "crag_v2_elf_invalid",
                format!(
                    "CRAG v2 shared store official Claude must be a Linux ELF64 executable: {}",
                    checked.display()
                ),
            ));
        }
        if elf_machine(&d.head) != arch_machine(manifest_arch) {
            return Err(te(
                "crag_v2_arch_mismatch",
                format!("CRAG v2 shared store official Claude arch does not match {manifest_arch}"),
            ));
        }
        if d.digest != osha {
            return Err(te(
                "crag_v2_hash_mismatch",
                format!(
                    "CRAG v2 shared store official Claude SHA-256 mismatch: {}",
                    checked.display()
                ),
            ));
        }
        return Ok(Some(checked));
    }
    let expected_sha = sha.get(claude_path).and_then(Value::as_str).unwrap_or("");
    // Pre-v6 manifests could contain just a Claude path and version.
    if bundled.is_some() || official.contains_key("sha256") || official.contains_key("signature") {
        let sig = official.get("signature").unwrap_or(&Value::Null);
        if official.get("sha256").and_then(Value::as_str) != Some(expected_sha)
            || !is_hex64(expected_sha)
        {
            return Err(invalid_auth());
        }
        if !verify_domain(
            &key,
            b"CRAG-OFFICIAL-CLAUDE-V1\0",
            &signed_official(expected_sha),
            sig,
        ) {
            return Err(invalid_auth());
        }
    }
    Ok(None)
}

// ------------------------------------------------------------------------- arch + locations

/// `normalizeCragArch(raw)`.
pub fn normalize_crag_arch(raw: &str) -> String {
    let v = js_trim_owned(raw).to_lowercase();
    match v.as_str() {
        "x64" | "x86_64" | "amd64" => "amd64".into(),
        "arm64" | "aarch64" => "arm64".into(),
        _ => v,
    }
}

/// `dockerPlatformArch(DOCKER_DEFAULT_PLATFORM, 'linux')`.
pub fn docker_platform_arch(spec: &str) -> String {
    let raw = js_trim_owned(spec).to_lowercase();
    if raw.is_empty() {
        return String::new();
    }
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() == 1 {
        return normalize_crag_arch(parts[0]);
    }
    if parts.first() != Some(&"linux") {
        return raw;
    }
    normalize_crag_arch(parts.get(1).copied().unwrap_or(""))
}

/// `elfMachineArch(file)`.
fn elf_machine_arch(file: &Path) -> String {
    let Ok(st) = fs::symlink_metadata(file) else {
        return String::new();
    };
    if !st.is_file() || st.len() < 64 {
        return String::new();
    }
    let mut head = [0u8; 64];
    let Ok(mut f) = fs::File::open(file) else {
        return String::new();
    };
    if f.read_exact(&mut head).is_err() {
        return String::new();
    }
    if head[..4] != [0x7f, 0x45, 0x4c, 0x46] || head[4] != 2 || head[5] != 1 {
        return String::new();
    }
    match elf_machine(&head) {
        62 => "amd64".into(),
        183 => "arm64".into(),
        n => format!("elf-{n}"),
    }
}

/// Host facts the architecture rules read (`process.arch`, `DOCKER_DEFAULT_PLATFORM`, env).
#[derive(Clone, Debug)]
pub struct PackageEnv {
    pub project_root: PathBuf,
    /// `process.arch` normalized (`amd64` / `arm64`).
    pub host_arch: String,
    pub docker_default_platform: String,
    /// `KIN_CRAG_V2_ROOT`.
    pub crag_v2_root: String,
    /// `KIN_OS_RUNTIME_MODE`.
    pub os_runtime_mode: String,
    /// `KIN_SHARED_STORE_DIR`.
    pub shared_store_dir: String,
}

impl PackageEnv {
    pub fn from_process(project_root: PathBuf) -> Self {
        let v = |k: &str| std::env::var(k).unwrap_or_default();
        Self {
            project_root,
            host_arch: normalize_crag_arch(std::env::consts::ARCH),
            docker_default_platform: v("DOCKER_DEFAULT_PLATFORM"),
            crag_v2_root: v("KIN_CRAG_V2_ROOT"),
            os_runtime_mode: v("KIN_OS_RUNTIME_MODE"),
            shared_store_dir: v("KIN_SHARED_STORE_DIR"),
        }
    }

    fn base(&self) -> PathBuf {
        self.project_root.join("share/crag/kernels/v2")
    }

    fn has_selection_for_arch(&self, arch: &str) -> bool {
        if arch.is_empty() {
            return false;
        }
        is_file(&self.base().join(format!("current-{arch}.json")))
            || is_file(&self.base().join(arch).join("manifest.json"))
    }

    fn staged_slot_binary_arch(&self, vm_id: &str) -> String {
        if !crate::subscription::is_valid_vm_id(vm_id) {
            return String::new();
        }
        let dir = wrap_cli_home(&self.project_root, vm_id);
        for name in ["cc-node", "kin-kernel.bin", "cli-node"] {
            let a = elf_machine_arch(&dir.join(name));
            if !a.is_empty() {
                return a;
            }
        }
        String::new()
    }

    /// `cragTargetArch(projectRoot)`.
    pub fn target_arch(&self) -> String {
        // A legacy Docker default or staged wrap binary cannot run CRAG's user namespaces.
        if matches!(self.host_arch.as_str(), "arm64" | "amd64") {
            return vm2_core::crag_target::local_arch(
                &self.host_arch,
                &self.docker_default_platform,
            )
            .into();
        }
        let pa = docker_platform_arch(&self.docker_default_platform);
        if !pa.is_empty() {
            return pa;
        }
        let host = self.host_arch.clone();
        if self.has_selection_for_arch(&host) {
            return host;
        }
        if self.has_selection_for_arch("amd64") {
            return "amd64".into();
        }
        let vms = self.project_root.join("vms");
        let mut saw = String::new();
        let mut names: Vec<String> = fs::read_dir(&vms)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        for name in names {
            if !name.ends_with(".json") || name.starts_with('.') {
                continue;
            }
            if crate::subscription::is_reserved_vm_id(&name[..name.len() - 5]) {
                continue;
            }
            let Some(vm) = fs::read_to_string(vms.join(&name))
                .ok()
                .and_then(|t| crate::js::parse(&t))
            else {
                continue;
            };
            if !vm.is_object() || is_codex(&vm) || str_of(&vm, "node_platform") == "darwin" {
                continue;
            }
            let explicit = explicit_arch(&vm);
            if explicit == "amd64" {
                return explicit;
            }
            if !explicit.is_empty() {
                if saw.is_empty() {
                    saw = explicit;
                }
                continue;
            }
            if crate::js::truthy(vm.get("node_id")) || crate::subscription::is_kvm_runtime(&vm) {
                return "amd64".into();
            }
            let staged = self.staged_slot_binary_arch(&str_of(&vm, "id"));
            if staged == "amd64" {
                return staged;
            }
            if !staged.is_empty() && saw.is_empty() {
                saw = staged;
            }
        }
        if saw.is_empty() { host } else { saw }
    }

    /// `cragSlotArch(projectRoot, vm)`.
    pub fn slot_arch(&self, vm: &Value) -> String {
        if str_of(vm, "node_platform") == "darwin" {
            return "darwin".into();
        }
        let explicit = explicit_arch(vm);
        let remote =
            crate::js::truthy(vm.get("node_id")) || crate::subscription::is_kvm_runtime(vm);
        if remote || matches!(self.host_arch.as_str(), "arm64" | "amd64") {
            return vm2_core::crag_target::slot_arch(
                &self.host_arch,
                &self.docker_default_platform,
                &explicit,
                remote,
            )
            .into();
        }
        if !explicit.is_empty() {
            return explicit;
        }
        let pa = docker_platform_arch(&self.docker_default_platform);
        if !pa.is_empty() {
            return pa;
        }
        if self.host_arch != "amd64" && self.has_selection_for_arch(&self.host_arch) {
            return self.host_arch.clone();
        }
        let staged = self.staged_slot_binary_arch(&str_of(vm, "id"));
        if !staged.is_empty() {
            return staged;
        }
        self.target_arch()
    }

    /// The catalogue pin and shared-store verification both depend on this target.
    pub fn catalog_target(&self, vm: Option<&Value>) -> (String, bool) {
        match vm {
            Some(slot) => (self.slot_arch(slot), self.is_custom_os_slot(vm)),
            None => (self.target_arch(), false),
        }
    }

    /// `cragV2PackageRoot(projectRoot, arch)` (`Err` = `kernel_cache_invalid`).
    pub fn package_root(&self, arch: &str) -> Result<Option<PathBuf>, String> {
        let env = js_trim_owned(&self.crag_v2_root);
        if !env.is_empty() && is_file(&Path::new(&env).join("manifest.json")) {
            return Ok(Some(PathBuf::from(env)));
        }
        let base = self.base();
        if let Some(cached) = cached_package_root(&base, arch)? {
            if !is_file(&cached.join("manifest.json")) {
                return Err("kernel_cache_invalid".into());
            }
            return Ok(Some(cached));
        }
        let staged = base.join(arch);
        Ok(is_file(&staged.join("manifest.json")).then_some(staged))
    }

    /// `installedCragV2Root(projectRoot, vm)`.
    pub fn installed_root(&self, vm: &Value) -> Option<PathBuf> {
        let id = str_of(vm, "id");
        if !crate::subscription::is_valid_vm_id(&id) || crate::js::truthy(vm.get("node_id")) {
            return None;
        }
        let p = wrap_cli_home(&self.project_root, &id).join(CRAG_V2_DIR);
        fs::symlink_metadata(&p).ok().map(|_| p)
    }

    /// `isCustomOsSlot(vm)`.
    pub fn is_custom_os_slot(&self, vm: Option<&Value>) -> bool {
        match explicit_custom_os_mode(&self.os_runtime_mode) {
            Some(false) => return false,
            Some(true) => return true,
            None => {}
        }
        let Some(vm) = vm else {
            return false;
        };
        let kernel = js_trim_owned(&str_of(vm, "kernel")).to_lowercase();
        if kernel == "crag-debian13" || kernel == "debian-13" {
            return true;
        }
        let rt = vm.get("runtime");
        if let Some(mode) = rt
            .and_then(|r| r.as_object())
            .and_then(|r| r.get("runtime_mode"))
        {
            let raw = match mode {
                Value::String(s) => s.clone(),
                Value::Null => String::new(),
                o => crate::js::stringify(o),
            };
            return explicit_custom_os_mode(&raw) == Some(true)
                || matches!(
                    js_trim_owned(&raw)
                        .to_lowercase()
                        .replace('_', "-")
                        .as_str(),
                    "custom-os" | "debian-13" | "debian13" | "crag-debian13" | "baked"
                );
        }
        rt.and_then(|r| r.get("custom_os")) == Some(&Value::Bool(true))
            || rt.and_then(|r| r.get("shared_store")) == Some(&Value::Bool(true))
            || vm.get("shared_store") == Some(&Value::Bool(true))
    }

    /// `resolveHostSharedStoreDir(projectRoot)`.
    pub fn shared_store_dir(&self) -> String {
        let explicit = js_trim_owned(&self.shared_store_dir);
        if !explicit.is_empty() {
            return crate::fsx::resolve(Path::new(&explicit))
                .to_string_lossy()
                .into_owned();
        }
        crate::fsx::resolve(&self.project_root.join("store"))
            .to_string_lossy()
            .into_owned()
    }

    pub fn store_for_arch(&self, arch: &str) -> String {
        vm2_core::crag_target::store_dir(self.shared_store_dir(), arch)
    }

    /// `isCustomOsRuntimeMode()` (global env only).
    pub fn custom_os_runtime_mode(&self) -> bool {
        explicit_custom_os_mode(&self.os_runtime_mode) == Some(true)
    }
}

fn explicit_custom_os_mode(raw: &str) -> Option<bool> {
    let v = js_trim_owned(raw).to_lowercase().replace('_', "-");
    match v.as_str() {
        "" => None,
        "custom-os" | "debian-13" | "debian13" | "crag-debian13" | "baked" => Some(true),
        "legacy" => Some(false),
        _ => None,
    }
}

fn wrap_cli_home(root: &Path, id: &str) -> PathBuf {
    root.join("vms").join(id).join("cli-home").join(".kin")
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn str_of(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(o) => crate::js::stringify(o),
    }
}

fn explicit_arch(vm: &Value) -> String {
    let pick = |v: Option<&Value>| {
        v.filter(|x| crate::js::truthy(Some(x))).map(|x| match x {
            Value::String(s) => s.clone(),
            o => crate::js::stringify(o),
        })
    };
    let raw = pick(vm.get("runtime").and_then(|r| r.get("arch")))
        .or_else(|| pick(vm.get("node_arch")))
        .or_else(|| pick(vm.get("arch")))
        .unwrap_or_default();
    normalize_crag_arch(&raw)
}

fn js_trim_owned(s: &str) -> String {
    crate::host_id::js_trim(s).to_string()
}

/// `String(v || '').trim().toLowerCase()`.
fn label(vm: &Value, k: &str) -> String {
    match vm.get(k) {
        Some(v) if crate::js::truthy(Some(v)) => js_trim_owned(&match v {
            Value::String(s) => s.clone(),
            o => crate::js::stringify(o),
        })
        .to_lowercase(),
        _ => String::new(),
    }
}

/// `isCodexVm(vm)` (vm-kind.mjs `normalizeVmKind`).
fn is_codex(vm: &Value) -> bool {
    let codex = |v: &str| {
        matches!(
            v,
            "openai" | "codex" | "codex_vm" | "openai_oauth" | "gpt" | "chatgpt"
        )
    };
    let claude = |v: &str| matches!(v, "anthropic" | "claude" | "claude_vm");
    let platform = label(vm, "platform");
    let family = label(vm, "family");
    let mut kind = label(vm, "kind");
    if kind.is_empty() {
        kind = label(vm, "credential_kind");
    }
    if kind.is_empty() {
        kind = label(vm, "node_type");
    }
    if codex(&platform) || codex(&family) || codex(&kind) {
        return true;
    }
    if claude(&platform) || claude(&family) || claude(&kind) {
        return false;
    }
    if vm.get("codex_kernel") == Some(&Value::Bool(true))
        || (matches!(vm.get("codex"), Some(Value::Object(_) | Value::Array(_)))
            && !crate::js::truthy(vm.get("claude")))
    {
        return true;
    }
    if label(vm, "inference_engine") == "codex" {
        return true;
    }
    let rt = vm.get("runtime").cloned().unwrap_or(Value::Null);
    label(&rt, "codex_kernel") == "1"
}

/// `cachedPackageRoot(base, arch)` (`Err` = `kernel_cache_invalid`).
pub fn cached_package_root_pub(base: &Path, arch: &str) -> Result<Option<PathBuf>, String> {
    cached_package_root(base, arch)
}

/// `cachedPackageRoot(base, arch)`.
fn cached_package_root(base: &Path, arch: &str) -> Result<Option<PathBuf>, String> {
    let pointer = base.join(format!("current-{arch}.json"));
    let st = match fs::symlink_metadata(&pointer) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("kernel_cache_invalid".into()),
    };
    let invalid = || "kernel_cache_invalid".to_string();
    if !st.is_file() || st.len() > 4096 {
        return Err(invalid());
    }
    let v = fs::read_to_string(&pointer)
        .ok()
        .and_then(|t| crate::js::parse(&t))
        .ok_or_else(invalid)?;
    let pkg = v
        .get("package")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let tail = pkg
        .strip_prefix("packages/")
        .and_then(|r| r.strip_prefix(&format!("{arch}-")))
        .ok_or_else(invalid)?;
    if tail.len() != 36
        || !tail
            .bytes()
            .all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9' | b'-'))
    {
        return Err(invalid());
    }
    let packages = base.join("packages");
    let target = base.join(pkg);
    let dir = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    if !dir(&packages) || !dir(&target) {
        return Err(invalid());
    }
    Ok(Some(target))
}

/// `matchesCragIssuer(projectRoot, issuerId, pem, arch)`.
pub fn matches_crag_issuer(env: &PackageEnv, issuer_id: &str, pem: &[u8], arch: &str) -> bool {
    let explicit = js_trim_owned(&env.crag_v2_root);
    let factory = if explicit.is_empty() {
        env.base().join(arch)
    } else {
        PathBuf::from(explicit)
    };
    match fs::read(factory.join("crag-license-public.pem")) {
        Ok(b) => {
            return String::from_utf8(b)
                .ok()
                .and_then(|t| crate::license::token::ed25519_from_pem(&t))
                .is_some_and(|k| hex::encode(Sha256::digest(k.as_bytes())) == issuer_id);
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return false,
        Err(_) => {}
    }
    let Some(release) = fs::read_to_string(env.project_root.join("deploy/payload.json"))
        .ok()
        .and_then(|t| crate::js::parse(&t))
    else {
        return false;
    };
    issuer_pin(&release, arch) == Some(hex::encode(Sha256::digest(pem)).as_str())
}

/// Before dual-arch publication the shared issuer was pinned only under amd64.
pub fn issuer_pin<'a>(release: &'a Value, arch: &str) -> Option<&'a str> {
    let files = release.get("files")?.as_array()?;
    let rel = format!("share/crag/kernels/v2/{arch}/crag-license-public.pem");
    let mut pins = files.iter().filter(|f| f["path"] == rel);
    match pins.next() {
        None if arch == "arm64" => issuer_pin(release, "amd64"),
        Some(pin) if pins.next().is_none() => pin["sha256"].as_str(),
        _ => None,
    }
}

/// `packageFingerprint(root)`: every member's identity, sorted walk.
fn package_fingerprint(root: &Path) -> Option<String> {
    fn visit(file: &Path, rel: &str, rows: &mut Vec<String>) -> Option<()> {
        let st = fs::symlink_metadata(file).ok()?;
        if st.file_type().is_symlink() || (!st.is_dir() && !st.is_file()) {
            return None;
        }
        rows.push(format!(
            "{rel}|{}|{}|{}|{}|{}|{}|{}.{}|{}.{}",
            st.dev(),
            st.ino(),
            st.mode(),
            st.uid(),
            st.gid(),
            st.size(),
            st.mtime(),
            st.mtime_nsec(),
            st.ctime(),
            st.ctime_nsec()
        ));
        if st.is_dir() {
            let mut names: Vec<String> = fs::read_dir(file)
                .ok()?
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            for n in names {
                let r = if rel.is_empty() {
                    n.clone()
                } else {
                    format!("{rel}/{n}")
                };
                visit(&file.join(&n), &r, rows)?;
            }
        }
        Some(())
    }
    let mut rows = Vec::new();
    visit(root, "", &mut rows)?;
    Some(rows.join("\n"))
}

#[derive(Clone)]
struct TrustEntry {
    fingerprint: String,
    use_installed: bool,
    arch: String,
    allow_unbundled: bool,
    store_root: String,
    authority: PackageAuthority,
    pem: Vec<u8>,
}

#[derive(Default)]
struct TrustCache {
    entries: HashMap<PathBuf, Arc<TrustEntry>>,
    order: VecDeque<PathBuf>,
}

impl TrustCache {
    fn insert(&mut self, root: PathBuf, entry: TrustEntry) {
        if self.entries.insert(root.clone(), Arc::new(entry)).is_some() {
            return;
        }
        self.order.push_back(root);
        if self.order.len() > MAX_TRUST_ROOTS
            && let Some(old) = self.order.pop_front()
        {
            self.entries.remove(&old);
        }
    }
}

/// The production [`PackageTrust`]: `trust(projectRoot, installedRoot, arch, opts)` over the
/// downloaded package (`cragV2PackageRoot`) or a slot's installed tree.
pub struct FsPackageTrust {
    env: PackageEnv,
    digests: Arc<DigestCache>,
    cache: Mutex<TrustCache>,
}

impl FsPackageTrust {
    pub fn new(env: PackageEnv) -> Self {
        Self {
            env,
            digests: Arc::new(DigestCache::default()),
            cache: Mutex::new(TrustCache::default()),
        }
    }

    pub fn env(&self) -> &PackageEnv {
        &self.env
    }

    /// The shared member digest cache (the kernel catalogue verifies with it too).
    pub fn digests(&self) -> &DigestCache {
        &self.digests
    }

    /// `trust(projectRoot, installedRoot, arch, { allowUnbundledStore, sharedClaudeStoreRoot })`.
    pub fn trust(
        &self,
        installed_root: Option<&Path>,
        arch: &str,
        unbundled_store: Option<&str>,
    ) -> Result<PackageAuthority, LicenseError> {
        let unconfigured = || LicenseError::new("license_unconfigured");
        let allow_unbundled = unbundled_store.is_some();
        let store_root = unbundled_store.unwrap_or("").to_string();
        let root = match installed_root {
            Some(r) => r.to_path_buf(),
            None => self
                .env
                .package_root(arch)
                .map_err(|_| unconfigured())?
                .ok_or_else(unconfigured)?,
        };
        let lst = fs::symlink_metadata(&root).map_err(|_| unconfigured())?;
        if lst.file_type().is_symlink() {
            return Err(unconfigured());
        }
        let canonical = fs::canonicalize(&root).map_err(|_| unconfigured())?;
        let fingerprint = package_fingerprint(&canonical).ok_or_else(unconfigured)?;
        let use_installed = installed_root.is_some();
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .get(&canonical)
            .cloned();
        if let Some(e) = cached
            && e.fingerprint == fingerprint
            && e.use_installed == use_installed
            && e.arch == arch
            && e.allow_unbundled == allow_unbundled
            && e.store_root == store_root
        {
            if use_installed
                && !matches_crag_issuer(&self.env, &e.authority.issuer_id, &e.pem, arch)
            {
                return Err(unconfigured());
            }
            return Ok(e.authority.clone());
        }
        let mut opts = VerifyOpts::new(arch);
        opts.allow_previous_claude = use_installed;
        if allow_unbundled {
            opts.allow_unbundled_store = true;
            opts.shared_claude_store_root = store_root.clone();
        } else {
            opts.allow_unbundled_store = self.env.custom_os_runtime_mode();
            opts.shared_claude_store_root = String::new();
        }
        let verified =
            verify_crag_v2_tree(&canonical, &opts, &self.digests).map_err(|_| unconfigured())?;
        let pem =
            fs::read(canonical.join("crag-license-public.pem")).map_err(|_| unconfigured())?;
        let issuer = verified.manifest["authorization"]["public_key_id"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if use_installed && !matches_crag_issuer(&self.env, &issuer, &pem, arch) {
            return Err(unconfigured());
        }
        let key = String::from_utf8(pem.clone())
            .ok()
            .and_then(|t| crate::license::token::ed25519_from_pem(&t))
            .ok_or_else(unconfigured)?;
        let authority = PackageAuthority {
            public_key: key,
            key_id: verified.manifest["payload"]["key_id"]
                .as_str()
                .unwrap_or("")
                .to_string(),
            issuer_id: issuer,
        };
        if package_fingerprint(&canonical).as_deref() != Some(fingerprint.as_str()) {
            return Err(unconfigured());
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.insert(
            canonical,
            TrustEntry {
                fingerprint,
                use_installed,
                arch: arch.into(),
                allow_unbundled,
                store_root,
                authority: authority.clone(),
                pem,
            },
        );
        Ok(authority)
    }
}

impl PackageTrust for FsPackageTrust {
    fn slot_authority(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<PackageAuthority, LicenseError> {
        let custom_os = self.env.is_custom_os_slot(vm);
        let installed = match (prefer_installed, vm) {
            (true, Some(v)) => self.env.installed_root(v),
            _ => None,
        };
        let arch = match vm {
            Some(v) => self.env.slot_arch(v),
            None => self.env.target_arch(),
        };
        let store = custom_os.then(|| self.env.store_for_arch(&arch));
        self.trust(installed.as_deref(), &arch, store.as_deref())
    }

    fn download_authority(&self) -> Result<PackageAuthority, LicenseError> {
        let arch = self.env.target_arch();
        self.trust(None, &arch, None)
    }

    fn package_manifest(&self) -> Option<PathBuf> {
        let arch = self.env.target_arch();
        self.env
            .package_root(&arch)
            .ok()
            .flatten()
            .map(|r| r.join("manifest.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn trust_hit_rechecks_issuer_and_package_fingerprint() {
        let root = std::env::temp_dir().join(crate::env::HostEnv::system().random_uuid());
        let installed = root.join("installed");
        fs::create_dir_all(&installed).unwrap();
        fs::create_dir(root.join("deploy")).unwrap();
        let pins = root.join("deploy/payload.json");
        let pem = b"fixture";
        let pin = serde_json::json!({"files":[{
            "path":"share/crag/kernels/v2/amd64/crag-license-public.pem",
            "sha256":hex::encode(Sha256::digest(pem))
        }]});
        fs::write(&pins, pin.to_string()).unwrap();
        let trust = FsPackageTrust::new(PackageEnv {
            crag_v2_root: root.join("factory").to_string_lossy().into_owned(),
            ..PackageEnv::from_process(root.clone())
        });
        let mut entry = fixture_entry();
        entry.fingerprint = package_fingerprint(&installed).unwrap();
        entry.pem = pem.to_vec();
        trust
            .cache
            .lock()
            .unwrap()
            .insert(installed.canonicalize().unwrap(), entry);
        let check = || trust.trust(Some(&installed), "amd64", None);
        assert!(check().is_ok());
        fs::write(&pins, "{}").unwrap();
        assert!(check().is_err());
        fs::write(&pins, pin.to_string()).unwrap();
        assert!(check().is_ok());
        fs::write(installed.join("unlisted"), b"changed").unwrap();
        assert!(check().is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn trust_fleet_keeps_distinct_roots_and_replaces_duplicate_inserts() {
        let entry = fixture_entry();
        let mut cache = TrustCache::default();
        for pass in 0..2 {
            let mut misses = 0;
            for i in 0..1000 {
                let path = PathBuf::from(format!("slot-{i}"));
                if !cache.entries.contains_key(&path) {
                    misses += 1;
                    cache.insert(path, entry.clone());
                }
            }
            assert_eq!(misses, if pass == 0 { 1000 } else { 0 });
        }
        for i in 0..=MAX_TRUST_ROOTS {
            let path = PathBuf::from(format!("slot-{i}"));
            cache.insert(path.clone(), entry.clone());
            cache.insert(path, entry.clone());
        }
        assert_eq!(cache.entries.len(), MAX_TRUST_ROOTS);
        assert_eq!(cache.order.len(), MAX_TRUST_ROOTS);
        assert!(!cache.entries.contains_key(Path::new("slot-0")));
        assert!(cache.entries.contains_key(Path::new("slot-1")));
    }

    fn fixture_entry() -> TrustEntry {
        TrustEntry {
            fingerprint: String::new(),
            use_installed: true,
            arch: "amd64".into(),
            allow_unbundled: false,
            store_root: String::new(),
            pem: Vec::new(),
            authority: PackageAuthority {
                public_key: ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key(),
                key_id: String::new(),
                issuer_id: String::new(),
            },
        }
    }

    #[test]
    fn crag_arm64_local_docker_ignores_legacy_x86_defaults() {
        let env = PackageEnv {
            host_arch: normalize_crag_arch("aarch64"),
            docker_default_platform: "linux/amd64".into(),
            ..PackageEnv::from_process(PathBuf::new())
        };
        assert_eq!(env.target_arch(), "arm64");
        assert_eq!(
            env.slot_arch(&serde_json::json!({"runtime":{"type":"docker", "arch":"amd64"}})),
            "arm64"
        );
        assert_eq!(
            env.slot_arch(&serde_json::json!({"runtime":{"type":"kvm"}})),
            "amd64"
        );
        assert_eq!(
            env.slot_arch(&serde_json::json!({"node_id":"remote"})),
            "amd64"
        );
    }

    #[test]
    fn arm_fleet_catalog_keeps_legacy_kvm_and_docker_pins_separate() {
        let env = PackageEnv {
            host_arch: "arm64".into(),
            docker_default_platform: "linux/amd64".into(),
            os_runtime_mode: String::new(),
            ..PackageEnv::from_process(PathBuf::new())
        };
        let kvm = serde_json::json!({"runtime_type": "kvm", "kernel": "crag-debian13"});
        let docker = serde_json::json!({"runtime": {"type": "docker"}, "kernel": "crag-debian13"});
        let mut entries = std::collections::HashMap::new();
        for (vm, expected) in [(&kvm, "amd64"), (&docker, "arm64")] {
            let pin = entries
                .entry(env.catalog_target(Some(vm)))
                .or_insert_with_key(|(arch, _)| format!("release-{arch}"));
            assert_eq!(pin, &format!("release-{expected}"));
        }
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn validate_read_only_no_follow_handles_symlink_ancestor_and_rejects_escape_or_inner_symlink() {
        let base = std::env::temp_dir().join(format!("vm2-crag-pkg-ro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let real_root = base.join("real");
        let versions = real_root.join("store/claude/versions");
        let ver_dir = versions.join("2.1.321");
        fs::create_dir_all(&ver_dir).unwrap();
        let bin = ver_dir.join("claude");
        fs::write(&bin, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();

        // Symlink ancestor above the store (e.g., /tmp -> /private/tmp or /opt/vm2api -> /mnt/vm2api)
        let alias_root = base.join("alias");
        symlink(&real_root, &alias_root).unwrap();
        let alias_versions = alias_root.join("store/claude/versions");
        let alias_bin = alias_versions.join("2.1.321/claude");

        let checked = validate_read_only_no_follow(&alias_bin, &alias_versions, true)
            .expect("valid target under symlink ancestor must succeed");
        assert_eq!(checked, fs::canonicalize(&bin).unwrap());

        // Escape via `..` through the symlink ancestor must still be rejected.
        let outside = real_root.join("store/claude/outside");
        fs::write(&outside, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        let escaped = alias_versions.join("../outside");
        let esc_err = validate_read_only_no_follow(&escaped, &alias_versions, true).unwrap_err();
        assert_eq!(esc_err.code, "shared_store_path_escape");

        // Symlink inside the versions directory must still be rejected.
        let link_bin = ver_dir.join("claude-link");
        symlink(&bin, &link_bin).unwrap();
        let sym_err = validate_read_only_no_follow(
            &alias_versions.join("2.1.321/claude-link"),
            &alias_versions,
            true,
        )
        .unwrap_err();
        assert_eq!(sym_err.code, "shared_store_symlink_rejected");

        let _ = fs::remove_dir_all(&base);
    }
}
