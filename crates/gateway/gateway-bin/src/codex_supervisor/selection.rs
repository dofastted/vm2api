use super::{atomic_write_file, is_executable_file, sha256_file_hex};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const CODEX_KERNEL_PLATFORM: &str = "linux";
pub const CODEX_KERNEL_ARCH: &str = "x64";
pub const CODEX_KERNEL_BIN: &str = "kin-codex-kernel";

/// True when `value` is a 64-char lowercase hex SHA-256 digest (`isCodexDigest`).
pub fn is_codex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `<KIN_DATA_DIR || <project_root>/data>/codex-kernels` (`codexMaintenanceDir`).
pub fn codex_maintenance_dir(project_root: &Path) -> PathBuf {
    let base = std::env::var("KIN_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.join("data"));
    base.join("codex-kernels")
}

/// True on Linux x86_64 when `bundled` resolves to `<project_root>/bin/kin-codex-kernel`
/// (`codexMaintenanceSupported`).
pub fn codex_maintenance_supported(project_root: &Path, bundled: &Path) -> bool {
    if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return false;
    }
    let expected = project_root.join("bin").join(CODEX_KERNEL_BIN);
    let norm = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    norm(bundled) == norm(&expected)
}

/// `<codexMaintenanceDir>/selection.json`.
pub fn codex_selection_path(project_root: &Path) -> PathBuf {
    codex_maintenance_dir(project_root).join("selection.json")
}

/// `<codexMaintenanceDir>/<sha256>/kin-codex-kernel` (`installedCodexPath`).
pub fn installed_codex_path(project_root: &Path, sha256: &str) -> Option<PathBuf> {
    if !is_codex_digest(sha256) {
        return None;
    }
    Some(
        codex_maintenance_dir(project_root)
            .join(sha256)
            .join(CODEX_KERNEL_BIN),
    )
}

#[derive(Clone, Debug, Default)]
pub struct CodexKernelSelectionState {
    pub bin: PathBuf,
    pub bundle: Option<String>,
    pub active: Option<String>,
    pub previous: Option<String>,
    pub controller: Option<String>,
}

/// Atomically persist `selection.json` (`writeCodexSelection`).
pub fn write_codex_selection(
    project_root: &Path,
    controller: &str,
    bundle: &str,
    active: Option<&str>,
    previous: Option<&str>,
) -> std::io::Result<()> {
    let dir = codex_maintenance_dir(project_root);
    fs::create_dir_all(&dir)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let norm_active = active
        .map(str::trim)
        .filter(|s| is_codex_digest(s))
        .map(str::to_owned);
    let norm_prev = previous
        .map(str::trim)
        .filter(|s| is_codex_digest(s))
        .map(str::to_owned);
    let doc = json!({
        "controller": controller,
        "bundle": bundle,
        "active": norm_active,
        "previous": norm_prev,
    });
    let payload = serde_json::to_vec(&doc).map_err(std::io::Error::other)?;
    let sel_path = codex_selection_path(project_root);
    atomic_write_file(&sel_path, &payload, 0o600)?;
    Ok(())
}

/// Resolve operator-selected Codex kernel state matching `selectedCodexKernel(bundled, digest)`.
pub fn selected_codex_kernel_state(
    project_root: &Path,
    bundled: &Path,
) -> CodexKernelSelectionState {
    let empty = CodexKernelSelectionState {
        bin: bundled.to_path_buf(),
        bundle: None,
        active: None,
        previous: None,
        controller: None,
    };
    if !codex_maintenance_supported(project_root, bundled) {
        return empty;
    }
    let controller = match fs::read_to_string(project_root.join("VERSION")) {
        Ok(s) => {
            let t = s.trim().to_owned();
            if t.is_empty() {
                return empty;
            }
            t
        }
        Err(_) => return empty,
    };
    let bundle = match sha256_file_hex(bundled) {
        Ok(d) if is_codex_digest(&d) => d,
        _ => return empty,
    };
    let base = CodexKernelSelectionState {
        bin: bundled.to_path_buf(),
        bundle: Some(bundle.clone()),
        active: None,
        previous: None,
        controller: Some(controller.clone()),
    };
    let raw = match fs::read_to_string(codex_selection_path(project_root)) {
        Ok(s) => s,
        Err(_) => return base,
    };
    let Ok(sel) = serde_json::from_str::<Value>(&raw) else {
        return base;
    };
    if sel.get("controller").and_then(Value::as_str) != Some(controller.as_str())
        || sel.get("bundle").and_then(Value::as_str) != Some(bundle.as_str())
    {
        return base;
    }
    let valid_id = |field: &str| -> Option<String> {
        let id = sel.get(field).and_then(Value::as_str)?.trim();
        if !is_codex_digest(id) || id == bundle {
            return None;
        }
        let cand = installed_codex_path(project_root, id)?;
        if !is_executable_file(&cand) {
            return None;
        }
        (sha256_file_hex(&cand).ok().as_deref() == Some(id)).then(|| id.to_owned())
    };
    let active = valid_id("active");
    let previous = valid_id("previous");
    let bin = active
        .as_deref()
        .and_then(|id| installed_codex_path(project_root, id))
        .unwrap_or_else(|| bundled.to_path_buf());
    CodexKernelSelectionState {
        bin,
        bundle: Some(bundle),
        active,
        previous,
        controller: Some(controller),
    }
}

/// Bundled `kin-codex-kernel` binary path inside the repo (`bundledCodexKernelPath`).
pub fn bundled_codex_kernel_path(project_root: &Path) -> PathBuf {
    let candidates = [
        project_root.join("bin").join(CODEX_KERNEL_BIN),
        project_root
            .join("scheduler")
            .join("target")
            .join("release")
            .join(CODEX_KERNEL_BIN),
        project_root
            .join("codex-kernel")
            .join("target")
            .join("release")
            .join(CODEX_KERNEL_BIN),
    ];
    for c in &candidates {
        if is_executable_file(c) {
            return c.clone();
        }
    }
    candidates[0].clone()
}

/// Effective `kin-codex-kernel` binary path respecting env override > installed selection > bundled
/// (`codexKernelBinPath`).
pub fn codex_kernel_bin_path(project_root: &Path) -> (PathBuf, &'static str) {
    if let Ok(raw) = std::env::var("KIN_CODEX_KERNEL_BIN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return (PathBuf::from(trimmed), "env");
        }
    }
    let bundled = bundled_codex_kernel_path(project_root);
    let sel = selected_codex_kernel_state(project_root, &bundled);
    if sel.active.is_some() {
        return (sel.bin, "installed");
    }
    (bundled, "bundled")
}
