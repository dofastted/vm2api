//! Node image payload — port of `cluster/slot-image.mjs` `slotPayload` (:115) with `binOr` (:34)
//! and `requireElf` (:39): every file baked into a cluster node's slot image (`opt/kin/*` kernel,
//! CLI, glibc shim, CRAG v2 tree; `usr/local/bin/*` worker, oauth helper, egress helper, Codex
//! kernel), as `vm2_cluster::slot_image::PayloadFile` entries for vm2-cluster's image builder.
//! The CRAG part reuses [`crate::node_boot::crag_slot_payload`] (I2). Errors are Node's
//! `slot_payload_missing` / `slot_payload_invalid` naming the offending path. Tests:
//! `tests/slot_payload_golden.rs`.

use crate::node_boot::crag_slot_payload;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_cluster::error::{ClusterError, ClusterResult};
use vm2_cluster::slot_image::{PayloadData, PayloadFile, SlotPayloadSource};
use vm2_kernelops::wrap::{CC_NODE_BIN, WRAP_CLI_BIN, WRAP_GLIBC_DIR, WrapFiles};

/// What the payload is built from.
pub struct SlotPayloadEnv {
    pub project_root: PathBuf,
    pub wrap: WrapFiles,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
    /// `process.env` reads (`KIN_OAUTH_AUTH_BIN`,
    /// `KIN_CODEX_KERNEL_BIN`, `KIN_KERNEL_BIN`, `KIN_API_KERNEL_BIN`, egress keys).
    pub env: vm2_core::EnvMap,
    /// `resolveEgressBin({ projectRoot, cluster: true })` → bin, or Node's error `(code, message)`.
    pub egress_bin: Arc<dyn Fn() -> Result<PathBuf, (String, String)> + Send + Sync>,
    /// `process.cwd()` (`codexKernelBinPath`'s last fallback `path.resolve('bin/kin-codex-kernel')`).
    pub cwd: PathBuf,
}

fn env_s(env: &vm2_core::EnvMap, k: &str) -> String {
    env.get(k).map(str::trim).unwrap_or("").to_owned()
}

/// `binOr(envKey, fallback)`: the env path when set and existing, else the fallback.
fn bin_or(env: &vm2_core::EnvMap, key: &str, fallback: PathBuf) -> PathBuf {
    let v = env_s(env, key);
    if !v.is_empty() && Path::new(&v).exists() {
        PathBuf::from(v)
    } else {
        fallback
    }
}

/// `requireElf(file, label)`.
fn require_elf(file: &Path, label: &str) -> ClusterResult<()> {
    use std::io::Read as _;
    let shown = file.to_string_lossy();
    let mut f = std::fs::File::open(file).map_err(|_| {
        ClusterError::new(
            500,
            "slot_payload_missing",
            format!("{label} 缺失：{shown}"),
        )
    })?;
    let mut head = vec![0u8; 64];
    let mut n = 0;
    while n < 64 {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => {
                return Err(ClusterError::new(
                    500,
                    "slot_payload_missing",
                    format!("{label} 缺失：{shown}"),
                ));
            }
        }
    }
    // `Buffer.alloc(64)` + readSync: a short file leaves zeros (the length check is on 64).
    let check = vm2_kernelops::wrap::inspect_linux_amd64_elf(&head);
    if check.get("ok") != Some(&serde_json::Value::Bool(true)) {
        return Err(ClusterError::new(
            500,
            "slot_payload_invalid",
            format!("{label} 不是 linux amd64 ELF：{shown}"),
        ));
    }
    Ok(())
}

/// `existingBin(candidate)`: executable by us.
fn existing_bin(p: &str) -> Option<PathBuf> {
    let p = p.trim();
    if p.is_empty() {
        return None;
    }
    let c = std::ffi::CString::new(p).ok()?;
    // SAFETY: valid NUL-terminated path.
    (unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0).then(|| PathBuf::from(p))
}

impl SlotPayloadEnv {
    /// `codexKernelBinPath()`.
    fn codex_kernel_bin(&self) -> Option<PathBuf> {
        if let Some(b) = existing_bin(&env_s(&self.env, "KIN_CODEX_KERNEL_BIN")) {
            return Some(b);
        }
        let mut kernel = env_s(&self.env, "KIN_KERNEL_BIN");
        if kernel.is_empty() {
            kernel = env_s(&self.env, "KIN_API_KERNEL_BIN");
        }
        if !kernel.is_empty() {
            let sib = Path::new(&kernel)
                .parent()
                .unwrap_or(Path::new("."))
                .join("kin-codex-kernel");
            if let Some(b) = existing_bin(&sib.to_string_lossy()) {
                return Some(b);
            }
        }
        existing_bin(&self.cwd.join("bin/kin-codex-kernel").to_string_lossy())
    }

    /// `slotPayload(projectRoot, { runtime, kernel })`.
    pub fn slot_payload(&self, runtime: &str, kernel: &str) -> ClusterResult<Vec<PayloadFile>> {
        let invalid = |v: serde_json::Value| {
            ClusterError::new(
                500,
                v.get("code")
                    .and_then(|c| c.as_str())
                    .unwrap_or("kernel_cache_invalid"),
                v.get("error").and_then(|c| c.as_str()).unwrap_or(""),
            )
        };
        let wrap_dir = self.wrap.template_dir().map_err(invalid)?;
        let kp = self
            .wrap
            .describe_kernel_payload(&wrap_dir)
            .map_err(invalid)?;
        if kp.get("source").and_then(|s| s.as_str()) == Some("missing") {
            return Err(ClusterError::new(
                500,
                "slot_payload_missing",
                "kin-kernel 缺失",
            ));
        }
        let kernel_path = PathBuf::from(kp.get("path").and_then(|s| s.as_str()).unwrap_or(""));
        require_elf(&kernel_path, "kin-kernel")?;
        let mut files = vec![
            PayloadFile {
                name: "opt/kin/kin-kernel".into(),
                mode: 0o755,
                data: PayloadData::Body(
                    vm2_kernelops::wrap::wrap_kernel_wrapper_script().into_bytes(),
                ),
            },
            PayloadFile {
                name: "opt/kin/kin-kernel.bin".into(),
                mode: 0o755,
                data: PayloadData::Src(kernel_path),
            },
        ];
        let cli = self.wrap.cli_payload_path(WRAP_CLI_BIN, &wrap_dir);
        require_elf(&cli, "cli-node")?;
        files.push(PayloadFile {
            name: "opt/kin/cli-node".into(),
            mode: 0o755,
            data: PayloadData::Src(cli),
        });
        let cc = self.wrap.cli_payload_path(CC_NODE_BIN, &wrap_dir);
        if cc.exists() {
            require_elf(&cc, "cc-node")?;
            files.push(PayloadFile {
                name: "opt/kin/cc-node".into(),
                mode: 0o755,
                data: PayloadData::Src(cc),
            });
        }
        let glibc = wrap_dir.join(WRAP_GLIBC_DIR);
        if glibc.exists() {
            let mut names: Vec<String> = std::fs::read_dir(&glibc)
                .map_err(|e| ClusterError::new(500, "slot_payload_missing", e.to_string()))?
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            // `readdirSync(...).sort()`: UTF-16 code unit order.
            names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            for n in names {
                let src = glibc.join(&n);
                if std::fs::metadata(&src).is_ok_and(|m| m.is_file()) {
                    files.push(PayloadFile {
                        name: format!("opt/kin/{WRAP_GLIBC_DIR}/{n}"),
                        mode: 0o755,
                        data: PayloadData::Src(src),
                    });
                }
            }
        }
        let root = &self.project_root;
        // `kin-worker` (slot-image.mjs:143-145) is not baked any more (vm2-hostports H-22): nothing
        // in a node slot runs it — OAuth refresh / usage / profile run on the control plane's own
        // `bin/kin-worker` through the slot's exit, vm2d's `kin-oauth-auth` runs on the controller,
        // the in-slot telemetry was retired, and the slot's units / kin-slot-gate never name it.
        let oauth = bin_or(
            &self.env,
            "KIN_OAUTH_AUTH_BIN",
            root.join("bin/kin-oauth-auth"),
        );
        require_elf(&oauth, "kin-oauth-auth")?;
        files.push(PayloadFile {
            name: "usr/local/bin/kin-oauth-auth".into(),
            mode: 0o755,
            data: PayloadData::Src(oauth),
        });
        let egress =
            (self.egress_bin)().map_err(|(code, msg)| ClusterError::new(500, &code, msg))?;
        let label = egress
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "kin-proxy".into());
        require_elf(&egress, &label)?;
        files.push(PayloadFile {
            name: "usr/local/bin/kin-egress".into(),
            mode: 0o755,
            data: PayloadData::Src(egress),
        });
        let custom_os = self.package.env().is_custom_os_slot(
            (!kernel.is_empty())
                .then(|| serde_json::json!({ "kernel": kernel }))
                .as_ref(),
        );
        if let Some((crag, _digest)) =
            crag_slot_payload(&self.package, runtime == "kvm", custom_os)?
        {
            for f in crag {
                files.push(PayloadFile {
                    name: f.name,
                    mode: f.mode,
                    data: match (f.body, f.src) {
                        (Some(b), _) => PayloadData::Body(b),
                        (None, Some(s)) => PayloadData::Src(s),
                        (None, None) => PayloadData::Body(Vec::new()),
                    },
                });
            }
        }
        let codex = self
            .codex_kernel_bin()
            .unwrap_or_else(|| root.join("bin/kin-codex-kernel"));
        require_elf(&codex, "kin-codex-kernel")?;
        files.push(PayloadFile {
            name: "usr/local/bin/kin-codex-kernel".into(),
            mode: 0o755,
            data: PayloadData::Src(codex),
        });
        Ok(files)
    }
}

impl SlotPayloadSource for SlotPayloadEnv {
    fn slot_payload(&self, runtime: &str, kernel: &str) -> ClusterResult<Vec<PayloadFile>> {
        SlotPayloadEnv::slot_payload(self, runtime, kernel)
    }
}
