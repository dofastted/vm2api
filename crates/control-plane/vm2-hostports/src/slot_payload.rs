use crate::node_boot::crag_slot_payload;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use vm2_cluster::error::{ClusterError, ClusterResult};
use vm2_cluster::slot_image::{PayloadData, PayloadFile, SlotPayloadSource};
use vm2_kernelops::wrap::{CC_NODE_BIN, WRAP_CLI_BIN, WRAP_GLIBC_DIR, WrapFiles};

pub struct SlotPayloadEnv {
    pub project_root: PathBuf,
    pub wrap: WrapFiles,
    pub package: Arc<vm2_crag::package::FsPackageTrust>,
    pub env: vm2_core::EnvMap,
    pub egress_bin: Arc<dyn Fn() -> Result<PathBuf, (String, String)> + Send + Sync>,
    pub cwd: PathBuf,
}

fn env_s(env: &vm2_core::EnvMap, k: &str) -> String {
    env.get(k).map(str::trim).unwrap_or("").to_owned()
}

fn bin_or(env: &vm2_core::EnvMap, key: &str, fallback: PathBuf) -> PathBuf {
    let v = env_s(env, key);
    if !v.is_empty() && Path::new(&v).exists() {
        PathBuf::from(v)
    } else {
        fallback
    }
}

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
            // Sort in UTF-16 code unit order for deterministic payload hashes.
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
